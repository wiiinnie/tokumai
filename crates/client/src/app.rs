//! A connection to the enclave, as the app holds it.
//!
//! [`Connection::call`] is the one way the app talks to the enclave. It connects when there
//! is no transport, attests when there is no session, and recovers from the two things that
//! happen in real life:
//!
//! - the transport died (the phone slept, the network changed, the gateway dropped us):
//!   reconnect and send the SAME bytes again — the enclave answers a resend once, and
//!   charges it once;
//! - the enclave restarted (new keys, "attest again"): attest the new one and sign the
//!   request afresh. The old request never reached a ledger that could still charge it —
//!   a restart gives every open hold back.

use crate::gateways::EntryChoice;
use crate::mix::MixTransport;
use crate::Transport;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokumai_attest::Policy;
use tokumai_core::account::Account;
use tokumai_proto::session::{attest_request, Session};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Makes a transport to the enclave.
pub trait Connector: Send + Sync {
    fn connect(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>>;
    /// A transport beside the one in use, for one exchange that must not share a sender
    /// with the account's own calls (`Connection::call_aside`): a fresh mixnet identity,
    /// quietly — the interface's connection steps and the route display belong to the
    /// main transport.
    fn connect_aside(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
        self.connect()
    }
    /// The last transport this handed out led nowhere — the enclave never answered on it.
    /// A connector with several ways in takes that as "not this one" and offers another.
    fn led_nowhere(&self) {}
}

/// The mixnet, to the enclave's address, through an entry gateway allowed by rule A1.
/// What an interface is told while a connection is being made, as each step starts:
/// "directory", "gateway", "cover" (the mixnet client), then "proof" and "ready" (the
/// attestation). Real moments, so nothing has to be guessed with a timer.
pub type Steps = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// How many of the enclave's doors are tried before giving up. Three is what it has.
const DOORS_TRIED: usize = 3;

/// How the app reaches the enclave. An enclave has several front doors — one address per
/// gateway it listens at — and any of them leads to the same enclave, the same book, the
/// same proof. They exist so that a gateway going down does not take tokumai with it, and
/// so a person can choose to arrive somewhere other than Germany.
///
/// The door is not what protects the person: that is their own entry gateway, which is
/// never one of ours (rule A1, `gateways`). The door only decides where our side stands.
pub struct MixConnector {
    /// Every address the enclave answers at, in the order they are tried.
    pub doors: Vec<String>,
    /// The door a person picked, if any. It is tried first — and if it is down, the
    /// others are still tried: being reachable beats being where you asked for.
    pub chosen: std::sync::Mutex<Option<String>>,
    /// The door that last worked, tried before the rest.
    pub last_door: std::sync::Mutex<Option<String>>,
    /// Doors that did not answer on this run; tried last, and only if nothing else works.
    pub silent: std::sync::Mutex<Vec<String>>,
    pub entry: EntryChoice,
    pub traffic: Option<crate::mix::Traffic>,
    pub steps: Option<Steps>,
    /// Passed to every transport: how much of a long reply is in (`have`, `of`).
    pub progress: Option<std::sync::Arc<dyn Fn(usize, usize) + Send + Sync>>,
    /// The entry gateway of the last connect (for the route display).
    pub last_entry: std::sync::Mutex<Option<String>>,
}

impl MixConnector {
    /// One address, or several separated by commas — the enclave's doors.
    pub fn new(addresses: &str, entry: EntryChoice) -> MixConnector {
        let doors: Vec<String> = addresses.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
        MixConnector { doors, chosen: Default::default(), last_door: Default::default(), silent: Default::default(), entry, traffic: None, steps: None, progress: None, last_entry: Default::default() }
    }

    /// The first door of the list — what an enclave with one door has always been.
    pub fn address(&self) -> String {
        self.doors.first().cloned().unwrap_or_default()
    }

    /// Ask for a particular door from now on (`None` = whichever answers).
    pub fn choose(&self, door: Option<String>) {
        if let Ok(mut c) = self.chosen.lock() {
            *c = door.filter(|d| self.doors.iter().any(|k| k == d));
        }
    }

    /// The doors to try, in order: the chosen one, then the one that last worked, then
    /// the rest as listed — and the ones that went silent on this run at the very end,
    /// because a gateway that came back should not be shut out for good.
    fn order(&self) -> Vec<String> {
        let silent = self.silent.lock().map(|s| s.clone()).unwrap_or_default();
        let mut order: Vec<String> = Vec::new();
        for first in [self.chosen.lock().ok().and_then(|c| c.clone()), self.last_door.lock().ok().and_then(|d| d.clone())].into_iter().flatten() {
            if self.doors.contains(&first) && !order.contains(&first) && !silent.contains(&first) {
                order.push(first);
            }
        }
        for door in &self.doors {
            if !order.contains(door) && !silent.contains(door) {
                order.push(door.clone());
            }
        }
        for door in silent {
            if self.doors.contains(&door) && !order.contains(&door) {
                order.push(door);
            }
        }
        order
    }
}

impl Connector for MixConnector {
    /// The door we came in through never answered: remember it, so the next attempt goes
    /// somewhere else. It stays in the list, last, for when the gateway comes back.
    fn led_nowhere(&self) {
        let Ok(mut last) = self.last_door.lock() else { return };
        if let (Some(door), Ok(mut silent)) = (last.take(), self.silent.lock()) {
            if !silent.contains(&door) {
                log::info!("[enclave] the door at {} went silent — trying another", crate::gateways::gateway_of(&door).unwrap_or("?"));
                silent.push(door);
            }
        }
    }

    fn connect(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
        Box::pin(self.connect_doors(false))
    }

    fn connect_aside(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
        Box::pin(self.connect_doors(true))
    }
}

impl MixConnector {
    /// Every door in turn: one that does not open is a gateway that is down, not an
    /// enclave that is gone. `aside`: a transport for one exchange beside the main one —
    /// no steps said, no progress, and the door and entry it used are not remembered as
    /// the connection's.
    async fn connect_doors(&self, aside: bool) -> Result<Box<dyn Transport>, String> {
        let say = |step: &str| {
            if let (false, Some(s)) = (aside, &self.steps) {
                s(step);
            }
        };
        let mut last = String::new();
        for door in self.order() {
            match MixTransport::connect(&door, &self.entry, self.traffic, &say).await {
                Ok(mut t) => {
                    if aside {
                        return Ok(Box::new(t) as Box<dyn Transport>);
                    }
                    t.on_progress = self.progress.clone();
                    if let Ok(mut e) = self.last_entry.lock() {
                        *e = Some(t.entry_gateway.clone());
                    }
                    if let Ok(mut d) = self.last_door.lock() {
                        *d = Some(door.clone());
                    }
                    if !last.is_empty() {
                        log::info!("[enclave] came in through another door after: {last}");
                    }
                    return Ok(Box::new(t) as Box<dyn Transport>);
                }
                Err(e) => {
                    log::info!("[enclave] the door at {} did not open: {e}", crate::gateways::gateway_of(&door).unwrap_or("?"));
                    last = e;
                }
            }
        }
        Err(if last.is_empty() { "the enclave has no address to reach it at".into() } else { last })
    }
}

/// Rung from OUTSIDE the connection's lock when the route is known to be dead — the phone
/// was asleep for an hour, the person asked for a fresh one. Whoever holds the connection
/// then (a heartbeat, a question waiting for its answer) stops waiting on the old socket
/// at once, connects afresh and sends the same bytes again.
///
/// Without it the one who knew the route was dead stood in line behind the one who did
/// not: back after a weekend, a heartbeat got to the connection first and listened to the
/// dead socket for its seventy seconds, twice, while "Reconnecting to the mixnet" counted
/// up over a rebuild that had not begun (2026-11-30, on the iPhone).
#[derive(Default)]
pub struct Stale {
    flag: std::sync::atomic::AtomicBool,
    wake: tokio::sync::Notify,
}

impl Stale {
    pub fn mark(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    fn take(&self) -> bool {
        self.flag.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

/// `work`, unless the route is called stale before it is done (`None`).
async fn unless_stale<T>(stale: &Stale, work: impl Future<Output = T>) -> Option<T> {
    let woken = stale.wake.notified();
    tokio::pin!(woken);
    // Listening before the flag is looked at, so a mark between the two is not missed.
    woken.as_mut().enable();
    if stale.take() {
        return None;
    }
    tokio::select! {
        done = work => Some(done),
        _ = &mut woken => {
            stale.take();
            None
        }
    }
}

/// After a pause this long (the app in the background, the laptop asleep), the mixnet
/// client is not trusted to be alive: its gateway socket usually is not, and the first
/// request would hang until its timeout.
const STALE_AFTER: Duration = Duration::from_secs(60);

pub struct Connection {
    connector: Box<dyn Connector>,
    policy: Policy,
    transport: Option<Box<dyn Transport>>,
    session: Option<Session>,
    paused_at: Option<Instant>,
    steps: Option<Steps>,
    stale: std::sync::Arc<Stale>,
}

impl Connection {
    pub fn new(connector: Box<dyn Connector>, policy: Policy) -> Connection {
        Connection { connector, policy, transport: None, session: None, paused_at: None, steps: None, stale: Default::default() }
    }

    /// Listen to a [`Stale`] somebody else holds, so the route can be called dead without
    /// waiting for this connection to be free.
    pub fn watch(&mut self, stale: std::sync::Arc<Stale>) {
        self.stale = stale;
    }

    /// Follow the steps of a connection as they happen (see [`Steps`]).
    pub fn on_step(&mut self, steps: Steps) {
        self.steps = Some(steps);
    }

    fn step(&self, step: &str) {
        if let Some(s) = &self.steps {
            s(step);
        }
    }

    /// The attested enclave, once there is one.
    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    /// The app went to the background, or the machine to sleep.
    pub fn paused(&mut self) {
        self.paused_at = Some(Instant::now());
    }

    /// The app is back. After a long pause the transport is dropped, so the next call
    /// connects afresh instead of waiting on a dead socket.
    pub fn resumed(&mut self) {
        if self.paused_at.take().is_some_and(|at| at.elapsed() >= STALE_AFTER) {
            self.transport = None;
        }
    }

    /// Replace the mixnet client before the next call (the person asked for a fresh route).
    pub fn drop_transport(&mut self) {
        self.transport = None;
    }

    pub fn has_transport(&self) -> bool {
        self.transport.is_some()
    }

    /// Whether the transport we have still brings an answer back within `within`: one
    /// small exchange (the enclave's proof, asked for and not kept — it needs no account
    /// and changes nothing). For the return from a short pause, where the socket may or
    /// may not have survived and a question should not be the one to find out.
    pub async fn answers(&mut self, within: Duration) -> bool {
        let Some(t) = self.transport.as_mut() else { return false };
        let nonce: [u8; 32] = rand::random();
        matches!(tokio::time::timeout(within, t.roundtrip(&attest_request(&nonce))).await, Ok(Ok(_)))
    }

    /// Connect and attest now (the app does this at start, so the first question is quick).
    ///
    /// The enclave has more than one door, and a door that does not answer is a gateway
    /// that is down — not an enclave that is gone. So a silent one is set aside and the
    /// next is tried; the proof is what decides whether we arrived somewhere real.
    pub async fn ready(&mut self) -> Result<(), String> {
        let mut last = String::new();
        let stale = self.stale.clone();
        let mut tried = 0;
        while tried < DOORS_TRIED {
            if stale.take() {
                self.transport = None;
            }
            if self.transport.is_none() {
                let t0 = Instant::now();
                // Called stale while connecting: that connect began before the pause too.
                let Some(made) = unless_stale(&stale, self.connector.connect()).await else { continue };
                self.transport = Some(made?);
                log::info!("[enclave] connected in {} ms", t0.elapsed().as_millis());
            }
            if self.session.is_some() {
                return Ok(());
            }
            let t0 = Instant::now();
            self.step("proof");
            let nonce: [u8; 32] = rand::random();
            let t = self.transport.as_mut().ok_or("no transport")?;
            let Some(answer) = unless_stale(&stale, t.roundtrip(&attest_request(&nonce))).await else {
                self.transport = None;
                continue;
            };
            tried += 1;
            match answer {
                Ok(reply) => {
                    let reached = t.reached_at();
                    self.session = Some(Session::from_attestation(&reply, &nonce, &self.policy, reached.as_deref())?);
                    log::info!("[enclave] attested in {} ms", t0.elapsed().as_millis());
                    self.step("ready");
                    return Ok(());
                }
                Err(e) => {
                    // Nothing came back through this door. Another one, and if they all
                    // stay silent the error is the last one's.
                    self.transport = None;
                    self.connector.led_nowhere();
                    last = e;
                }
            }
        }
        Err(last)
    }

    /// One operation, signed by `account`.
    pub async fn call(&mut self, account: &Account, op: &str, body: &Value) -> Result<Value, String> {
        Box::pin(self.call_inner(account, op, body)).await
    }

    /// One operation over a transport of its own — a fresh mixnet identity, used for this
    /// exchange and dropped — so that nothing at the enclave's end ties it to the account's
    /// own calls. For the minting of a blind note: the request carries the payment's
    /// receipt, which names the payer to Apple or Stripe, and every message of one mixnet
    /// client reaches the enclave under the same sender tag. Over the account's connection
    /// the tag alone paired receipt and account, whatever the blind signature hid (audit
    /// M11, 2026-10-05). The session (the attested enclave) is the main connection's; the
    /// sealed bytes do not say who carries them.
    pub async fn call_aside(&mut self, account: &Account, op: &str, body: &Value) -> Result<Value, String> {
        for attempt in 0..2 {
            self.ready().await?;
            let session = self.session.as_ref().ok_or("not attested")?;
            let (pending, bytes) = session.request(account, op, body, tokumai_proto::now_ms());
            let t0 = Instant::now();
            let mut aside = self.connector.connect_aside().await?;
            log::info!("[enclave] a transport of its own in {} ms", t0.elapsed().as_millis());
            let reply = aside.roundtrip(&bytes).await;
            drop(aside);
            match reply.and_then(|r| pending.open(&r)) {
                Err(e) if e.contains("attest again") && attempt == 0 => {
                    self.session = None;
                    continue;
                }
                answer => return answer,
            }
        }
        Err("the enclave keeps changing — try again in a moment".into())
    }

    async fn call_inner(&mut self, account: &Account, op: &str, body: &Value) -> Result<Value, String> {
        let started = Instant::now();
        for attempt in 0..2 {
            self.ready().await?;
            let session = self.session.as_ref().ok_or("not attested")?;
            let (pending, bytes) = session.request(account, op, body, tokumai_proto::now_ms());
            let reply = self.send(&bytes).await?;
            match pending.open(&reply) {
                Err(e) if e.contains("attest again") => {
                    self.session = None;
                    continue;
                }
                // A request held up in the mixnet arrives stale, and the same signed bytes
                // never become fresh again. The enclave turned it away without carrying it
                // out, so signing it again costs nothing and is charged nothing.
                Err(e) if e.contains("clock is too far") && attempt == 0 => {
                    log::info!("[enclave] {op} arrived too late to be accepted — signing it again");
                    continue;
                }
                answer => {
                    log::info!("[enclave] {op} took {} ms", started.elapsed().as_millis());
                    return answer;
                }
            }
        }
        Err("the enclave keeps changing — try again in a moment".into())
    }

    /// Send, giving a lost reply a second chance BEFORE giving up on the connection.
    ///
    /// A roundtrip that does not come back is ordinary over a mixnet: a packet is dropped,
    /// a SURB expires, the enclave takes longer than the wait. Treating that as a broken
    /// transport — which this did — rebuilt the whole Nym client for it: seconds of
    /// directory, gateway and cover, a fresh registration at the gateway, and the old
    /// session left standing there. On every lost reply that becomes a reconnection
    /// spiral, and two sessions of one identity at a gateway are how a message comes to be
    /// delivered to the dead one. It is also why the app announced "Connecting to the
    /// mixnet" after every other tap (2026-09-24).
    ///
    /// Resending the same bytes is safe by design: the enclave remembers a nonce it has
    /// answered and hands the same answer back (`service.rs`, "a resend of a request
    /// already answered gets that answer again").
    async fn send(&mut self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let mut last = "no connection".to_string();
        // Twice down the connection we have; only then is the connection itself the suspect.
        // A route called stale meanwhile (`Stale`) is not an attempt: the wait is given up,
        // a fresh one is built and the same bytes go down that.
        let stale = self.stale.clone();
        let mut attempt = 0;
        while attempt < 3 {
            if stale.take() {
                self.transport = None;
            }
            if self.transport.is_none() {
                let Some(made) = unless_stale(&stale, self.connector.connect()).await else { continue };
                self.transport = Some(made?);
            }
            let t = self.transport.as_mut().ok_or("no transport")?;
            let Some(answer) = unless_stale(&stale, t.roundtrip(bytes)).await else {
                log::info!("[enclave] the route was called stale while an answer was awaited — a fresh one, the same bytes");
                self.transport = None;
                continue;
            };
            match answer {
                Ok(reply) => return Ok(reply),
                Err(e) => {
                    last = e;
                    if attempt == 1 {
                        self.transport = None;
                    }
                }
            }
            attempt += 1;
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokumai_attest::sim;
    use tokumai_core::pricing::PricingTable;
    use tokumai_enclave::policy::PRICING_JSON;
    use tokumai_enclave::provider::Providers;
    use tokumai_enclave::seal::FixedKeyProvider;
    use tokumai_enclave::service::{Db, Enclave, Platform};

    const ROOT: [u8; 32] = [5; 32];
    const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";

    fn enclave() -> Arc<Enclave> {
        Arc::new(
            Enclave::start(Platform {
                attester: Box::new(sim::SimAttester::new(ROOT, "image-1")),
                keys: Box::new(FixedKeyProvider([9; 32])),
                providers: Providers::mock(),
                db: Db::Memory,
                pricing: PricingTable::parse(PRICING_JSON).unwrap(),
                dev_mode: true,
                stripe: None,
                apple_api: None,
            witness: None,
            admin: None,
            })
            .unwrap(),
        )
    }

    /// The enclave in this process, reached through a transport the test can break.
    struct Local {
        to: Arc<Mutex<Arc<Enclave>>>,
        fail_next: Arc<AtomicUsize>,
    }
    impl Transport for Local {
        fn roundtrip<'a>(&'a mut self, m: &'a [u8]) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            Box::pin(async move {
                let e = self.to.lock().unwrap().clone();
                let reply = e.handle(m).await;
                // The enclave answered, and the answer was lost on the way back.
                if self.fail_next.load(Ordering::SeqCst) > 0 {
                    self.fail_next.fetch_sub(1, Ordering::SeqCst);
                    return Err("the socket is dead".into());
                }
                Ok(reply)
            })
        }
        fn reached_at(&self) -> Option<String> {
            None
        }
    }
    struct LocalConnector {
        to: Arc<Mutex<Arc<Enclave>>>,
        fail_next: Arc<AtomicUsize>,
        connects: Arc<AtomicUsize>,
    }
    impl Connector for LocalConnector {
        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(Box::new(Local { to: self.to.clone(), fail_next: self.fail_next.clone() }) as Box<dyn Transport>) })
        }
        /// Counted apart (a thousand at a time), so a test can tell the two kinds of connect.
        fn connect_aside(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
            self.connects.fetch_add(1000, Ordering::SeqCst);
            Box::pin(async move { Ok(Box::new(Local { to: self.to.clone(), fail_next: self.fail_next.clone() }) as Box<dyn Transport>) })
        }
    }

    /// A call aside goes over a transport of its own, made for it and dropped after it;
    /// the main transport and the session stay what they were (audit M11).
    #[tokio::test]
    async fn a_call_aside_uses_a_transport_of_its_own_and_keeps_the_main_one() {
        let to = Arc::new(Mutex::new(enclave()));
        let connects = Arc::new(AtomicUsize::new(0));
        let mut c = Connection::new(Box::new(LocalConnector { to: to.clone(), fail_next: Arc::new(AtomicUsize::new(0)), connects: connects.clone() }), policy());
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        c.call(&a, "dev.credit", &json!({ "toku": 100_000 })).await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        let stranger = tokumai_core::account::create_account();
        let b = c.call_aside(&stranger, "balance", &json!({})).await.unwrap();
        assert_eq!(b["balance"]["total"].as_u64().unwrap(), 0, "answered as the stranger, over its own transport");
        assert_eq!(connects.load(Ordering::SeqCst), 1001, "one transport aside, the main one untouched");
        assert!(c.has_transport());
        let b = c.call(&a, "balance", &json!({})).await.unwrap();
        assert_eq!(b["balance"]["total"].as_u64().unwrap(), 100_000);
        assert_eq!(connects.load(Ordering::SeqCst), 1001, "the main transport served the account's call");
    }

    /// A connector whose transports go dead on command: a roundtrip on a dead one never
    /// comes back, the way a socket iOS froze over the weekend does not.
    struct Freezing {
        inner: LocalConnector,
        dead_up_to: Arc<AtomicUsize>,
    }
    struct Frozen {
        inner: Box<dyn Transport>,
        nth: usize,
        dead_up_to: Arc<AtomicUsize>,
    }
    impl Transport for Frozen {
        fn roundtrip<'a>(&'a mut self, m: &'a [u8]) -> BoxFuture<'a, Result<Vec<u8>, String>> {
            Box::pin(async move {
                if self.nth <= self.dead_up_to.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                self.inner.roundtrip(m).await
            })
        }
        fn reached_at(&self) -> Option<String> {
            None
        }
    }
    impl Connector for Freezing {
        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
            Box::pin(async move {
                let inner = self.inner.connect().await?;
                Ok(Box::new(Frozen { inner, nth: self.inner.connects.load(Ordering::SeqCst), dead_up_to: self.dead_up_to.clone() }) as Box<dyn Transport>)
            })
        }
    }

    /// Back after a long pause while a call is waiting on the old socket: the route is
    /// called stale from outside, and the call lets go, connects afresh and is answered —
    /// it does not sit out its timeouts with everyone else in line behind it.
    #[tokio::test]
    async fn a_route_called_stale_frees_the_call_that_waits_on_it() {
        let to = Arc::new(Mutex::new(enclave()));
        let connects = Arc::new(AtomicUsize::new(0));
        let dead = Arc::new(AtomicUsize::new(0));
        let inner = LocalConnector { to: to.clone(), fail_next: Arc::new(AtomicUsize::new(0)), connects: connects.clone() };
        let mut c = Connection::new(Box::new(Freezing { inner, dead_up_to: dead.clone() }), policy());
        let stale = Arc::new(Stale::default());
        c.watch(stale.clone());
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        c.call(&a, "dev.credit", &json!({ "toku": 100_000 })).await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 1);

        // The first transport is dead now, and a call is already waiting on it.
        dead.store(1, Ordering::SeqCst);
        let marker = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stale.mark();
        });
        let b = tokio::time::timeout(Duration::from_secs(5), c.call(&a, "balance", &json!({}))).await.expect("the call must not wait on the dead socket").unwrap();
        marker.await.unwrap();
        assert_eq!(b["balance"]["total"].as_u64().unwrap(), 100_000);
        assert_eq!(connects.load(Ordering::SeqCst), 2, "one fresh transport, built by the call that was waiting");
        assert!(c.session().is_some(), "the enclave is the same one: no new proof needed");
    }

    /// The ping after a short pause: a live transport answers it, a frozen one does not,
    /// and neither costs the session.
    #[tokio::test]
    async fn a_ping_tells_a_live_transport_from_a_frozen_one() {
        let to = Arc::new(Mutex::new(enclave()));
        let connects = Arc::new(AtomicUsize::new(0));
        let dead = Arc::new(AtomicUsize::new(0));
        let inner = LocalConnector { to: to.clone(), fail_next: Arc::new(AtomicUsize::new(0)), connects: connects.clone() };
        let mut c = Connection::new(Box::new(Freezing { inner, dead_up_to: dead.clone() }), policy());
        assert!(!c.answers(Duration::from_millis(200)).await, "no transport, no answer");
        c.ready().await.unwrap();
        assert!(c.answers(Duration::from_secs(5)).await);
        dead.store(1, Ordering::SeqCst);
        assert!(!c.answers(Duration::from_millis(200)).await);
        assert!(c.session().is_some());
        assert_eq!(connects.load(Ordering::SeqCst), 1, "asking is not rebuilding");
    }

    /// Called stale while nobody is using the connection: the next `ready` replaces the
    /// transport instead of calling the old one alive.
    #[tokio::test]
    async fn a_route_called_stale_is_replaced_before_it_is_used_again() {
        let to = Arc::new(Mutex::new(enclave()));
        let connects = Arc::new(AtomicUsize::new(0));
        let mut c = Connection::new(Box::new(LocalConnector { to: to.clone(), fail_next: Arc::new(AtomicUsize::new(0)), connects: connects.clone() }), policy());
        let stale = Arc::new(Stale::default());
        c.watch(stale.clone());
        c.ready().await.unwrap();
        c.ready().await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        stale.mark();
        c.ready().await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        c.ready().await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2, "said once, replaced once");
    }

    fn policy() -> Policy {
        Policy { measurements: vec!["image-1".into()], simulated_root: Some(sim::root_public(&ROOT)), simulated_any_measurement: false }
    }

    /// One lost reply is weather, not a broken connection: the same bytes go down the same
    /// transport again, the enclave hands back the answer it already gave, and the Nym
    /// client is NOT rebuilt — which is what used to announce "Connecting to the mixnet"
    /// after every other tap, and left a spare session at the gateway each time.
    #[tokio::test]
    async fn a_lost_reply_does_not_throw_the_connection_away() {
        let to = Arc::new(Mutex::new(enclave()));
        let fail = Arc::new(AtomicUsize::new(0));
        let connects = Arc::new(AtomicUsize::new(0));
        let mut c = Connection::new(Box::new(LocalConnector { to: to.clone(), fail_next: fail.clone(), connects: connects.clone() }), policy());
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        c.call(&a, "dev.credit", &json!({ "toku": 100_000 })).await.unwrap();
        let before = connects.load(Ordering::SeqCst);
        fail.store(1, Ordering::SeqCst);
        let answer = c.call(&a, "chat", &json!({ "model": "mock", "messages": [{ "role": "user", "content": "hi" }], "maxTokens": 200 })).await.unwrap();
        let cost = answer["cost"].as_u64().unwrap_or_else(|| panic!("{answer}"));
        assert_eq!(connects.load(Ordering::SeqCst), before, "one lost reply must not rebuild the client");
        let b = c.call(&a, "balance", &json!({})).await.unwrap();
        assert_eq!(b["balance"]["total"].as_u64().unwrap(), 100_000 - cost, "the lost answer was not charged twice");
    }

    /// Twice is not weather. Then the connection itself is the suspect, a fresh one is
    /// built, and the question is still charged exactly once.
    #[tokio::test]
    async fn a_connection_that_keeps_failing_is_replaced_and_charged_once() {
        let to = Arc::new(Mutex::new(enclave()));
        let fail = Arc::new(AtomicUsize::new(0));
        let connects = Arc::new(AtomicUsize::new(0));
        let mut c = Connection::new(Box::new(LocalConnector { to: to.clone(), fail_next: fail.clone(), connects: connects.clone() }), policy());
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        c.call(&a, "dev.credit", &json!({ "toku": 100_000 })).await.unwrap();
        let before = connects.load(Ordering::SeqCst);
        fail.store(2, Ordering::SeqCst);
        let answer = c.call(&a, "chat", &json!({ "model": "mock", "messages": [{ "role": "user", "content": "hi" }], "maxTokens": 200 })).await.unwrap();
        let cost = answer["cost"].as_u64().unwrap_or_else(|| panic!("{answer}"));
        assert_eq!(connects.load(Ordering::SeqCst), before + 1, "reconnected once, after the second failure");
        let b = c.call(&a, "balance", &json!({})).await.unwrap();
        assert_eq!(b["balance"]["total"].as_u64().unwrap(), 100_000 - cost, "the lost answers were not charged twice");
    }

    #[tokio::test]
    async fn a_restarted_enclave_is_attested_again_without_the_app_noticing() {
        let to = Arc::new(Mutex::new(enclave()));
        let mut c = Connection::new(
            Box::new(LocalConnector { to: to.clone(), fail_next: Arc::new(AtomicUsize::new(0)), connects: Arc::new(AtomicUsize::new(0)) }),
            policy(),
        );
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        c.call(&a, "balance", &json!({})).await.unwrap();
        let first = c.session().unwrap().claims.clone();
        *to.lock().unwrap() = enclave(); // new keys, same image
        let b = c.call(&a, "balance", &json!({})).await.unwrap();
        assert_eq!(b["kind"], "balance");
        assert_eq!(c.session().unwrap().claims, first);
    }

    #[tokio::test]
    async fn an_enclave_this_app_does_not_trust_gets_nothing() {
        let to = Arc::new(Mutex::new(enclave()));
        let release = Policy { measurements: vec!["image-1".into()], ..Default::default() };
        let mut c = Connection::new(
            Box::new(LocalConnector { to, fail_next: Arc::new(AtomicUsize::new(0)), connects: Arc::new(AtomicUsize::new(0)) }),
            release,
        );
        let a = tokumai_core::account::from_mnemonic(PHRASE).unwrap();
        assert!(c.call(&a, "balance", &json!({})).await.is_err());
        assert!(c.session().is_none());
    }
}
