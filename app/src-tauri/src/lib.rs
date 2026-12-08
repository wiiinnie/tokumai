//! The tokumai app, desktop side. The interface is the web page in `public/`; everything it
//! asks for comes through the commands here, and everything that talks to the enclave goes
//! through `tokumai_client` — the same core the phone apps use.
//!
//! What lives here and nowhere else: the recovery phrase (encrypted under a keychain key,
//! `profile`), the chat history (`vault`), and the platform bits (save dialogs, the
//! browser). There is no money on the device: the balance is on the account, inside
//! the enclave, and comes back from the phrase on any device.

/// The StoreKit 2 bridge, and only on the platform that has a StoreKit.
#[cfg(target_os = "ios")]
mod iap_ios;
/// The picker, the photo library, the share sheet and the link opener — all native.
#[cfg(target_os = "ios")]
mod ios_native;
mod keystore;
mod owner;
mod palace;
mod support;
mod profile;
mod target;
mod vault;
mod voice;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{Mutex, Notify};
use tokumai_client::app::{BoxFuture, Connection, Connector, MixConnector};
use tokumai_client::gateways::{self, Directory, EntryChoice};
use tokumai_client::Transport;
use tokumai_core::account::{self, Account};

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    // Windows: Local, not Roaming — a domain profile would carry the encrypted profile and
    // the chat history to the server with the login.
    #[cfg(target_os = "windows")]
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    #[cfg(not(target_os = "windows"))]
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    // A debug build shares the bundle id with the installed app, and so its data folder:
    // it keeps a folder of its own, next to it, and never touches the real one.
    if cfg!(debug_assertions) {
        let name = format!("{}.dev", dir.file_name().and_then(|n| n.to_str()).unwrap_or("tokumai"));
        return Ok(dir.with_file_name(name));
    }
    Ok(dir)
}

/// The account's short, safe-to-show name: the first sixteen characters of its id in fours.
fn fingerprint(account_id: &str) -> String {
    account_id.as_bytes().chunks(4).take(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("-")
}

#[cfg(test)]
fn rand_hex(n: usize) -> String {
    hex::encode((0..n).map(|_| rand::random::<u8>()).collect::<Vec<u8>>())
}

// ---- the connection to the enclave ----------------------------------------------------

/// What the route display shows: the entry gateway of the live connection.
#[derive(Default)]
struct Route {
    entry: Option<String>,
    live: bool,
}

struct AppState {
    conn: Mutex<Option<Connection>>,
    /// Calls the route dead without waiting for `conn` to be free (`app_resumed`).
    stale: std::sync::Arc<tokumai_client::app::Stale>,
    /// Rung when the person stops waiting for an answer.
    cancel: Notify,
    route: std::sync::Mutex<Route>,
    /// Nym's directory and the operator's family, for the gateway picker and the route.
    directory: Mutex<Option<Directory>>,
    /// The catalogue and the plan ladder, read once per start.
    models: Mutex<Option<Value>>,
    ladder: Mutex<Option<Value>>,
    /// The three-word check in flight: the positions Rust drew, and the wrong answers of
    /// late (`phrase_check_verify`).
    phrase_check: std::sync::Mutex<PhraseCheck>,
    /// One visit of the Memory Palace to the enclave at a time; each makes a mixnet client
    /// of its own and drops it after — never the account's (`palace`).
    palace_net: Mutex<()>,
    /// One change of the palace file at a time (load → change → save).
    palace_local: std::sync::Mutex<()>,
    palace_syncing: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct PhraseCheck {
    /// The positions handed out by the last `phrase_check_start`, spent by one verify.
    challenge: Option<Vec<u32>>,
    /// When each wrong answer came, within `PHRASE_CHECK_WINDOW`.
    wrong: Vec<std::time::Instant>,
}

/// Wrong answers allowed before the check pauses, and for how long.
const PHRASE_CHECK_TRIES: usize = 5;
const PHRASE_CHECK_WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

impl Default for AppState {
    fn default() -> Self {
        AppState {
            conn: Mutex::new(None),
            stale: Default::default(),
            cancel: Notify::new(),
            route: Default::default(),
            directory: Mutex::new(None),
            models: Mutex::new(None),
            ladder: Mutex::new(None),
            phrase_check: std::sync::Mutex::new(PhraseCheck::default()),
            palace_net: Mutex::new(()),
            palace_local: std::sync::Mutex::new(()),
            palace_syncing: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// The mixnet connector, reporting its steps to the interface (the boot animation).
struct Reporting {
    inner: MixConnector,
    app: AppHandle,
}

impl Connector for Reporting {
    /// Passed on to the connector that owns the doors, or a door that went silent is
    /// tried again straight away.
    fn led_nowhere(&self) {
        self.inner.led_nowhere();
    }

    /// Beside the main one, for the minting of a note: nothing of it reaches the interface
    /// or the route display — it is not the connection the person is on.
    fn connect_aside(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
        self.inner.connect_aside()
    }

    fn connect(&self) -> BoxFuture<'_, Result<Box<dyn Transport>, String>> {
        Box::pin(async move {
            let st = self.app.state::<AppState>();
            match self.inner.connect().await {
                Ok(t) => {
                    let entry = self.inner.last_entry.lock().ok().and_then(|e| e.clone());
                    if let Ok(mut r) = st.route.lock() {
                        *r = Route { entry: entry.clone(), live: true };
                    }
                    Ok(t)
                }
                Err(e) => {
                    if let Ok(mut r) = st.route.lock() {
                        r.live = false;
                    }
                    let _ = self.app.emit("mixnet-phase", json!({ "step": "failed", "detail": e }));
                    Err(e)
                }
            }
        })
    }
}

fn entry_choice(p: &profile::Profile) -> EntryChoice {
    match &p.entry_gateway {
        Some(id) => EntryChoice::Chosen(id.clone()),
        None => EntryChoice::Random,
    }
}

fn new_connection(app: &AppHandle, p: &profile::Profile) -> Result<Connection, String> {
    let address = target::enclave_address()?;
    let mut inner = MixConnector::new(&address, entry_choice(p));
    inner.choose(p.enclave_door.clone());
    inner.traffic = p.traffic.map(|(cover_ms, mix_ms, send_ms, continuous)| tokumai_client::mix::Traffic { cover_ms, mix_ms, send_ms, continuous });
    // Each step as it starts, so the interface follows the real connection instead of a
    // timer: directory · gateway · cover · proof · ready.
    let steps = |app: AppHandle| -> tokumai_client::app::Steps {
        std::sync::Arc::new(move |step: &str| {
            let _ = app.emit("mixnet-phase", json!({ "step": step, "detail": "" }));
        })
    };
    inner.steps = Some(steps(app.clone()));
    // A long answer (a picture) comes in pieces; the wait says how many are in.
    let receiving = app.clone();
    inner.progress = Some(std::sync::Arc::new(move |have: usize, of: usize| {
        let _ = receiving.emit("reply-progress", json!({ "have": have, "of": of }));
    }));
    let connector = Reporting { inner, app: app.clone() };
    let mut conn = Connection::new(Box::new(connector), target::policy()?);
    conn.on_step(steps(app.clone()));
    conn.watch(app.state::<AppState>().stale.clone());
    Ok(conn)
}

fn current_account(app: &AppHandle) -> Result<Account, String> {
    let p = profile::load(&data_dir(app)?);
    let m = p.mnemonic.ok_or("no account on this device yet")?;
    account::from_mnemonic(&m)
}

/// One operation for the account on this device. Refusals from the enclave come back as
/// errors, with its own words.
async fn call(app: &AppHandle, op: &str, body: Value) -> Result<Value, String> {
    let account = current_account(app)?;
    call_as(app, &account, op, body).await
}

/// The same, signed by a given account.
async fn call_as(app: &AppHandle, account: &Account, op: &str, body: Value) -> Result<Value, String> {
    call_as_how(app, account, op, body, false).await
}

/// The same, over a mixnet client of its own that is dropped afterwards — the blind notes
/// are minted under a key made for that one request and thrown away, so the minting names
/// nobody (`notes`), and over a transport the account's own calls never used, so the
/// enclave's end cannot pair the two by their sender (`Connection::call_aside`).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
async fn call_aside_as(app: &AppHandle, account: &Account, op: &str, body: Value) -> Result<Value, String> {
    call_as_how(app, account, op, body, true).await
}

async fn call_as_how(app: &AppHandle, account: &Account, op: &str, body: Value, aside: bool) -> Result<Value, String> {
    let st = app.state::<AppState>();
    let mut guard = st.conn.lock().await;
    if guard.is_none() {
        // A connection that cannot even be BUILT — no enclave address in this build, no
        // policy — used to fail here in silence, and the interface sat on "Connecting to
        // tokumai…" for as long as anyone was willing to watch. There is nothing to retry
        // and nothing to wait for, so it says so at once. (2026-09-24, on the phone: a
        // build for a device cannot read the developing Mac's dev-data.)
        *guard = Some(new_connection(app, &profile::load(&data_dir(app)?)).inspect_err(|e| {
            let _ = app.emit("mixnet-phase", json!({ "step": "failed", "detail": e, "srv": true }));
        })?);
    }
    let conn = guard.as_mut().ok_or("no connection")?;
    // A blind note minted or spent: the Memory Palace keeps its requests away from this
    // moment, so the two never go out in one burst (`palace::SPEND_GAP_MS`).
    if op.starts_with("note.") {
        palace::LAST_SPEND_MS.store(palace::now_ms(), std::sync::atomic::Ordering::Relaxed);
    }
    let called = if aside { conn.call_aside(account, op, &body).await } else { conn.call(account, op, &body).await };
    let answer = match called {
        Ok(a) => {
            // An answer is also the best proof the enclave is there: whatever the chip
            // said while it was silent, it is wrong now.
            let _ = app.emit("mixnet-phase", json!({ "step": "ready", "detail": "alive" }));
            a
        }
        Err(e) => {
            // The route can be perfectly good while the enclave behind it is not
            // answering — it is restarting, or its host is stopped. Saying "mixnet
            // connected" then is true and useless; this is the difference.
            if enclave_silent(&e) {
                let _ = app.emit("mixnet-phase", json!({ "step": "failed", "detail": e, "srv": true }));
            }
            tell_if_unknown_image(app, &e);
            return Err(e);
        }
    };
    if answer.get("kind").and_then(|k| k.as_str()) == Some("error") {
        let msg = answer.get("error").and_then(|e| e.as_str()).unwrap_or("the enclave refused").to_string();
        // Marked, so the interface offers credit rather than a retry.
        // Two markers travel with a refusal, and both change what the caller does next.
        // "final" says the App Store transaction can never be credited — refunded, expired,
        // a chain that does not check out — so it must be acknowledged to Apple instead of
        // being re-sent forever. Dropping it here is why an hour of refused sandbox
        // purchases piled up as unfinished transactions, and why `purchase()` then kept
        // handing back the oldest, long-expired one: "this subscription has ended"
        // (2026-09-24, from the phone).
        if answer["final"] == true {
            return Err(format!("final: {msg}"));
        }
        return Err(if answer["noCredit"] == true { format!("NO_CREDIT: {msg}") } else { msg });
    }
    Ok(answer)
}

/// Whether a failure is the enclave's silence rather than the route's. The transport says
/// so when nothing at all comes back for long enough that a slow model is ruled out
/// (`tokumai_client::mix`), and attesting through every door in turn ends the same way.
fn enclave_silent(e: &str) -> bool {
    e.contains("not answering") || e.contains("no answer from the enclave")
}

/// The enclave proved itself, and it runs an image this build does not list
/// (`tokumai_attest`: "an image this app does not know"). Trying again cannot help: the
/// app is older than the image — or, far less likely, something else stands at the
/// address — and either way nothing is sent. The interface says so instead of
/// reconnecting for ever (2026-11-26: an old build in front of a new image retried and
/// retried, with no word about an update).
fn tell_if_unknown_image(app: &AppHandle, e: &str) {
    if e.contains("an image this app does not know") {
        let _ = app.emit("mixnet-phase", json!({ "step": "outdated", "detail": e }));
    }
}

/// Connect and attest, with or without an account: the proof needs none, and the interface
/// wants the route up (and the enclave known) before anything is asked.
async fn ensure_ready(app: &AppHandle) -> Result<(), String> {
    let st = app.state::<AppState>();
    let mut guard = st.conn.lock().await;
    if guard.is_none() {
        *guard = Some(new_connection(app, &profile::load(&data_dir(app)?))?);
    }
    let ready = guard.as_mut().ok_or("no connection")?.ready().await;
    if let Err(e) = &ready {
        if enclave_silent(e) {
            let _ = app.emit("mixnet-phase", json!({ "step": "failed", "detail": e, "srv": true }));
        }
        tell_if_unknown_image(app, e);
    }
    ready
}

/// Drop the connection, so the next call builds a new one (another gateway, another
/// account). Waits for a call in flight to finish first.
async fn reset_connection(app: &AppHandle) {
    let st = app.state::<AppState>();
    *st.conn.lock().await = None;
    if let Ok(mut r) = st.route.lock() {
        *r = Route::default();
    };
}

// ---- state ----------------------------------------------------------------------------

/// The enclave's plan ladder in the shape the plan sheet draws: one row per tier with its
/// monthly and yearly price in cents and what it saves against the entry tier. Empty when
/// plans are not sold by card here — the sheet then offers none.
fn ui_ladder(l: &Value) -> Value {
    if l["byCard"] != true {
        return json!([]);
    }
    let rows: Vec<Value> = l["tiers"]
        .as_array()
        .map(|tiers| {
            tiers
                .iter()
                .map(|t| {
                    let tier = t["tier"].as_u64().unwrap_or(0);
                    let cents = t["web"]["month"].as_u64().unwrap_or_else(|| t["cents"].as_u64().unwrap_or(0));
                    let yearly = t["web"]["year"].as_u64().unwrap_or_else(|| tokumai_core::subscription::yearly_cents(cents));
                    json!({ "tier": tier, "toku": t["toku"], "cents": cents, "yearlyCents": yearly,
                            "savesCents": tokumai_core::subscription::saving_cents(tier as usize) })
                })
                .collect()
        })
        .unwrap_or_default();
    json!(rows)
}

/// The plan as the sheet reads it (`toku_per_month` is its older name for the allowance).
/// The App Store plan's next renewal, as last read from the signed transactions
/// (`plan_renews_ms` in the profile). Kept here so `ui_plan` — called wherever a plan
/// summary passes to the interface — needs no profile and no await.
static PLAN_RENEWS_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn remember_renewal(p: &profile::Profile) {
    PLAN_RENEWS_MS.store(p.plan_renews_ms, std::sync::atomic::Ordering::Relaxed);
}

fn ui_plan(p: &Value) -> Value {
    if !p.is_object() {
        return Value::Null;
    }
    let mut p = p.clone();
    p["toku_per_month"] = p["tokuPerMonth"].clone();
    // A plan paid by note: the enclave knows only the MONTH the note bought, never the
    // day the plan was taken out, so its `periodEnd` is the month's end plus the grace in
    // which the next note may arrive — a deadline, not the renewal. The interface shows
    // the renewal, which this device knows from the App Store's own transaction. (App
    // Review 2026-10-11: "the date purchased does not reflect the reset date" — bought on
    // the 11th, the meter said "resets Nov 7".)
    if p["rail"] == "note" && p["active"] == true {
        let renews = PLAN_RENEWS_MS.load(std::sync::atomic::Ordering::Relaxed);
        if renews > 0 {
            p["periodEnd"] = json!(renews);
        }
    }
    p
}

/// The profile, with an account in it. A device that has none gets one here, without a
/// word: a key made on the device, nothing asked, nothing sent. Until 2026-11-26 the
/// first screen was "You need an account to chat" with two buttons, which App Review read
/// as registration before a purchase (5.1.1(v)) — and which was a decision nobody needs
/// to take before their first question. Writing the phrase down is offered after a plan
/// is bought, and waits in the menu until it is done. Not after "Remove": the person
/// took the account off this device and decides what comes next.
fn with_an_account(dir: &Path) -> profile::Profile {
    use std::sync::atomic::{AtomicBool, Ordering};
    // The keychain is asked once per start, not at every read of the state.
    static KEPT: AtomicBool = AtomicBool::new(false);
    let mut p = profile::load(dir);
    if p.mnemonic.is_none() && !p.removed {
        // The app was deleted and is back: the account it had is in the keychain
        // (`keystore::kept_phrase`), with the plan that was paid on it.
        let kept = keystore::kept_phrase().filter(|m| account::from_mnemonic(m).is_ok());
        let found = kept.is_some();
        p.mnemonic = Some(kept.unwrap_or_else(|| account::create_account().mnemonic));
        // Whether it was ever written down went with the app: the backup is offered again.
        p.phrase_verified = false;
        if profile::save(dir, &p).is_err() {
            p.mnemonic = None; // not kept: better none than one that is gone at the next start
        } else if found {
            log::warn!("[profile] the account this device had before is back, from the keychain");
            KEPT.store(true, Ordering::Relaxed);
        }
    }
    // An account from before 2026-11-27 is not in the keychain yet; a new one neither.
    if let Some(m) = p.mnemonic.as_deref() {
        if !KEPT.swap(true, Ordering::Relaxed) && keystore::kept_phrase().as_deref() != Some(m) {
            keystore::keep_phrase(m);
        }
    }
    p
}

fn account_json(p: &profile::Profile) -> Value {
    match p.mnemonic.as_deref().map(account::from_mnemonic) {
        Some(Ok(a)) => // The whole id beside its first sixteen characters: support looks an account up
        // by it, and the person can add it to a report (never sent by itself).
        json!({ "fingerprint": fingerprint(&a.account_id), "accountId": a.account_id, "phraseVerified": p.phrase_verified }),
        _ => Value::Null,
    }
}

/// What the interface can know without the network: read first at launch, so a slow
/// connect never makes the app claim there is no account.
#[tauri::command]
fn local_state(app: AppHandle) -> Result<Value, String> {
    let p = with_an_account(&data_dir(&app)?);
    remember_renewal(&p);
    Ok(json!({ "account": account_json(&p), "server": target::enclave_door().ok() }))
}

/// What the interface shows of a `balance` answer from the enclave (`{ balance, plan }`):
/// the one number, the allowance, the prepaid credit, the plan. Read the same way at
/// start and at every heartbeat, so the two can never disagree.
fn balance_fields(out: &mut Value, b: &Value) {
    let bal = &b["balance"];
    out["balance"] = bal["total"].clone();
    out["allowance"] = json!({ "left": bal["allowance"], "endsMs": bal["allowance_ends_ms"] });
    let prepaid: u64 = bal["prepaid"].as_array().map(|l| l.iter().filter_map(|x| x[0].as_u64()).sum()).unwrap_or(0);
    out["prepaid"] = json!(prepaid);
    out["plan"] = ui_plan(&b["plan"]);
}

/// Everything the interface shows: account, balance, plan, models, the plan ladder.
#[tauri::command]
async fn state(app: AppHandle) -> Result<Value, String> {
    let p = with_an_account(&data_dir(&app)?);
    let mut out = json!({
        // Developer tools exist only in a debug build.
        "devBuild": cfg!(debug_assertions),
        "appVersion": app.package_info().version.to_string(),
        "account": account_json(&p),
        "server": target::enclave_door().ok(),
        "balance": 0,
        "models": [],
        // Blind notes minted and not yet redeemed: a month that will join at its moment.
        "notesWaiting": p.notes.len(),
    });
    let st = app.state::<AppState>();
    if p.mnemonic.is_none() {
        if let Some(conn) = st.conn.lock().await.as_ref() {
            if let Some(s) = conn.session() {
                out["attested"] = json!({ "platform": s.claims.platform, "measurement": s.claims.measurement });
            }
        }
        return Ok(out);
    }
    // One round trip for balance, catalogue and plans: over the mixnet each costs about
    // three seconds, and the app used to make three of them before its first screen.
    match call(&app, "start", json!({})).await {
        Ok(r) => {
            balance_fields(&mut out, &r["balance"]);
            if r["models"].as_array().is_some_and(|m| !m.is_empty()) {
                *st.models.lock().await = Some(r["models"].clone());
            }
            if r["plans"].is_object() {
                *st.ladder.lock().await = Some(r["plans"].clone());
            }
        }
        Err(e) => out["error"] = json!(e),
    }
    out["models"] = st.models.lock().await.clone().unwrap_or(json!([]));
    let ladder = st.ladder.lock().await.clone().unwrap_or(Value::Null);
    out["plans"] = ui_ladder(&ladder);
    out["consentVersion"] = ladder["consentVersion"].clone();
    if let Some(conn) = st.conn.lock().await.as_ref() {
        if let Some(s) = conn.session() {
            out["attested"] = json!({ "platform": s.claims.platform, "measurement": s.claims.measurement });
        }
    }
    Ok(out)
}

// ---- the account ----------------------------------------------------------------------

/// The palace's copy on this device goes with the phrase (a new phrase, a new palace; the
/// same phrase brings it back from the enclave). Thrown away BEFORE the phrase changes
/// and under the lock a palace visit checks: a visit in flight then writes nothing more,
/// instead of carrying one account's memory into the next account's file (audit R4).
fn forget_palace(app: &AppHandle, dir: &std::path::Path) {
    let st = app.state::<AppState>();
    let _one = st.palace_local.lock();
    palace::forget(dir);
}

#[tauri::command]
async fn account_new(app: AppHandle, force: Option<bool>) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    if p.mnemonic.is_some() && !force.unwrap_or(false) {
        return Err("there is already an account on this device".into());
    }
    let a = account::create_account();
    forget_palace(&app, &dir);
    p.mnemonic = Some(a.mnemonic.clone());
    // A new phrase is not yet written down: the menu offers the three-word check.
    p.phrase_verified = false;
    p.removed = false;
    p.pending_plan_session = None;
    profile::save(&dir, &p)?;
    keystore::keep_phrase(&a.mnemonic);
    forget_account_caches(&app).await;
    Ok(json!({ "mnemonic": a.mnemonic, "fingerprint": fingerprint(&a.account_id) }))
}

#[tauri::command]
async fn account_restore(app: AppHandle, mnemonic: String) -> Result<Value, String> {
    let a = account::from_mnemonic(mnemonic.trim())?;
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    forget_palace(&app, &dir);
    p.mnemonic = Some(a.mnemonic.clone());
    // Typing all the words is the proof they are written down.
    p.phrase_verified = true;
    p.removed = false;
    p.pending_plan_session = None;
    profile::save(&dir, &p)?;
    keystore::keep_phrase(&a.mnemonic);
    forget_account_caches(&app).await;
    Ok(json!({ "fingerprint": fingerprint(&a.account_id) }))
}

/// Remove the phrase from this device. The account and its balance stay in the enclave;
/// the phrase brings them back.
#[tauri::command]
async fn account_delete(app: AppHandle) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    forget_palace(&app, &dir);
    p.mnemonic = None;
    p.phrase_verified = false;
    p.removed = true;
    p.pending_plan_session = None;
    profile::save(&dir, &p)?;
    // From the keychain too, or the next install would bring back what was removed.
    keystore::forget_phrase();
    forget_account_caches(&app).await;
    Ok(json!({ "ok": true }))
}

async fn forget_account_caches(app: &AppHandle) {
    let st = app.state::<AppState>();
    *st.ladder.lock().await = None;
}

#[tauri::command]
async fn account_reveal(app: AppHandle) -> Result<Value, String> {
    // iOS: the words are drawn by UIKit behind Face ID and never cross into the webview.
    // Nothing is returned here but the fact that the native sheet was raised.
    #[cfg(target_os = "ios")]
    {
        let dir = data_dir(&app)?;
        if profile::load(&dir).mnemonic.is_none() {
            return Err("no account".into());
        }
        let handle = app.clone();
        app.run_on_main_thread(move || ios_native::secure::reveal_phrase(handle, dir, "Your recovery phrase")).map_err(|e| e.to_string())?;
        return Ok(json!({ "native": true }));
    }
    #[cfg(not(target_os = "ios"))]
    {
        let p = profile::load(&data_dir(&app)?);
        let m = p.mnemonic.ok_or("no account")?;
        // The person at the device, not whoever found it unlocked (owner.rs).
        owner::confirm(&app, "Show your recovery phrase").await?;
        Ok(json!({ "mnemonic": m }))
    }
}

/// The phrase and a QR code of it, to set up another device.
#[tauri::command]
async fn account_migrate_qr(app: AppHandle) -> Result<Value, String> {
    // iOS: no QR. A QR of the phrase IS the phrase — drawing it in the page would put the
    // words there in another costume. The native sheet shows them instead, and the other
    // device is set up by typing or by pasting from it.
    #[cfg(target_os = "ios")]
    {
        let dir = data_dir(&app)?;
        if profile::load(&dir).mnemonic.is_none() {
            return Err("no account".into());
        }
        let handle = app.clone();
        app.run_on_main_thread(move || ios_native::secure::reveal_phrase(handle, dir, "Move to another device")).map_err(|e| e.to_string())?;
        return Ok(json!({ "native": true }));
    }
    #[cfg(not(target_os = "ios"))]
    {
    let p = profile::load(&data_dir(&app)?);
    let m = p.mnemonic.ok_or("no account")?;
    owner::confirm(&app, "Show your recovery phrase to move it to another device").await?;
    let qr = qrcode::QrCode::new(m.as_bytes())
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(200, 200).quiet_zone(true).build())
        .unwrap_or_default();
    Ok(json!({ "mnemonic": m, "qr": qr }))
    }
}

/// The three-word check, step one: three positions, fresh on every call. The words never
/// go to the interface — it gets numbers, sends back what was typed, and hears yes or no.
///
/// Rust keeps the positions it drew: a verify answers only for them, once, and five wrong
/// answers pause the check for a while. Without that the check was a word-by-word oracle
/// for whatever ran in the webview — ask about one position at a time, 2048 words each,
/// and the whole phrase falls out in seconds, on iOS past the native screen that exists so
/// the words never enter the webview at all (audit H6, 2026-10-05).
#[tauri::command]
fn phrase_check_start(app: AppHandle, state: State<'_, AppState>) -> Result<Value, String> {
    let p = profile::load(&data_dir(&app)?);
    let n = p.mnemonic.as_deref().map(|m| m.split_whitespace().count()).ok_or("no account")?;
    use rand::seq::SliceRandom;
    let mut all: Vec<u32> = (1..=n as u32).collect();
    all.shuffle(&mut rand::rngs::OsRng);
    let mut pick: Vec<u32> = all.into_iter().take(3).collect();
    pick.sort_unstable();
    state.phrase_check.lock().map_err(|_| "busy")?.challenge = Some(pick.clone());
    Ok(json!({ "positions": pick, "total": n, "verified": p.phrase_verified }))
}

/// Step two. Case and surrounding space are forgiven; which word was wrong is not said.
#[tauri::command]
fn phrase_check_verify(app: AppHandle, state: State<'_, AppState>, positions: Vec<u32>, words: Vec<String>) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    let m = p.mnemonic.clone().ok_or("no account")?;
    let all: Vec<&str> = m.split_whitespace().collect();
    let mut check = state.phrase_check.lock().map_err(|_| "busy")?;
    check.wrong.retain(|at| at.elapsed() < PHRASE_CHECK_WINDOW);
    if check.wrong.len() >= PHRASE_CHECK_TRIES {
        return Err("too many wrong answers — the check pauses for a quarter of an hour".into());
    }
    // One challenge, one answer: the positions must be the ones drawn, and are spent now,
    // right or wrong — a wrong answer draws three new ones (the interface asks).
    let Some(drawn) = check.challenge.take() else { return Err("the check was not started — three new words".into()) };
    if positions != drawn || words.len() != 3 {
        return Err("those are not the words asked for — three new words".into());
    }
    // Every word is compared, whatever the first said: no early answer to time.
    let ok = positions.iter().zip(words.iter()).fold(true, |ok, (pos, typed)| {
        let idx = (*pos as usize).wrapping_sub(1);
        all.get(idx).is_some_and(|real| real.eq_ignore_ascii_case(typed.trim())) & ok
    });
    if ok {
        check.wrong.clear();
    } else {
        check.wrong.push(std::time::Instant::now());
    }
    drop(check);
    if ok && !p.phrase_verified {
        p.phrase_verified = true;
        profile::save(&dir, &p)?;
    }
    Ok(json!({ "ok": ok }))
}

/// The iCloud Keychain copy of the phrase is an iPhone feature.
#[tauri::command]
fn phrase_backup_get() -> Value {
    json!({ "available": false, "on": false })
}

// ---- chat -----------------------------------------------------------------------------

/// One question. Pictures and PDFs travel inside the messages (`attachments`); the mixnet
/// framing carries big requests in parts. Stopping the wait (`cancel_chat`) drops this
/// call; the enclave may still answer, and a resend of the same question is charged once.
#[tauri::command]
async fn chat(
    app: AppHandle,
    model: String,
    messages: Value,
    max_tokens: Option<u64>,
    live: Option<bool>,
    thinking_budget: Option<u64>,
    image_size: Option<String>,
    lossless: Option<bool>,
    memory: Option<Value>,
) -> Result<Value, String> {
    let mut body = json!({
        "model": model, "messages": messages, "maxTokens": max_tokens, "live": live.unwrap_or(false),
        "thinkingBudget": thinking_budget, "imageSize": image_size, "lossless": lossless.unwrap_or(false),
    });
    // The Memory Palace's index (titles and descriptions of what this chat's Space may read):
    // the model may then ask for a file with `read_memory` (the answer's `toolCalls`).
    let index_len = memory.as_ref().and_then(|m| m["index"].as_array().map(Vec::len)).unwrap_or(0);
    if let Some(m) = memory.filter(|m| m["index"].as_array().is_some_and(|a| !a.is_empty())) {
        body["memory"] = m;
    }
    // Which question could read the palace, and whether it did: the model, search on or
    // off, how many files the index named, and the turn's tool messages so far. No content.
    let tool_turns = body["messages"].as_array().map(|a| a.iter().filter(|m| m["role"] == "tool").count()).unwrap_or(0);
    log::info!("[palace] chat {model}: live {}, index {index_len}, memory read so far {tool_turns}", body["live"]);
    let _ = app.emit("chat-sent", ());
    let st = app.state::<AppState>();
    let mut answer = tokio::select! {
        a = Box::pin(call(&app, "chat", body)) => match a {
            Ok(a) => a,
            Err(e) => {
                // Said in the log too: a request the interface makes in the background (the
                // palace's extraction) has nobody looking at its error.
                log::warn!("[chat] {model}: {e}");
                return Err(e);
            }
        },
        _ = st.cancel.notified() => return Err("stopped".into()),
    };
    if index_len > 0 {
        log::info!("[palace] the model asked to read {} file(s)", answer["toolCalls"].as_array().map(Vec::len).unwrap_or(0));
    }
    // The footer's words for what the answer took and what it cost.
    let u = answer["usage"].clone();
    answer["usage"] = json!({
        "inputTokens": u["input"], "outputTokens": u["output"], "cachedInputTokens": u["cachedInput"],
        "imageSize": u["imageSize"], "searches": u["searches"],
        "billing": { "priceToku": answer["cost"], "estimated": answer["estimated"], "model": model, "pricingVersion": "the enclave's own" },
    });
    Ok(answer)
}

#[tauri::command]
fn cancel_chat(state: State<'_, AppState>) {
    state.cancel.notify_waiters();
}

// ---- plans ----------------------------------------------------------------------------

/// The ladder: tiers, allowances, card prices (from Stripe, read by the enclave), in the
/// sheet's shape.
#[tauri::command]
async fn plan_ladder(app: AppHandle) -> Result<Value, String> {
    let l = call(&app, "plans", json!({})).await?;
    *app.state::<AppState>().ladder.lock().await = Some(l.clone());
    Ok(ui_ladder(&l))
}

/// Order a plan by card. `consent` carries the two confirmations and the version of the
/// text they were given to; without them the enclave refuses. Returns the Stripe page.
/// The checkout is opened under a claim of the phrase, not by the account (`cards`).
#[tauri::command]
async fn plan_checkout(app: AppHandle, tier: u64, yearly: bool, consent: Value) -> Result<Value, String> {
    // After a restore the claims already used are not known yet; a checkout under one of
    // them would still be found, but beside another subscription.
    if let Err(e) = card_discover(&app).await {
        log::warn!("[cards] before a checkout: {e}");
    }
    let (dir, p, account) = card_profile(&app)?;
    let k = p.pending_card.as_ref().map(|c| c.k).unwrap_or_else(|| next_claim(&p));
    let tag = core_notes::claim_tag(&core_notes::card_claim(&account.note_seed(), k));
    let r = card_call(&app, "card.open", json!({ "tier": tier, "yearly": yearly, "consent": consent, "tag": tag })).await?;
    let session = r["session"].as_str().unwrap_or("").to_string();
    let checkout = r["checkout"].as_str().unwrap_or("").to_string();
    if session.is_empty() || !checkout.starts_with("https://") {
        return Err("no checkout came back — plans may not be on sale here".into());
    }
    let mut p = profile::load(&dir);
    p.pending_card = Some(profile::PendingCard { session, k });
    p.pending_plan_session = None;
    profile::save(&dir, &p)?;
    Ok(json!({ "checkout": checkout, "expiresAt": r["expiresAt"] }))
}

/// Whether the open checkout was paid: none | pending | paid (with the plan).
#[tauri::command]
async fn plan_poll(app: AppHandle) -> Result<Value, String> {
    let (dir, p, account) = card_profile(&app)?;
    // A checkout opened by an earlier build, for the account (the legacy path).
    if let Some(session) = p.pending_plan_session.clone() {
        let r = call(&app, "plan.status", json!({ "session": session })).await?;
        if r["kind"] == "plan.paid" {
            let mut p = profile::load(&dir);
            p.pending_plan_session = None;
            profile::save(&dir, &p)?;
            return Ok(json!({ "status": "paid", "plan": ui_plan(&r["plan"]) }));
        }
        return Ok(json!({ "status": "pending" }));
    }
    let Some(pending) = p.pending_card.clone() else { return Ok(json!({ "status": "none" })) };
    let claim = card_claim_hex(&account, pending.k);
    let r = match card_call(&app, "card.claim", json!({ "session": pending.session, "claim": claim })).await {
        Ok(r) => r,
        Err(e) if e.starts_with("final: ") => {
            let mut p = profile::load(&dir);
            p.pending_card = None;
            profile::save(&dir, &p)?;
            card_route_close().await;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    if r["kind"] != "card.paid" {
        return Ok(json!({ "status": "pending" }));
    }
    let sub = r["subscription"].as_str().unwrap_or("").to_string();
    {
        let mut p = profile::load(&dir);
        if !sub.is_empty() && !p.cards.iter().any(|c| c.sub == sub) {
            p.cards.push(profile::CardSub { k: pending.k, sub: sub.clone(), ..Default::default() });
        }
        p.cards_scanned = true;
        profile::save(&dir, &p)?;
    }
    // Paid: the months become notes, and the first one the plan.
    let s = card_sync(&app).await?;
    let rail = format!("stripe:{sub}");
    let p = profile::load(&dir);
    let held = p.notes.iter().chain(p.spent.iter()).any(|n| n.rail == rail);
    if s["plan"].is_null() && !held {
        // Paid, and the note not made yet (Stripe slow to show the invoice, the route
        // down): the checkout stays pending and the next poll tries again.
        return Ok(json!({ "status": "pending", "trouble": s["trouble"] }));
    }
    let mut p = p;
    p.pending_card = None;
    profile::save(&dir, &p)?;
    let plan = if s["plan"].is_null() { call(&app, "balance", json!({})).await.map(|b| ui_plan(&b["plan"])).unwrap_or(Value::Null) } else { s["plan"].clone() };
    Ok(json!({ "status": "paid", "plan": plan }))
}

/// Another tier for a card plan. A plan bound to the account (the legacy path) changes at
/// once, as before; a plan paid by notes changes from its next period (`cards`).
#[tauri::command]
async fn plan_change(app: AppHandle, tier: u64, yearly: bool) -> Result<Value, String> {
    let balance = call(&app, "balance", json!({})).await?;
    if balance["plan"]["rail"] == "stripe" {
        let mut r = call(&app, "plan.change", json!({ "tier": tier, "yearly": yearly })).await?;
        r["plan"] = ui_plan(&r["plan"]);
        return Ok(r);
    }
    let (_, p, account) = card_profile(&app)?;
    // The newest subscription is the running one: a phrase holds one plan at a time.
    let card = p.cards.iter().filter(|c| !c.ended).max_by_key(|c| c.k).cloned().ok_or("no running card plan is known on this device")?;
    let r = card_call(&app, "card.change", json!({ "subscription": card.sub, "claim": card_claim_hex(&account, card.k), "tier": tier, "yearly": yearly })).await;
    card_route_close().await;
    let r = r?;
    Ok(json!({ "kind": "plan.changed", "added": 0, "fromMs": r["fromMs"], "plan": ui_plan(&balance["plan"]) }))
}

/// Forget an open checkout. Nothing is cancelled: an unpaid Stripe checkout expires. If
/// it was paid after all, the next sync finds it under its claim.
#[tauri::command]
async fn plan_forget(app: AppHandle) -> Result<Value, String> {
    let (dir, mut p, _) = card_profile(&app)?;
    p.pending_plan_session = None;
    if p.pending_card.take().is_some() {
        p.cards_scanned = false;
    }
    profile::save(&dir, &p)?;
    card_route_close().await;
    Ok(json!({ "ok": true }))
}

// ---- plans bought through the App Store -------------------------------------------------
//
// Three commands, and the shape of all three is the same: ask StoreKit, hand Apple's signed
// transaction to the enclave, and acknowledge it to Apple only once the enclave says the
// plan is granted. Nothing on the device decides what was bought — the device cannot be
// trusted about money, and the JWS is checked against Apple's pinned root inside the
// enclave (`apple.rs`).
//
// Which product ids exist is the enclave's word too: they are compiled into its image and
// come back with `plans`, so an app that was built against an older list cannot invent one.

/// The product ids the enclave sells, from its own `plans` answer.
#[cfg(target_os = "ios")]
async fn appstore_ids(app: &AppHandle) -> Result<(Vec<String>, Vec<String>), String> {
    let l = call(app, "plans", json!({})).await?;
    let ids = |k: &str| -> Vec<String> {
        l["appStore"][k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    Ok((ids("plans"), ids("credit")))
}

/// What is on sale here: the enclave's ids, priced by the App Store in the reader's own
/// currency. `missing` is not noise — it is the only way to tell "Apple has not published
/// this one yet" from "we asked for the wrong string", and App Store Connect says neither.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn iap_offers(app: AppHandle) -> Result<Value, String> {
    let (plans, credit) = appstore_ids(&app).await?;
    let mut all = plans.clone();
    all.extend(credit.iter().cloned());
    if all.is_empty() {
        return Ok(json!({ "plans": [], "credit": [], "missing": [] }));
    }
    let answer = iap_ios::products(&all).await?;
    let of = |ids: &[String]| -> Value {
        let rows: Vec<Value> = answer["products"]
            .as_array()
            .map(|ps| ps.iter().filter(|p| ids.iter().any(|i| p["id"] == i.as_str())).cloned().collect())
            .unwrap_or_default();
        json!(rows)
    };
    Ok(json!({ "plans": of(&plans), "credit": of(&credit), "missing": answer["missing"] }))
}

/// Buy one product: Apple's sheet, then the enclave, then — and only then — the
/// acknowledgement to Apple. A transaction left unfinished is re-sent by `iap_sync` on the
/// next launch, so a crash between paying and crediting costs nobody anything.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn iap_buy(app: AppHandle, product_id: String) -> Result<Value, String> {
    let (plans, credit) = appstore_ids(&app).await?;
    if !plans.contains(&product_id) && !credit.contains(&product_id) {
        return Err("that product is not sold here".into());
    }
    // StoreKit (seen in the sandbox, 2026-09-24 and 2026-11-23) answers a purchase with an
    // earlier transaction of the same product that was never finished — long ended — in
    // place of a new one. Such a transaction is finished and the purchase asked once more.
    let mut tries = 0;
    let jws = loop {
        tries += 1;
        let bought = iap_ios::purchase(&product_id).await?;
        match bought["status"].as_str().unwrap_or("") {
            "cancelled" => return Ok(json!({ "status": "cancelled" })),
            // "Ask to Buy": a parent has to approve, and the transaction turns up later.
            "pending" => return Ok(json!({ "status": "pending" })),
            _ => {}
        }
        let jws = bought["jws"].as_str().unwrap_or("").to_string();
        if jws.is_empty() {
            return Err("the App Store returned no signed transaction".into());
        }
        let ended = paid_from_jws(&jws).is_some_and(|p| p.until_ms <= tokumai_proto::now_ms());
        if !ended {
            break jws;
        }
        let tx = bought["transactionId"].as_str().unwrap_or("");
        let c = jws_claims(&jws).unwrap_or(Value::Null);
        log::warn!(
            "[notes] the App Store answered with an ended transaction {tx}; finished, asking again (product {}, original {}, purchased {}, expires {}, signed {}, env {}, now {})",
            c["productId"], c["originalTransactionId"], c["purchaseDate"], c["expiresDate"], c["signedDate"], c["environment"], tokumai_proto::now_ms()
        );
        if !tx.is_empty() {
            let _ = iap_ios::finish(tx).await;
        }
        if tries >= 2 {
            return Err("The App Store handed back an earlier purchase that has ended. It is cleared now: please try once more.".into());
        }
    };
    // The purchase becomes notes, and the notes become the month — the same path a launch
    // takes, so a crash between paying and minting costs nobody anything: Apple keeps
    // offering the transaction until it is finished, and the sync finishes it once minted.
    // The App Store's sheet is done, and what follows takes the mixnet some twenty seconds:
    // the interface says "paid" from here on, not that a checkout is being raised.
    let _ = app.emit("iap-phase", json!({ "step": "paid" }));
    let r = notes_sync(&app).await?;
    // Judged by THIS purchase's own payment, not by whatever else Apple still holds: an
    // old, long-expired sandbox transaction refused on the way must not turn a good
    // purchase into "this subscription has ended", nor hide that this one bought nothing.
    let rail = paid_from_jws(&jws).map(|p| p.rail);
    let mine: Vec<&Value> = r["outcomes"].as_array().map(|o| o.iter().filter(|x| rail.as_deref().is_some_and(|rl| x["rail"] == rl)).collect()).unwrap_or_default();
    // The note is minted; the month is there once it is redeemed. `notes_sync` tried once
    // and says nothing when that failed (the route is often being rebuilt just then: the
    // App Store's sheet had the app in the background), so: once more here, and the
    // balance as the enclave has it goes back with the answer — the interface shows it
    // without asking again. Until 2026-11-27 a paid plan could stand at nothing until
    // "Check balance" was tapped.
    let mut balance = match call(&app, "balance", json!({})).await {
        Ok(b) => Some(b),
        Err(e) => {
            log::warn!("[notes] no balance after the purchase: {e}");
            None
        }
    };
    if !balance.as_ref().is_some_and(has_room) && !profile::load(&data_dir(&app)?).notes.is_empty() {
        log::warn!("[notes] paid, minted, but the month is not there yet; redeeming once more");
        match redeem_due(&app, true).await {
            Ok(Some(_)) => balance = call(&app, "balance", json!({})).await.ok(),
            Ok(None) => {}
            Err(e) => log::warn!("[notes] the second redemption did not go through either: {e}"),
        }
    }
    let active = r["plan"]["active"] == true || balance.as_ref().is_some_and(|b| b["plan"]["active"] == true);
    if active || mine.iter().any(|x| x["result"] == "minted") {
        let mut out = json!({ "status": "ok", "plan": r["plan"] });
        if let Some(b) = &balance {
            balance_fields(&mut out, b);
        }
        return Ok(out);
    }
    // The month of this payment went to another phrase: the note was made before (on this
    // device, for the account that was here then) or the enclave has one for it already.
    let this_month = core_notes::epoch_of_ms(tokumai_proto::now_ms());
    let elsewhere = mine.iter().any(|x| x["epoch"] == this_month) && mine.iter().filter(|x| x["epoch"] == this_month).any(|x| {
        x["result"] == "done" || x["error"].as_str().is_some_and(|e| e.contains("already minted") || e.contains("already pays a plan"))
    });
    if elsewhere {
        return Err("This subscription has already paid for this month on another account. From next month on, it pays for this one.".into());
    }
    if let Some(e) = mine.iter().find_map(|x| x["error"].as_str()) {
        return Err(e.trim_start_matches("final: ").to_string());
    }
    Err("Apple took the payment, but no month has been credited yet. It is tried again the next time the app starts.".into())
}

/// Every transaction Apple still holds for this Apple ID, handed to the enclave.
///
/// Two lists, for two different silences. `currentEntitlements` carries the live
/// subscription, which matters because a RENEWAL never reaches the app as a purchase —
/// StoreKit charges the card in the background and the app only learns of it by asking.
/// `unfinished` carries anything paid but not yet acknowledged, which is what a crash
/// between paying and crediting leaves behind.
///
/// `restore` is passed through to the enclave, and only a deliberate "Restore purchases"
/// may set it: it is the one flag that moves a plan from another account to this one.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn iap_sync(app: AppHandle, restore: bool) -> Result<Value, String> {
    // "Restore" used to be the one call allowed to move a plan between accounts. With
    // notes there is nothing to move: the notes of a phrase are the phrase's, on any
    // device, and the enclave signs them again for a restored phone.
    let _ = restore;
    notes_sync(&app).await
}

#[cfg(not(target_os = "ios"))]
#[tauri::command]
async fn iap_offers(_app: AppHandle) -> Result<Value, String> {
    Err("App Store purchases exist only on iOS".into())
}

#[cfg(not(target_os = "ios"))]
#[tauri::command]
async fn iap_buy(_app: AppHandle, _product_id: String) -> Result<Value, String> {
    Err("App Store purchases exist only on iOS".into())
}

/// Outside the App Store the plans are bought by card, and their months become notes
/// the same way (`card_sync`): at launch, and after a restore from the phrase.
#[cfg(not(target_os = "ios"))]
#[tauri::command]
async fn iap_sync(app: AppHandle, _restore: bool) -> Result<Value, String> {
    card_sync(&app).await
}

// ---- the route and the entry gateway (rule A1) ------------------------------------------

async fn directory(app: &AppHandle) -> Result<Directory, String> {
    let st = app.state::<AppState>();
    let mut d = st.directory.lock().await;
    if d.is_none() {
        *d = Some(gateways::fetch().await?);
    }
    d.clone().ok_or_else(|| "no directory".into())
}

fn edge(dir: Option<&Directory>, id: &str) -> Value {
    let g = dir.and_then(|d| d.gateways.iter().find(|g| g.id == id));
    json!({ "id": id, "country": g.map(|g| g.country.as_str()).unwrap_or(""), "host": g.map(|g| g.host.as_str()).unwrap_or("") })
}

/// The two ends of the route that can honestly be known: this app's entry gateway, and
/// the gateway the enclave sits behind. The mix hops between change with every packet.
#[tauri::command]
async fn mixnet_route(app: AppHandle) -> Result<Value, String> {
    let p = profile::load(&data_dir(&app)?);
    let (entry, live) = {
        let st = app.state::<AppState>();
        let r = st.route.lock().map_err(|_| "unavailable")?;
        (r.entry.clone(), r.live)
    };
    if !live {
        // The interface polls this while it shows "connecting": make sure someone is.
        let h = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Ok(g) = h.state::<AppState>().conn.try_lock() {
                let idle = g.as_ref().map(|c| !c.has_transport()).unwrap_or(true);
                drop(g);
                if idle {
                    let _ = ensure_ready(&h).await;
                }
            }
        });
    }
    let dir = app.state::<AppState>().directory.lock().await.clone();
    let exit = target::enclave_door().ok().and_then(|a| gateways::gateway_of(&a).map(str::to_string));
    Ok(json!({
        "entry": entry.as_deref().map(|id| edge(dir.as_ref(), id)),
        "exit": exit.as_deref().map(|id| edge(dir.as_ref(), id)),
        "chosen": p.entry_gateway,
        "random": p.entry_gateway.is_none(),
        "live": live,
    }))
}

/// The entry gateways the app may use: Nym's directory without the operator's family and
/// without the enclave's own gateway.
#[tauri::command]
async fn list_entry_gateways(app: AppHandle) -> Result<Value, String> {
    let d = directory(&app).await?;
    let address = target::enclave_door().unwrap_or_default();
    let mut list: Vec<Value> = gateways::candidates(&d, &address)
        .into_iter()
        .map(|g| json!({ "id": g.id, "country": g.country, "host": g.host, "entry": true }))
        .collect();
    list.sort_by(|a, b| a["country"].as_str().cmp(&b["country"].as_str()).then(a["host"].as_str().cmp(&b["host"].as_str())));
    Ok(json!(list))
}

/// Pick an entry gateway (or clear the pick, with null, for a random one each time).
#[tauri::command]
async fn set_entry_gateway(app: AppHandle, id: Option<String>) -> Result<Value, String> {
    let id = id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(chosen) = &id {
        let d = directory(&app).await?;
        gateways::pick(&d, &EntryChoice::Chosen(chosen.clone()), &target::enclave_door().unwrap_or_default())?;
    }
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    p.entry_gateway = id.clone();
    profile::save(&dir, &p)?;
    reset_connection(&app).await;
    Ok(json!({ "entry_gateway": id, "entry_random": id.is_none() }))
}

/// The enclave's front doors and which one is in use — one per gateway we run, all the
/// same enclave behind them (`MixConnector`).
#[tauri::command]
fn enclave_doors(app: AppHandle) -> Value {
    let chosen = profile::load(&data_dir(&app).unwrap_or_default()).enclave_door;
    let doors: Vec<Value> = target::enclave_address()
        .unwrap_or_default()
        .split(',')
        .filter(|a| !a.trim().is_empty())
        .map(|address| {
            let gateway = gateways::gateway_of(address).unwrap_or_default().to_string();
            json!({ "address": address, "gateway": gateway, "name": gateways::OPERATOR_NAMES.iter().find(|(g, _)| *g == gateway).map(|(_, n)| *n).unwrap_or("") })
        })
        .collect();
    json!({ "doors": doors, "chosen": chosen })
}

/// Pick a door (`None` = whichever answers). The connection is rebuilt, as it is when the
/// entry gateway changes.
#[tauri::command]
async fn set_enclave_door(app: AppHandle, address: Option<String>) -> Result<Value, String> {
    let address = address.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    let all = target::enclave_address().unwrap_or_default();
    if let Some(a) = &address {
        if !all.split(',').any(|d| d.trim() == a) {
            return Err("that is not one of this enclave's doors".into());
        }
    }
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    p.enclave_door = address.clone();
    profile::save(&dir, &p)?;
    reset_connection(&app).await;
    Ok(json!({ "chosen": address }))
}

#[tauri::command]
async fn set_entry_random(app: AppHandle, on: bool) -> Result<Value, String> {
    if on {
        return set_entry_gateway(app, None).await;
    }
    // Random off without a pick: keep whatever gateway the live connection uses.
    let entry = app.state::<AppState>().route.lock().map_err(|_| "unavailable")?.entry.clone();
    set_entry_gateway(app, entry).await
}

/// The speed/anonymity trade-off from Settings → Network & privacy. Takes effect with the
/// next connection, which is made at once.
#[tauri::command]
async fn set_mixnet_perf(app: AppHandle, cover_ms: u64, mix_ms: u64, send_ms: u64, continuous: bool) -> Result<(), String> {
    let t = (cover_ms.clamp(1, 60_000), mix_ms.min(1_000), send_ms.clamp(1, 1_000), continuous);
    let dir = data_dir(&app)?;
    let mut p = profile::load(&dir);
    if p.traffic == Some(t) {
        return Ok(());
    }
    p.traffic = Some(t);
    profile::save(&dir, &p)?;
    reset_connection(&app).await;
    Ok(())
}

/// A round trip that costs nothing (the balance): the mixnet's own latency, for the
/// developer page.
#[tauri::command]
async fn mixnet_ping(app: AppHandle) -> Result<Value, String> {
    let t0 = std::time::Instant::now();
    call(&app, "balance", json!({})).await?;
    Ok(json!({ "ms": t0.elapsed().as_millis() as u64 }))
}

// ---- sleep and wake -------------------------------------------------------------------

/// Away for this long and the old route is replaced without being asked first (mirrored
/// as RESUME_LONG_PAUSE_MS in the interface, which says so while it happens).
const LONG_PAUSE_MS: u64 = 90_000;
/// How long the old route has to answer the one ping after a shorter pause.
const RESUME_PING: std::time::Duration = std::time::Duration::from_secs(5);

#[tauri::command]
async fn app_hidden(app: AppHandle) {
    if let Some(c) = app.state::<AppState>().conn.lock().await.as_mut() {
        c.paused();
    }
}

/// Back in the foreground. After a long pause (or when asked) the mixnet client is
/// replaced — here and now, not at the next question: the interface is showing "a fresh
/// route is being built", and that has to be the truth while it says so. The steps reach
/// it as they happen (`mixnet-phase`), and this returns when the route is up.
#[tauri::command]
async fn app_resumed(app: AppHandle, hidden_ms: u64, force: Option<bool>) -> Result<Value, String> {
    let started = std::time::Instant::now();
    let st = app.state::<AppState>();
    // How long we were away is the interface's word, by the wall clock. The clock in here
    // stands still while iOS has the process suspended, and nothing told the connection it
    // was paused on iOS at all (`app_hidden` is Android's) — so after a weekend away the
    // old transport was kept, called "alive" unasked, and the next call waited on a dead
    // socket for minutes (2026-11-30).
    let long = force.unwrap_or(false) || hidden_ms >= LONG_PAUSE_MS;
    if long {
        // Said BEFORE the lock is asked for: a call that holds it on the dead socket lets
        // go of that socket now and builds the new route itself, with its steps shown.
        st.stale.mark();
    }
    let mut guard = st.conn.lock().await;
    let Some(c) = guard.as_mut() else { return Ok(json!({ "action": "alive", "ms": hidden_ms })) };
    if !long {
        c.resumed();
        // A short pause: the socket may have survived it or not (iOS freezes the app after
        // some thirty seconds). One small exchange decides, so it is not the next question
        // that finds out.
        if c.has_transport() {
            if c.answers(RESUME_PING).await {
                return Ok(json!({ "action": "alive", "ms": started.elapsed().as_millis() }));
            }
            log::info!("[enclave] the old route did not answer after {} ms away — a fresh one", hidden_ms);
            c.drop_transport();
        }
    }
    c.ready().await?;
    log::info!("[enclave] route rebuilt after {} ms away in {} ms", hidden_ms, started.elapsed().as_millis());
    Ok(json!({ "action": "rebuilt", "ms": started.elapsed().as_millis() }))
}

/// The once-a-minute beat from the interface, while the app is open and idle. It used to
/// answer "alive" without asking anybody, which kept nothing alive and told nothing: a
/// route that had died was found by the next question, and a balance the enclave had
/// already changed — a plan's month ending, a sandbox plan lapsing, credit spent from
/// another device — sat in the menu until somebody tapped "Check balance" (2026-09-28).
/// One small round trip, the balance, and the menu shows what the enclave says.
#[tauri::command]
async fn mixnet_heartbeat(app: AppHandle) -> Result<Value, String> {
    let t0 = std::time::Instant::now();
    let mut r = call(&app, "balance", json!({})).await?;
    // A note whose moment has come, or an account with nothing left to chat on: redeemed
    // here, on the beat, so nobody waits for a launch.
    if !profile::load(&data_dir(&app)?).notes.is_empty() {
        if let Ok(Some(_)) = redeem_due(&app, !has_room(&r)).await {
            r = call(&app, "balance", json!({})).await?;
        }
    }
    // A plan that was paid for and is gone from the book: the note that bought it is
    // presented again (a restored book has no record of it being spent).
    if let Ok(true) = reclaim_plan(&app, &r).await {
        r = call(&app, "balance", json!({})).await?;
    }
    let mut out = json!({ "action": "alive", "ms": t0.elapsed().as_millis() as u64 });
    balance_fields(&mut out, &r);
    Ok(out)
}

// ---- blind notes ---------------------------------------------------------------------
//
// A payment no longer credits the account. It buys a note for each paid month — signed
// blind by the enclave under a key made for one request and thrown away — and the account
// redeems the note later for that month's allowance. The enclave cannot connect the two;
// the book records no payment → account row (docs/blind-tokens.md). What this side does:
//
// 1. read which months the App Store says are paid (the signed transaction, read without
//    verifying — the enclave verifies; the app only needs to know what to ask for);
// 2. mint a note for each open month not yet held, with the nonce and the blinding derived
//    from the account's seed, so a phone restored from the phrase makes the same note and
//    the enclave signs it again instead of refusing a second one;
// 3. redeem by the one rule: at once when the account has nothing to chat on (nobody ever
//    runs dry), else at a random moment inside the grace, so a renewal hides among the
//    month's other renewals. The first month of a new subscriber is redeemed at once, and
//    is the one redemption exposed to timing; the note says so, and so does the pitch.

use tokumai_core::notes as core_notes;

/// A paid period as the App Store states it, or as the enclave read it off Stripe.
struct Paid {
    rail: String,
    tier: u8,
    yearly: bool,
    start_ms: u64,
    until_ms: u64,
    proof: Value,
}

/// The claims of a signed App Store transaction, read without verifying.
#[cfg(target_os = "ios")]
fn jws_claims(jws: &str) -> Option<Value> {
    use base64::Engine as _;
    let mid = jws.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(mid).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(target_os = "ios")]
fn paid_from_jws(jws: &str) -> Option<Paid> {
    use tokumai_core::subscription::TIERS;
    let c = jws_claims(jws)?;
    if c["type"].as_str()? != "Auto-Renewable Subscription" || c.get("revocationDate").and_then(|r| r.as_u64()).is_some() {
        return None;
    }
    let rest = c["productId"].as_str()?.strip_prefix("com.tokumai.app.plan.")?;
    let mut parts = rest.split('.');
    let euros: u64 = parts.next()?.parse().ok()?;
    let yearly = parts.next() == Some("year");
    let tier = TIERS.iter().position(|(_, cents)| *cents == euros * 100)? as u8;
    Some(Paid {
        rail: format!("iap:{}", c["originalTransactionId"].as_str()?),
        tier,
        yearly,
        start_ms: c["purchaseDate"].as_u64()?,
        until_ms: c["expiresDate"].as_u64()?,
        proof: json!({ "kind": "apple", "jws": jws }),
    })
}

/// When this paid period's allowance next resets: the plan's months are counted from the
/// day it was bought (core `slice_at`), so a monthly plan taken out on the 11th resets on
/// the 11th, and a yearly one on the 11th of every month. Counted from the purchase date
/// rather than read from `expiresDate`, which Apple's sandbox sets minutes ahead: the
/// product says a month, and a month is what the meter shows. None once the period is
/// over.
fn next_reset(paid: &Paid, now: u64) -> Option<u64> {
    use tokumai_core::subscription::add_months_ms;
    let months = if paid.yearly { 12 } else { 1 };
    (1..=months).map(|k| add_months_ms(paid.start_ms, k)).find(|&t| t > now)
}

/// The enclave's published key for a month, from the attested session.
async fn note_key(app: &AppHandle, epoch: u16) -> Result<Vec<u8>, String> {
    ensure_ready(app).await?;
    let st = app.state::<AppState>();
    let guard = st.conn.lock().await;
    let session = guard.as_ref().and_then(|c| c.session()).ok_or("not attested")?;
    session.note_key(epoch).map(|k| k.to_vec()).ok_or_else(|| format!("the enclave published no key for month {epoch}"))
}

/// Mint one note: blind it with the seed, have it signed under a throwaway key, unblind.
/// An App Store payment is minted over a transport made for the one request; a card
/// payment over the payment's own route (`card_call`), which never carries the account.
async fn mint_note(app: &AppHandle, paid: &Paid, epoch: u16, redeem_after_ms: u64) -> Result<profile::WalletNote, String> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let account = current_account(app)?;
    let seed = account.note_seed();
    let pk = core_notes::public_from_spki(&note_key(app, epoch).await?)?;
    let note = core_notes::note_for(&seed, paid.tier, epoch);
    let (blinded, secret) = core_notes::blind(&pk, &note, &seed)?;
    let body = json!({ "proof": paid.proof, "epoch": epoch, "blinded": B64.encode(&blinded) });
    let r = if paid.rail.starts_with("stripe:") {
        card_call(app, "note.mint", body).await?
    } else {
        let throwaway = account::create_account();
        call_aside_as(app, &throwaway, "note.mint", body).await?
    };
    let blind_sig = r["sig"].as_str().and_then(|x| B64.decode(x).ok()).ok_or("the enclave sent no signature")?;
    let sig = core_notes::finalize(&pk, &blind_sig, &secret, &note)?;
    Ok(profile::WalletNote {
        rail: paid.rail.clone(),
        epoch,
        tier: paid.tier,
        note: B64.encode(note.to_bytes()),
        sig: B64.encode(sig),
        minted_ms: tokumai_proto::now_ms(),
        redeem_after_ms,
    })
}

/// A moment inside the grace, drawn from the seed and the month so it is the same on every
/// launch: no dice to be reproduced, and no clustering at app start.
fn jitter_ms(seed: &[u8; 32], epoch: u16, span_ms: u64) -> u64 {
    if span_ms == 0 {
        return 0;
    }
    let h = core_notes::derive(seed, "jitter", epoch);
    u64::from_be_bytes(h[..8].try_into().expect("8 bytes")) % span_ms
}

/// Whether the account can still chat on what it has: an allowance that is active and not
/// empty. Read from a `balance` answer.
fn has_room(balance: &Value) -> bool {
    let b = &balance["balance"];
    b["total"].as_u64().unwrap_or(0) > 0 && balance["plan"]["active"] == true
}

/// Redeem the notes that are due — all of them when the account has nothing to chat on.
/// Returns the plan summary of the last redemption, if any.
async fn redeem_due(app: &AppHandle, need_now: bool) -> Result<Option<Value>, String> {
    let dir = data_dir(app)?;
    let mut p = profile::load(&dir);
    let now = tokumai_proto::now_ms();
    let due: Vec<profile::WalletNote> = p.notes.iter().filter(|n| need_now || n.redeem_after_ms <= now).cloned().collect();
    if due.is_empty() {
        return Ok(None);
    }
    let list: Vec<Value> = due.iter().map(|n| json!({ "note": n.note, "sig": n.sig })).collect();
    let r = match call(app, "note.redeem", json!({ "notes": list })).await {
        Ok(r) => r,
        Err(e) if e.starts_with("final: ") => {
            // Refused for good — a note of another version, a month no longer open. Kept
            // nowhere: it would be refused the same way every launch.
            log::warn!("[notes] dropped {} note(s): {e}", due.len());
            p.notes.retain(|n| !due.iter().any(|d| d.note == n.note));
            profile::save(&dir, &p)?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    for n in &due {
        p.notes_done.push(format!("{}:{}", n.rail, n.epoch));
        // Kept, spent, for the month it bought (see `reclaim_plan`).
        if !p.spent.iter().any(|s| s.note == n.note) {
            p.spent.push(n.clone());
        }
    }
    p.notes.retain(|n| !due.iter().any(|d| d.note == n.note));
    p.spent.retain(|n| core_notes::epoch_end_ms(n.epoch) + core_notes::GRACE_MS > now);
    profile::save(&dir, &p)?;
    log::info!("[notes] redeemed {} note(s), {} already spent", r["granted"], r["again"]);
    Ok(Some(ui_plan(&r["plan"])))
}

/// When the last redemption's month is still running but the enclave reports no plan,
/// the book has lost the redemption — a book restored from a backup, for one. The spent
/// note is the proof of the payment; presented again it is honoured once if the book has
/// no record of it, and answered with "again" if it has. Nothing can be gained by it: a
/// plan that is there is not granted twice. Tried at most every ten minutes.
async fn reclaim_plan(app: &AppHandle, balance: &Value) -> Result<bool, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    if balance["plan"]["active"] == true {
        return Ok(false);
    }
    let dir = data_dir(app)?;
    let p = profile::load(&dir);
    let now = tokumai_proto::now_ms();
    let (from, to) = core_notes::window(now);
    let live: Vec<&profile::WalletNote> = p
        .spent
        .iter()
        .filter(|n| n.epoch >= from && n.epoch <= to && core_notes::epoch_end_ms(n.epoch) + core_notes::GRACE_MS > now)
        .collect();
    if live.is_empty() || now.saturating_sub(LAST.load(Ordering::Relaxed)) < 10 * 60 * 1000 {
        return Ok(false);
    }
    LAST.store(now, Ordering::Relaxed);
    let list: Vec<Value> = live.iter().map(|n| json!({ "note": n.note, "sig": n.sig })).collect();
    let r = call(app, "note.redeem", json!({ "notes": list })).await?;
    let granted = r["granted"].as_u64().unwrap_or(0);
    if granted > 0 {
        log::warn!("[notes] the plan was gone from the book; {granted} note(s) presented again brought it back");
    }
    Ok(granted > 0)
}

/// Everything the App Store says is paid, as notes: minted once per month, redeemed by the
/// rule. The one call behind a purchase, a launch and "restore purchases" alike.
#[cfg(target_os = "ios")]
async fn notes_sync(app: &AppHandle) -> Result<Value, String> {
    use tokumai_core::subscription::TIERS;
    let _ = TIERS;
    let dir = data_dir(app)?;
    let account = current_account(app)?;
    let seed = account.note_seed();
    let now = tokumai_proto::now_ms();
    let (from, to) = core_notes::window(now);
    // What the account has to chat on decides when a new note is redeemed.
    let balance = call(app, "balance", json!({})).await.unwrap_or(Value::Null);
    let room = has_room(&balance);
    let period_end = balance["plan"]["periodEnd"].as_u64().unwrap_or(0);
    let mut all = iap_ios::entitlements().await.unwrap_or_default();
    all.extend(iap_ios::unfinished().await.unwrap_or_default());
    // The next renewal, for the meter: the latest one any live transaction promises.
    // Nothing promised (no plan, or StoreKit did not answer) leaves the enclave's date.
    let renews = all
        .iter()
        .filter_map(|t| paid_from_jws(t["jws"].as_str().unwrap_or("")))
        .filter_map(|paid| next_reset(&paid, now))
        .max()
        .unwrap_or(0);
    {
        let mut p = profile::load(&dir);
        if p.plan_renews_ms != renews {
            p.plan_renews_ms = renews;
            profile::save(&dir, &p)?;
        }
        remember_renewal(&p);
    }
    let mut minted = 0u32;
    let mut trouble: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    // What became of each payment and month, for `iap_buy` and the log.
    let mut outcomes: Vec<Value> = Vec::new();
    for t in all {
        let jws = t["jws"].as_str().unwrap_or("").to_string();
        let tx = t["transactionId"].as_str().unwrap_or("").to_string();
        let Some(paid) = paid_from_jws(&jws) else { continue };
        // Every month it paid is behind the window: nothing left to make of it, so it is
        // finished, or StoreKit keeps handing it back.
        if !tx.is_empty() && core_notes::epochs_covered(paid.start_ms, paid.until_ms, paid.yearly).iter().all(|e| *e < from) {
            log::info!("[notes] {}: its months are over; finished", paid.rail);
            let _ = iap_ios::finish(&tx).await;
            continue;
        }
        for epoch in core_notes::epochs_covered(paid.start_ms, paid.until_ms, paid.yearly) {
            if epoch < from || epoch > to {
                continue;
            }
            let key = format!("{}:{}", paid.rail, epoch);
            let p = profile::load(&dir);
            if seen.contains(&key) {
                // A second transaction for a month already in hand this round — in the
                // sandbox every five-minute renewal is one, dozens of them. Once ended, it
                // is finished: StoreKit hands an open one back in place of a new purchase.
                if !tx.is_empty() && paid.until_ms <= now {
                    let _ = iap_ios::finish(&tx).await;
                }
                continue;
            }
            // An ended transaction can never be minted (the enclave refuses it), and says
            // nothing about the month: the same subscription, bought again, pays the same
            // month with a live one. Until 2026-11-27 the refusal was written down under
            // the month, and the purchase that followed found the month "already made" —
            // paid, and no plan. So: finished with Apple, and nothing recorded.
            if paid.until_ms <= now {
                if !tx.is_empty() {
                    let _ = iap_ios::finish(&tx).await;
                }
                continue;
            }
            // A refusal for good belongs to the one payment period it was given for.
            let refused = format!("!{key}:{}", paid.until_ms);
            // A month is made when its note is in hand or was redeemed (kept in `spent`).
            // A bare entry without its note is a refusal from before the line above, and
            // is asked once more.
            let redeemed = p.notes_done.contains(&key) && p.spent.iter().any(|n| n.rail == paid.rail && n.epoch == epoch);
            if redeemed || p.notes_done.contains(&refused) || p.notes.iter().any(|n| n.rail == paid.rail && n.epoch == epoch) {
                log::info!("[notes] {key}: already made on this device");
                outcomes.push(json!({ "rail": paid.rail, "epoch": epoch, "result": "done" }));
                // Finished with Apple too: a transaction left open is what StoreKit hands
                // back to the next purchase in place of a new one.
                if !tx.is_empty() {
                    let _ = iap_ios::finish(&tx).await;
                }
                continue;
            }
            seen.push(key.clone());
            // Nothing to chat on: redeem the moment the note exists. Otherwise a random
            // moment inside the grace — never past the old allowance's own end.
            let redeem_after = if room {
                let span = core_notes::GRACE_MS.min(period_end.saturating_sub(now));
                now + jitter_ms(&seed, epoch, span)
            } else {
                now
            };
            match mint_note(app, &paid, epoch, redeem_after).await {
                Ok(note) => {
                    log::info!("[notes] {key}: minted");
                    outcomes.push(json!({ "rail": paid.rail, "epoch": epoch, "result": "minted" }));
                    let mut p = profile::load(&dir);
                    p.notes.push(note);
                    profile::save(&dir, &p)?;
                    minted += 1;
                    if !tx.is_empty() {
                        let _ = iap_ios::finish(&tx).await;
                    }
                }
                Err(e) => {
                    log::warn!("[notes] {key}: {e}");
                    outcomes.push(json!({ "rail": paid.rail, "epoch": epoch, "result": "error", "error": e }));
                    if e.starts_with("final: ") {
                        // Never mintable: say so once in the done list, and acknowledge
                        // the transaction so Apple stops offering it.
                        let mut p = profile::load(&dir);
                        p.notes_done.push(refused);
                        profile::save(&dir, &p)?;
                        if !tx.is_empty() {
                            let _ = iap_ios::finish(&tx).await;
                        }
                    }
                    trouble = Some(e);
                }
            }
        }
    }
    // A redemption that failed is tried again by whoever called; it is written down, or
    // nobody can say afterwards why a paid month stood at nothing (2026-11-27).
    let mut plan = match redeem_due(app, !room).await {
        Ok(p) => p.unwrap_or(Value::Null),
        Err(e) => {
            log::warn!("[notes] redeeming did not go through: {e}");
            Value::Null
        }
    };
    if plan.is_null() {
        if let Ok(true) = reclaim_plan(app, &balance).await {
            plan = call(app, "balance", json!({})).await.map(|b| ui_plan(&b["plan"])).unwrap_or(Value::Null);
        }
    }
    Ok(json!({ "sent": minted, "plan": plan, "trouble": trouble, "outcomes": outcomes }))
}

// ---- card plans as notes --------------------------------------------------------------
//
// A card plan pays for notes, as an App Store plan does, and never for the account
// (`cards` in the enclave; docs/blind-tokens.md, "Card plans"). The checkout is opened
// under the TAG of a claim derived from the phrase, and the claim itself later shows the
// enclave which subscription is ours — on a route of the payment's own (`CARD_ROUTE`), in
// a throwaway envelope. Only the redemption goes over the account's route, as for Apple.
//
// The k-th claim of the phrase pays for the k-th subscription, and a checkout that was
// never paid leaves its claim to the next one: the claims in use have no gaps, so a phone
// restored from the phrase finds them all by asking for k = 0, 1, … until one has none.

/// The payment's own route: one mixnet client for the checkout, its polling, the claim
/// and the minting, kept while a checkout is open and dropped after.
static CARD_ROUTE: tokio::sync::Mutex<Option<Connection>> = tokio::sync::Mutex::const_new(None);

/// One card operation on the payment's route, in a throwaway envelope. Refusals come back
/// as `call` gives them ("final: …" when they are for good).
async fn card_call(app: &AppHandle, op: &str, body: Value) -> Result<Value, String> {
    let mut g = CARD_ROUTE.lock().await;
    if g.is_none() {
        *g = Some(palace_connection(app)?);
    }
    let conn = g.as_mut().ok_or("no route for the card")?;
    if op.starts_with("note.") {
        palace::LAST_SPEND_MS.store(palace::now_ms(), std::sync::atomic::Ordering::Relaxed);
    }
    let throwaway = account::create_account();
    let a = match conn.call(&throwaway, op, &body).await {
        Ok(a) => a,
        Err(e) => {
            if is_route_error(&e) {
                *g = None;
            }
            return Err(e);
        }
    };
    if a["kind"] == "error" {
        let msg = a["error"].as_str().unwrap_or("the enclave refused");
        return Err(if a["final"] == true { format!("final: {msg}") } else { msg.to_string() });
    }
    Ok(a)
}

async fn card_route_close() {
    *CARD_ROUTE.lock().await = None;
}

fn card_claim_hex(account: &Account, k: u16) -> String {
    hex::encode(core_notes::card_claim(&account.note_seed(), k))
}

/// The profile, its cards this account's: another phrase on this device starts over.
fn card_profile(app: &AppHandle) -> Result<(PathBuf, profile::Profile, Account), String> {
    let dir = data_dir(app)?;
    let account = current_account(app)?;
    let mut p = profile::load(&dir);
    if p.cards_of != account.account_id {
        p.cards.clear();
        p.pending_card = None;
        p.cards_scanned = false;
        p.cards_of = account.account_id.clone();
        profile::save(&dir, &p)?;
    }
    Ok((dir, p, account))
}

/// The claim the next subscription is bought with.
fn next_claim(p: &profile::Profile) -> u16 {
    p.cards.iter().map(|c| c.k + 1).max().unwrap_or(0)
}

/// Ask Stripe for the claims after the last one known, until one has nothing: a restored
/// phone finds its subscriptions, and so does a checkout paid after "Start over". Only
/// when the cards are not known — a first start, another phrase, a checkout given up —
/// never as a habit of every launch.
async fn card_discover(app: &AppHandle) -> Result<(), String> {
    let (dir, p, account) = card_profile(app)?;
    if p.cards_scanned {
        return Ok(());
    }
    let mut found: Vec<profile::CardSub> = Vec::new();
    let mut k = next_claim(&p);
    while k < core_notes::CARD_CLAIMS {
        let r = card_call(app, "card.find", json!({ "claim": card_claim_hex(&account, k) })).await?;
        let subs: Vec<String> = r["subscriptions"].as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if subs.is_empty() {
            break;
        }
        found.extend(subs.into_iter().map(|sub| profile::CardSub { k, sub, ..Default::default() }));
        k += 1;
    }
    let mut p = profile::load(&dir);
    for c in found {
        if !p.cards.iter().any(|x| x.sub == c.sub) {
            log::info!("[cards] found a subscription under claim {}", c.k);
            p.cards.push(c);
        }
    }
    p.cards_scanned = true;
    profile::save(&dir, &p)
}

/// A card's period as a payment to mint from.
fn card_as_paid(account: &Account, card: &profile::CardSub) -> Paid {
    Paid {
        rail: format!("stripe:{}", card.sub),
        tier: card.tier,
        yearly: card.yearly,
        start_ms: card.start_ms,
        until_ms: card.until_ms,
        proof: json!({ "kind": "stripe", "subscription": card.sub, "claim": card_claim_hex(account, card.k) }),
    }
}

/// The open months a paid period covers that this device holds no note for.
fn card_missing(p: &profile::Profile, paid: &Paid, now: u64) -> Vec<u16> {
    let (from, to) = core_notes::window(now);
    if paid.until_ms <= now {
        return Vec::new();
    }
    core_notes::epochs_covered(paid.start_ms, paid.until_ms, paid.yearly)
        .into_iter()
        .filter(|e| *e >= from && *e <= to)
        .filter(|e| !p.notes.iter().chain(p.spent.iter()).any(|n| n.rail == paid.rail && n.epoch == *e))
        .filter(|e| !p.notes_done.contains(&format!("!{}:{}:{}", paid.rail, e, paid.until_ms)))
        .collect()
}

/// What a card subscription last paid for, as the enclave reads it off Stripe — asked
/// only when the period kept on the device has nothing more to give (it ended, or was
/// never read). Kept in the profile. None: not paid yet.
async fn card_paid(app: &AppHandle, dir: &Path, account: &Account, card: &profile::CardSub, now: u64) -> Result<Option<Paid>, String> {
    let kept = card_as_paid(account, card);
    if card.until_ms > now && card_missing(&profile::load(dir), &kept, now).is_empty() {
        return Ok(Some(kept));
    }
    let claim = card_claim_hex(account, card.k);
    let r = card_call(app, "card.state", json!({ "subscription": card.sub, "claim": claim })).await?;
    if r["kind"] != "card.state" {
        return Ok(None);
    }
    let fresh = profile::CardSub {
        k: card.k,
        sub: card.sub.clone(),
        tier: r["tier"].as_u64().unwrap_or(0) as u8,
        yearly: r["yearly"].as_bool().unwrap_or(false),
        start_ms: r["startMs"].as_u64().unwrap_or(0),
        until_ms: r["untilMs"].as_u64().unwrap_or(0),
        ended: r["renews"] == false && r["untilMs"].as_u64().unwrap_or(0) <= now,
    };
    let mut p = profile::load(dir);
    if let Some(c) = p.cards.iter_mut().find(|c| c.sub == card.sub) {
        *c = fresh.clone();
    }
    profile::save(dir, &p)?;
    Ok(Some(card_as_paid(account, &fresh)))
}

/// Everything this phrase's card subscriptions paid for, as notes: minted once per month,
/// redeemed by the same rule as the App Store's (`notes_sync`). Behind a paid checkout,
/// every launch, and the renewals in between.
async fn card_sync(app: &AppHandle) -> Result<Value, String> {
    if let Err(e) = card_discover(app).await {
        log::warn!("[cards] looking for this phrase's subscriptions: {e}");
    }
    let (dir, p, account) = card_profile(app)?;
    if p.cards.is_empty() {
        card_route_close().await;
        return Ok(json!({ "sent": 0, "plan": Value::Null, "trouble": Value::Null }));
    }
    let seed = account.note_seed();
    let now = tokumai_proto::now_ms();
    let balance = call(app, "balance", json!({})).await.unwrap_or(Value::Null);
    let room = has_room(&balance);
    let period_end = balance["plan"]["periodEnd"].as_u64().unwrap_or(0);
    let mut minted = 0u32;
    let mut trouble: Option<String> = None;
    let mut outcomes: Vec<Value> = Vec::new();
    let mut renews = 0u64;
    for card in p.cards.iter().filter(|c| !c.ended) {
        let paid = match card_paid(app, &dir, &account, card, now).await {
            Ok(Some(paid)) => paid,
            Ok(None) => continue,
            Err(e) => {
                log::warn!("[cards] {}: {e}", card.sub);
                trouble = Some(e);
                continue;
            }
        };
        if paid.until_ms <= now {
            continue;
        }
        renews = renews.max(next_reset(&paid, now).unwrap_or(0));
        for epoch in card_missing(&profile::load(&dir), &paid, now) {
            let key = format!("{}:{}", paid.rail, epoch);
            let refused = format!("!{key}:{}", paid.until_ms);
            let redeem_after = if room {
                let span = core_notes::GRACE_MS.min(period_end.saturating_sub(now));
                now + jitter_ms(&seed, epoch, span)
            } else {
                now
            };
            match mint_note(app, &paid, epoch, redeem_after).await {
                Ok(note) => {
                    log::info!("[cards] {key}: minted");
                    outcomes.push(json!({ "rail": paid.rail, "epoch": epoch, "result": "minted" }));
                    let mut p = profile::load(&dir);
                    p.notes.push(note);
                    profile::save(&dir, &p)?;
                    minted += 1;
                }
                Err(e) => {
                    log::warn!("[cards] {key}: {e}");
                    outcomes.push(json!({ "rail": paid.rail, "epoch": epoch, "result": "error", "error": e }));
                    if e.starts_with("final: ") {
                        let mut p = profile::load(&dir);
                        p.notes_done.push(refused);
                        profile::save(&dir, &p)?;
                    }
                    trouble = Some(e);
                }
            }
        }
    }
    card_route_close().await;
    {
        let mut p = profile::load(&dir);
        if p.plan_renews_ms != renews {
            p.plan_renews_ms = renews;
            profile::save(&dir, &p)?;
        }
        remember_renewal(&p);
    }
    let mut plan = match redeem_due(app, !room).await {
        Ok(p) => p.unwrap_or(Value::Null),
        Err(e) => {
            log::warn!("[cards] redeeming did not go through: {e}");
            Value::Null
        }
    };
    if plan.is_null() {
        if let Ok(true) = reclaim_plan(app, &balance).await {
            plan = call(app, "balance", json!({})).await.map(|b| ui_plan(&b["plan"])).unwrap_or(Value::Null);
        }
    }
    Ok(json!({ "sent": minted, "plan": plan, "trouble": trouble, "outcomes": outcomes }))
}

// ---- the Memory Palace ----------------------------------------------------------------
//
// The copy here, the Spaces' queues and what a sync is made of live in `palace`; this is
// the part that needs the app: the phrase, the mixnet, the interface's events, the loop.

type PalaceFail = (String, bool);

/// Where the palace's keys come from, for the phrase on this device. Derived once per
/// phrase (the BIP39 seed is 2048 rounds of PBKDF2) and kept in memory only, under a hash
/// of the phrase so another account's phrase never gets them.
fn palace_root(app: &AppHandle) -> Result<std::sync::Arc<tokumai_core::palace::PalaceRoot>, String> {
    static KEPT: std::sync::Mutex<Option<([u8; 32], std::sync::Arc<tokumai_core::palace::PalaceRoot>)>> = std::sync::Mutex::new(None);
    let p = profile::load(&data_dir(app)?);
    let phrase = p.mnemonic.as_deref().ok_or("no account on this device yet")?;
    let tag = tokumai_core::account::sha256(&[b"tokumai/palace/keys-cache", phrase.as_bytes()]);
    let mut kept = KEPT.lock().map_err(|_| "the palace keys are in an unknown state")?;
    if let Some((t, k)) = kept.as_ref() {
        if *t == tag {
            return Ok(k.clone());
        }
    }
    let k = std::sync::Arc::new(tokumai_core::palace::PalaceRoot::from_mnemonic(phrase)?);
    *kept = Some((tag, k.clone()));
    Ok(k)
}

/// Load, change, save — one at a time. A palace of an earlier layout is moved over on the
/// way, and what it left at the enclave marked for deletion.
fn with_store<T>(app: &AppHandle, f: impl FnOnce(&mut palace::Store) -> T) -> Result<T, String> {
    let root = palace_root(app)?;
    let dir = data_dir(app)?;
    let st = app.state::<AppState>();
    let _one = st.palace_local.lock().map_err(|_| "the palace is in an unknown state")?;
    let (mut s, wipes) = palace::load(&dir, &root);
    if !wipes.is_empty() {
        // Owed whatever the palace is set to now: these namespaces were written to once.
        let mut cfg = palace::config(&dir);
        for w in wipes {
            if !cfg.wipes.contains(&w) {
                cfg.wipes.push(w);
            }
        }
        palace::set_config(&dir, &cfg)?;
        log::info!("[palace] moved over from an earlier layout");
    }
    let out = f(&mut s);
    palace::save(&dir, &root, &s)?;
    Ok(out)
}

/// One Space's copy, changed — by a visit that began at generation `gen`. Once the palace
/// has been thrown away since (a wipe, another account), nothing is read or written: the
/// visit holds the keys of what was, and the file is another's now.
fn in_space<T>(app: &AppHandle, gen: u64, space: &str, f: impl FnOnce(&mut palace::Local) -> T) -> Result<T, PalaceFail> {
    let gone = || ("the palace was deleted meanwhile".to_string(), false);
    let root = palace_root(app).map_err(|e| (e, false))?;
    let dir = data_dir(app).map_err(|e| (e, false))?;
    let st = app.state::<AppState>();
    let _one = st.palace_local.lock().map_err(|_| ("the palace is in an unknown state".to_string(), false))?;
    if palace::generation() != gen {
        return Err(gone());
    }
    let (mut s, _) = palace::load(&dir, &root);
    let out = s.local(space).map(f).ok_or(("there is no such Space".to_string(), false))?;
    palace::save(&dir, &root, &s).map_err(|e| (e, false))?;
    Ok(out)
}

fn palace_status_json(app: &AppHandle) -> Value {
    let Ok(dir) = data_dir(app) else { return json!({ "state": "locked" }) };
    let cfg = palace::config(&dir);
    let root = palace_root(app).ok();
    let s = root.as_ref().map(|r| palace::load(&dir, r).0).unwrap_or_default();
    let syncing = app.state::<AppState>().palace_syncing.load(std::sync::atomic::Ordering::Relaxed);
    json!({
        "state": palace::state(&cfg, root.is_some(), syncing, &s),
        "enabled": cfg.enabled, "localOnly": cfg.local_only, "wipePending": cfg.wipe_pending,
        "nextSession": s.waits_for_next_session(),
        "files": s.file_count(), "facts": s.fact_count(),
        "pending": s.pending(),
        "lastSync": s.last_sync_ms(), "lastError": s.last_error(),
    })
}

fn palace_emit(app: &AppHandle, extra: Value) {
    let mut s = palace_status_json(app);
    if let (Some(o), Some(e)) = (s.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            o.insert(k.clone(), v.clone());
        }
    }
    let _ = app.emit("palace-status", s);
}

/// A connection of the palace's own: no steps for the interface, no progress — it is not
/// the route the person is on, and the account's client never carries its requests. One
/// per namespace and visit, dropped after it.
fn palace_connection(app: &AppHandle) -> Result<Connection, String> {
    let p = profile::load(&data_dir(app)?);
    let address = target::enclave_address()?;
    let mut inner = MixConnector::new(&address, entry_choice(&p));
    inner.choose(p.enclave_door.clone());
    inner.traffic = p.traffic.map(|(cover_ms, mix_ms, send_ms, continuous)| tokumai_client::mix::Traffic { cover_ms, mix_ms, send_ms, continuous });
    Ok(Connection::new(Box::new(inner), target::policy()?))
}

/// Errors that say the request never got an answer (the route), as opposed to the
/// enclave refusing it.
fn is_route_error(e: &str) -> bool {
    let e = e.to_lowercase();
    ["mixnet", "no reply", "not answering", "no answer", "timed out", "timeout", "gateway", "connect", "stream ended", "not connected", "directory"].iter().any(|w| e.contains(w))
}

fn after_a_note() -> bool {
    palace::now_ms().saturating_sub(palace::LAST_SPEND_MS.load(std::sync::atomic::Ordering::Relaxed)) < palace::SPEND_GAP_MS
}

/// One palace request over the palace's connection, in a throwaway envelope.
async fn palace_request(conn: &mut Connection, op: &str, body: &Value) -> Result<Value, PalaceFail> {
    // Never within the gap of a note being minted or spent; a visit that runs into one
    // stops here and is tried again later.
    if after_a_note() {
        return Err(("waiting: a payment note was just used".into(), true));
    }
    let throwaway = account::create_account();
    match conn.call(&throwaway, op, body).await {
        Ok(a) if a["kind"] == "error" => Err((a["error"].as_str().unwrap_or("the enclave refused").to_string(), false)),
        Ok(a) => Ok(a),
        Err(e) => {
            let route = is_route_error(&e);
            Err((e, route))
        }
    }
}

/// One Space: list, fetch what changed, merge; then upload what the session found
/// waiting (`Local::upload_rev`). Returns how many facts arrived from other devices.
async fn palace_space_visit(app: &AppHandle, space: &str) -> Result<usize, PalaceFail> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    use tokumai_core::palace::MANIFEST_ID;
    let gen = palace::generation();
    let keys = palace_root(app).map_err(|e| (e, false))?.space(space);
    let mut conn = palace_connection(app).map_err(|e| (e, true))?;
    let conn = &mut conn;
    // 1. What the enclave has.
    let (op, body) = palace::body(&keys, "list", "", &[], 0, b"");
    let list = palace_request(conn, &op, &body).await?;
    let remote: std::collections::BTreeMap<String, u64> = list["blobs"].as_array().map(|a| a.iter().filter_map(|b| Some((b["blobId"].as_str()?.to_string(), b["version"].as_u64()?))).collect()).unwrap_or_default();
    let mut changes = 0usize;
    // 2. The index first (it names the files), then every file that changed.
    for round in 0..2 {
        let (want, ids): (Vec<String>, std::collections::BTreeMap<String, String>) = in_space(app, gen, space, |l| {
            let ids: std::collections::BTreeMap<String, String> = palace::known_ids(l).into_iter().map(|id| (keys.blob_id(&id), id)).collect();
            let want = ids
                .iter()
                .filter(|(_, id)| if round == 0 { id.as_str() == MANIFEST_ID } else { id.as_str() != MANIFEST_ID })
                // Whatever differs, not only what is newer: after a wipe elsewhere the
                // enclave's copy starts again from 1, below what this device remembers.
                .filter(|(blob, id)| remote.get(*blob).is_some_and(|v| *v != l.remote.get(*id).copied().unwrap_or(0)))
                .map(|(blob, _)| blob.clone())
                .collect();
            // Blobs the enclave no longer has (wiped elsewhere): start from nothing there,
            // and what this device holds of them goes up again (at the next session).
            let lost: Vec<String> = ids.iter().filter(|(blob, id)| !remote.contains_key(*blob) && l.remote.contains_key(*id)).map(|(_, id)| id.clone()).collect();
            for id in lost {
                l.remote.remove(&id);
                l.touch(&id);
            }
            (want, ids)
        })?;
        for chunk in want.chunks(64) {
            let (op, body) = palace::body(&keys, "get", "", chunk, 0, b"");
            let got = palace_request(conn, &op, &body).await?;
            let blobs = got["blobs"].as_array().cloned().unwrap_or_default();
            changes += in_space(app, gen, space, |l| {
                let mut n = 0;
                for b in &blobs {
                    let (Some(blob), Some(v), Some(ct)) = (b["blobId"].as_str(), b["version"].as_u64(), b["ct"].as_str()) else { continue };
                    let Some(id) = ids.get(blob) else { continue };
                    let Ok(plain) = B64.decode(ct).map_err(|e| e.to_string()).and_then(|c| keys.open(blob, v, &c)) else { continue };
                    if let Ok(k) = palace::merge_remote(l, id, &plain) {
                        n += k;
                        l.remote.insert(id.clone(), v);
                    }
                }
                n
            })?;
        }
    }
    // 3. The queue: files first, the index last, so the index never names a file the
    // enclave does not have yet. A stale version is fetched, merged, and written again.
    let queue: Vec<String> = in_space(app, gen, space, |l| {
        let waiting = |id: &str| l.dirty.get(id).is_some_and(|rev| *rev <= l.upload_rev);
        let mut q: Vec<String> = l.dirty.keys().filter(|id| id.as_str() != MANIFEST_ID && waiting(id)).cloned().collect();
        if waiting(MANIFEST_ID) {
            q.push(MANIFEST_ID.to_string());
        }
        q
    })?;
    // A blob the enclave refuses (too large, the namespace full) is left waiting and said
    // at the end; everything after it still goes up (audit R6: it used to end the visit,
    // every time, for good).
    let mut refused: Option<String> = None;
    for id in queue {
        let blob = keys.blob_id(&id);
        for _try in 0..3 {
            let (rev, expected, ct) = in_space(app, gen, space, |l| {
                let expected = l.remote.get(&id).copied().unwrap_or(0);
                (l.dirty.get(&id).copied(), expected, keys.seal(&blob, expected + 1, &palace::plaintext(l, &id)))
            })?;
            let Some(rev) = rev else { break };
            let (op, body) = palace::body(&keys, "put", &blob, &[], expected, &ct);
            let a = match palace_request(conn, &op, &body).await {
                Ok(a) => a,
                Err((e, false)) => {
                    refused = Some(e);
                    break;
                }
                Err(route) => return Err(route),
            };
            if a["kind"] == "palace.conflict" {
                let (op, body) = palace::body(&keys, "get", "", std::slice::from_ref(&blob), 0, b"");
                let got = palace_request(conn, &op, &body).await?;
                in_space(app, gen, space, |l| {
                    if let Some(b) = got["blobs"].as_array().and_then(|a| a.first()) {
                        if let (Some(v), Some(ct)) = (b["version"].as_u64(), b["ct"].as_str()) {
                            if let Ok(plain) = B64.decode(ct).map_err(|e| e.to_string()).and_then(|c| keys.open(&blob, v, &c)) {
                                let _ = palace::merge_remote(l, &id, &plain);
                            }
                            l.remote.insert(id.clone(), v);
                        }
                    }
                })?;
                continue;
            }
            let v = a["version"].as_u64().unwrap_or(expected + 1);
            in_space(app, gen, space, |l| {
                l.remote.insert(id.clone(), v);
                if l.dirty.get(&id) == Some(&rev) {
                    l.dirty.remove(&id);
                }
            })?;
            break;
        }
    }
    let gone: Vec<String> = in_space(app, gen, space, |l| l.gone.iter().filter(|id| l.gone_at.get(*id).is_none_or(|rev| *rev <= l.upload_rev)).cloned().collect())?;
    for id in gone {
        let blob = keys.blob_id(&id);
        let mut expected = in_space(app, gen, space, |l| l.remote.get(&id).copied().unwrap_or(0))?;
        for _try in 0..3 {
            let (op, body) = palace::body(&keys, "delete", &blob, &[], expected, b"");
            let a = palace_request(conn, &op, &body).await?;
            if a["kind"] == "palace.conflict" {
                expected = a["version"].as_u64().unwrap_or(0);
                continue;
            }
            in_space(app, gen, space, |l| {
                l.gone.remove(&id);
                l.gone_at.remove(&id);
                l.remote.remove(&id);
            })?;
            break;
        }
    }
    if let Some(e) = refused {
        return Err((e, false));
    }
    Ok(changes)
}

/// One visit to one Space's namespace, over a mixnet client made for it and dropped after
/// it, one visit at a time; its outcome is noted in the palace and told to the interface.
async fn palace_visit(app: &AppHandle, space: &str) -> Result<usize, String> {
    let st = app.state::<AppState>();
    let _one = st.palace_net.lock().await;
    st.palace_syncing.store(true, std::sync::atomic::Ordering::Relaxed);
    palace_emit(app, json!({ "phase": "start" }));
    let gen = palace::generation();
    let result = palace_space_visit(app, space).await;
    let now = palace::now_ms();
    palace::touched(&palace::wipe_space(space), now);
    let _ = in_space(app, gen, space, |l| match &result {
        Ok(_) => palace::succeeded(l, now),
        Err((e, route)) => palace::failed(l, e, *route, now),
    });
    if let Ok(n) = &result {
        if *n > 0 && palace::generation() == gen {
            let _ = with_store(app, |s| palace::log_add(s, space, json!({ "remote": n }), now));
        }
    }
    st.palace_syncing.store(false, std::sync::atomic::Ordering::Relaxed);
    let out = result.map_err(|(e, _)| e);
    match &out {
        Ok(n) => palace_emit(app, json!({ "phase": "done", "changes": n })),
        Err(e) => palace_emit(app, json!({ "phase": "failed", "error": e })),
    }
    out
}

fn palace_may_sync(app: &AppHandle) -> bool {
    let Ok(dir) = data_dir(app) else { return false };
    let cfg = palace::config(&dir);
    cfg.enabled == Some(true) && !cfg.local_only && !cfg.wipe_pending && palace_root(app).is_ok()
}

/// The loop that keeps the palace in step: a session gives each Space its moment, and
/// each Space is visited when its moment has come.
async fn palace_loop(app: AppHandle) {
    let mut first = true;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(if first { 3 } else { 5 })).await;
        first = false;
        let Ok(dir) = data_dir(&app) else { continue };
        let cfg = palace::config(&dir);
        if palace_root(&app).is_err() || after_a_note() {
            continue;
        }
        // What is owed to be deleted at the enclave is deleted whatever the palace is set
        // to now — off, or "this device only" (audit R3) — one namespace at a time, and
        // never close to another (R2).
        if let Some(target) = cfg.wipes.first() {
            if palace::too_soon(target, palace::now_ms()).is_some() {
                continue;
            }
            if let Err(e) = palace_wipe_next(&app).await {
                log::warn!("[palace] the enclave's copy is not deleted yet: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(25)).await;
            }
            continue;
        }
        if cfg.enabled != Some(true) || cfg.local_only {
            continue;
        }
        let now = palace::now_ms();
        if palace::SESSION.swap(false, std::sync::atomic::Ordering::Relaxed) {
            let at_once = palace::AT_ONCE.swap(false, std::sync::atomic::Ordering::Relaxed);
            let _ = with_store(&app, |s| palace::schedule(s, now, at_once));
            palace_emit(&app, json!({}));
        }
        if let Some(space) = with_store(&app, |s| s.due(now)).ok().flatten() {
            // Due — but not close to the other namespace, whatever made both due at once
            // (the phone asleep, no route for a while): put off by minutes (audit R1).
            if let Some(until) = palace::too_soon(&palace::wipe_space(&space), now) {
                let _ = with_store(&app, |s| {
                    if let Some(l) = s.local(&space) {
                        l.due_ms = until;
                    }
                });
                continue;
            }
            let _ = palace_visit(&app, &space).await;
        }
    }
}

#[tauri::command]
fn palace_status(app: AppHandle) -> Value {
    palace_status_json(&app)
}

/// On / off (opt-in) and "this device only".
#[tauri::command]
fn palace_set_config(app: AppHandle, enabled: bool, local_only: bool) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let was = palace::config(&dir);
    palace::set_config(&dir, &palace::Config { enabled: Some(enabled), local_only, ..was })?;
    palace_emit(&app, json!({}));
    Ok(palace_status_json(&app))
}

#[tauri::command]
fn palace_get(app: AppHandle) -> Result<Value, String> {
    if palace_root(&app).is_err() {
        return Ok(json!({ "spaces": [] }));
    }
    with_store(&app, |s| s.view())
}

/// Changes to one Space, from the interface or the extraction: saved here at once, queued
/// for upload. With `log` (the extraction's: `{skipped:[reason…]}`) what was kept and what
/// was not is noted in the palace's log.
#[tauri::command]
fn palace_apply(app: AppHandle, space: String, ops: Vec<palace::Op>, log: Option<Value>) -> Result<Value, String> {
    let now = palace::now_ms();
    let (done, view) = with_store(&app, |s| {
        let done = s.local(&space).map(|l| palace::apply(l, &ops, now));
        if let (Some(done), Some(meta)) = (&done, &log) {
            let kept: Vec<&Value> = done.iter().filter(|c| matches!(c["op"].as_str(), Some("add" | "update" | "delete"))).collect();
            let skipped: Vec<Value> = meta["skipped"].as_array().map(|a| a.iter().filter(|r| r.as_str().is_some_and(|r| r.len() <= 20)).take(4).cloned().collect()).unwrap_or_default();
            if !kept.is_empty() || !skipped.is_empty() {
                palace::log_add(s, &space, json!({ "applied": kept, "skipped": skipped }), now);
            }
        }
        (done, s.view())
    })?;
    let done = done.ok_or("there is no such Space")?;
    palace_emit(&app, json!({}));
    Ok(json!({ "applied": done, "palace": view }))
}

/// The log: an entry marked as undone (`{op:"undone", id}`), or emptied (`{op:"clear"}`).
#[tauri::command]
fn palace_log(app: AppHandle, op: Value) -> Result<Value, String> {
    with_store(&app, |s| {
        match op["op"].as_str() {
            Some("undone") => {
                if let Some(e) = s.log.iter_mut().find(|e| e["id"] == op["id"]) {
                    e["undone"] = json!(true);
                }
            }
            Some("clear") => s.log.clear(),
            _ => {}
        }
        json!({ "palace": s.view() })
    })
}

/// A new session for the palace (the palace switched on, the app back after an hour):
/// the loop gives each Space its moment. With `now` ("Sync now"), both are fetched, merged
/// and uploaded here and at once, one after the other.
#[tauri::command]
async fn palace_sync(app: AppHandle, now: Option<bool>) -> Result<Value, String> {
    if !now.unwrap_or(false) || !palace_may_sync(&app) {
        palace::SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
        return Ok(palace_status_json(&app));
    }
    // Just after a payment note nothing of the palace goes out: the loop does it all at
    // once when the gap is over, and the interface says so.
    if after_a_note() {
        palace::AT_ONCE.store(true, std::sync::atomic::Ordering::Relaxed);
        palace::SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut s = palace_status_json(&app);
        s["waiting"] = json!(true);
        return Ok(s);
    }
    with_store(&app, |s| palace::schedule(s, palace::now_ms(), true))?;
    palace::SESSION.store(false, std::sync::atomic::Ordering::Relaxed);
    let (mut changes, mut failed) = (0, None);
    for (space, _) in tokumai_core::palace::SPACES {
        match palace_visit(&app, space).await {
            Ok(n) => changes += n,
            Err(e) => failed = Some(e),
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    let mut s = palace_status_json(&app);
    s["changes"] = json!(changes);
    Ok(s)
}

/// "Delete entire Memory Palace": the enclave's copy — both Spaces, unless it never had
/// one — and this device's. Other devices keep theirs until they
/// delete it too.
#[tauri::command]
async fn palace_wipe(app: AppHandle) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    // This device's copy goes at once; the enclave's namespaces are marked to go, and the
    // loop sends the requests until each is answered — over the mixnet, possibly waiting
    // out the gap after a payment note, so not something to hold the screen for.
    // Every Space that was ever at the enclave, whatever the palace is set to now: one
    // that synced last month and is "this device only" today still has its copy there.
    let synced: Vec<String> = with_store(&app, |s| s.spaces.iter().filter(|(_, l)| l.last_sync_ms > 0 || !l.remote.is_empty()).map(|(id, _)| palace::wipe_space(id)).collect()).unwrap_or_default();
    let mut cfg = palace::config(&dir);
    for w in synced {
        if !cfg.wipes.contains(&w) {
            cfg.wipes.push(w);
        }
    }
    cfg.wipe_pending = !cfg.wipes.is_empty();
    palace::set_config(&dir, &cfg)?;
    {
        let st = app.state::<AppState>();
        let _one = st.palace_local.lock().map_err(|_| "the palace is in an unknown state")?;
        palace::forget(&dir);
    }
    palace_emit(&app, json!({}));
    Ok(palace_status_json(&app))
}

/// The next namespace on the list of those to delete at the enclave, deleted — over a
/// client of its own, like every visit. Once the list is empty the palace may sync again.
async fn palace_wipe_next(app: &AppHandle) -> Result<(), String> {
    let dir = data_dir(app)?;
    let root = palace_root(app)?;
    let st = app.state::<AppState>();
    let _one = st.palace_net.lock().await;
    let Some(target) = palace::config(&dir).wipes.first().cloned() else { return Ok(()) };
    let made;
    let keys = match target.as_str() {
        palace::WIPE_FIRST_LAYOUT => root.first_layout(),
        palace::WIPE_REGISTRY => {
            made = root.registry_of_a_day();
            &made
        }
        t => {
            made = root.space(t.strip_prefix("space:").unwrap_or(t));
            &made
        }
    };
    let mut conn = palace_connection(app)?;
    let (op, body) = palace::body(keys, "wipe", "", &[], 0, b"");
    palace_request(&mut conn, &op, &body).await.map_err(|(e, _)| e)?;
    palace::touched(&target, palace::now_ms());
    let mut cfg = palace::config(&dir);
    cfg.wipes.retain(|w| w != &target);
    if cfg.wipes.is_empty() {
        cfg.wipe_pending = false;
    }
    palace::set_config(&dir, &cfg)?;
    log::info!("[palace] a namespace is deleted at the enclave, {} to go", cfg.wipes.len());
    palace_emit(app, json!({}));
    Ok(())
}

/// Everything in plain JSON, for the person to keep (the interface warns first).
#[tauri::command]
fn palace_export(app: AppHandle) -> Result<Value, String> {
    with_store(&app, |s| s.export())
}

/// An export brought back: merged into what is here, Space by Space, and queued.
#[tauri::command]
fn palace_import(app: AppHandle, data: Value) -> Result<Value, String> {
    // All or nothing: a file that fails half way leaves the palace as it was.
    let (n, view) = with_store(&app, |s| {
        let mut copy = s.clone();
        let n = palace::import(&mut copy, &data);
        if n.is_ok() {
            *s = copy;
        }
        (n, s.view())
    })?;
    let n = n?;
    palace_emit(&app, json!({}));
    Ok(json!({ "imported": n, "palace": view }))
}

// ---- support (not in the enclave yet) --------------------------------------------------

#[tauri::command]
async fn support_send(app: AppHandle, category: String, subject: String, body: String, diag: Option<String>, image: Option<String>, with_account: bool) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let key = support::new_key();
    let id = support::thread_id(&key)?;
    let mut req = json!({ "key": key, "category": category, "subject": subject, "body": body, "diag": diag.unwrap_or_default(), "shot": image.unwrap_or_default() });
    // The account only when the person put it in (always for a payment question): its
    // public key and its signature over this thread's id, so nobody can name another's.
    if with_account || category == "payment" {
        let a = current_account(&app).map_err(|_| "a question about a payment needs an account — create or restore one first".to_string())?;
        req["accountKey"] = json!(a.public_key_pem);
        req["accountSig"] = json!(a.sign("support", &id));
    }
    // Kept BEFORE it is sent: a report whose answer is lost on the way is still found.
    let now = palace::now_ms();
    let mut store = support::load(&dir);
    store.add(support::Thread { key: key.clone(), ticket: format!("T-{}", &id[..8]), subject: subject.clone(), category: category.clone(), status: "sending".into(), at: now,
        msgs: vec![json!({ "who": "you", "text": body, "at": now })], seen: 1, gone: false });
    support::save(&dir, &store)?;
    let mut conn = palace_connection(&app)?;
    let sent = support_request(&mut conn, "support.send", &req).await;
    let mut store = support::load(&dir);
    match sent {
        Ok(a) => {
            if let Some(t) = store.threads.iter_mut().find(|t| t.key == key) {
                t.status = "open".into();
                t.ticket = a["ticket"].as_str().unwrap_or(&t.ticket).to_string();
            }
            support::save(&dir, &store)?;
            Ok(json!({ "ticket": a["ticket"] }))
        }
        Err(e) => {
            // Not sent: nothing of it stays behind.
            store.threads.retain(|t| t.key != key);
            support::save(&dir, &store)?;
            Err(e)
        }
    }
}

/// One support request on a connection of its own, in a throwaway envelope: a report is
/// not the account's, and the account's route never carries it.
async fn support_request(conn: &mut Connection, op: &str, body: &Value) -> Result<Value, String> {
    let throwaway = account::create_account();
    let a = conn.call(&throwaway, op, body).await?;
    if a["kind"] == "error" {
        return Err(a["error"].as_str().unwrap_or("support refused the request").to_string());
    }
    Ok(a)
}

/// What this device knows of its reports, without asking anyone.
#[tauri::command]
fn support_list(app: AppHandle) -> Result<Value, String> {
    Ok(support::load(&data_dir(&app)?).view())
}

/// Ask the enclave about every report of this device (and, with `id` and `text`, write
/// back on one first). Only when the person opens the support sheet: nothing is polled.
#[tauri::command]
async fn support_fetch(app: AppHandle, id: Option<String>, text: Option<String>) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let store = support::load(&dir);
    let keys: Vec<(String, String)> = store.threads.iter().filter(|t| !t.gone && t.status != "sending").map(|t| (t.key.clone(), t.ticket.clone())).collect();
    if keys.is_empty() {
        return Ok(store.view());
    }
    let mut conn = palace_connection(&app)?;
    let mut answers: Vec<(String, Value)> = Vec::new();
    let mut failed: Option<String> = None;
    if let (Some(id), Some(text)) = (&id, &text) {
        let key = keys.iter().find(|(_, t)| t == id).map(|(k, _)| k.clone()).ok_or("this report is not on this device")?;
        answers.push((key.clone(), support_request(&mut conn, "support.reply", &json!({ "key": key, "body": text })).await?));
    }
    for (key, _) in &keys {
        if answers.iter().any(|(k, _)| k == key) {
            continue;
        }
        match support_request(&mut conn, "support.read", &json!({ "key": key })).await {
            Ok(a) => answers.push((key.clone(), a)),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    let mut store = support::load(&dir);
    for (key, a) in &answers {
        store.take(key, a);
        // What the person wrote themselves is seen.
        if id.is_some() && text.is_some() {
            if let Some(t) = store.threads.iter_mut().find(|t| &t.key == key && Some(&t.ticket) == id.as_ref()) {
                t.seen = t.msgs.len();
            }
        }
    }
    support::save(&dir, &store)?;
    match failed {
        Some(e) if answers.is_empty() => Err(e),
        _ => Ok(store.view()),
    }
}

/// The person opened a thread: its messages are seen.
#[tauri::command]
fn support_seen(app: AppHandle, id: String) -> Result<(), String> {
    let dir = data_dir(&app)?;
    let mut store = support::load(&dir);
    if let Some(t) = store.threads.iter_mut().find(|t| t.ticket == id) {
        t.seen = t.msgs.len();
    }
    support::save(&dir, &store)
}

/// A report taken off this device (the enclave keeps its copy until it expires).
#[tauri::command]
fn support_forget(app: AppHandle, id: String) -> Result<Value, String> {
    let dir = data_dir(&app)?;
    let mut store = support::load(&dir);
    store.threads.retain(|t| t.ticket != id);
    support::save(&dir, &store)?;
    Ok(store.view())
}

#[tauri::command]
fn support_diag(app: AppHandle, last_error: Option<String>) -> String {
    format!(
        "app      {}\nos       {} {}\nerror    {}\n",
        app.package_info().version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        last_error.unwrap_or_default().chars().take(200).collect::<String>()
    )
}

// ---- the chat vault -------------------------------------------------------------------

async fn vault_blocking<T: Send + 'static>(app: &AppHandle, f: impl FnOnce(&Path) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let dir = data_dir(app)?;
    tauri::async_runtime::spawn_blocking(move || f(&dir)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn vault_list(app: AppHandle) -> Result<Vec<vault::Meta>, String> {
    vault_blocking(&app, |d| vault::list(d)).await
}

#[tauri::command]
async fn vault_load(app: AppHandle, id: String) -> Result<Option<Value>, String> {
    vault_blocking(&app, move |d| vault::load(d, &id)).await
}

#[tauri::command]
async fn vault_save(app: AppHandle, session: Value, updated: Option<u64>) -> Result<vault::Meta, String> {
    vault_blocking(&app, move |d| vault::save(d, session, updated)).await
}

#[tauri::command]
async fn vault_remove(app: AppHandle, id: String) -> Result<(), String> {
    vault_blocking(&app, move |d| vault::remove(d, &id)).await
}

#[tauri::command]
async fn vault_purge_webdata(webview: tauri::Webview) -> Result<(), String> {
    webview.clear_all_browsing_data().map_err(|e| e.to_string())
}

// ---- files and links ------------------------------------------------------------------

/// Save bytes where the person chooses (a picture, an export). `None` = cancelled.
///
/// A desktop file dialog has no counterpart on a phone: there a file goes into a share
/// sheet and a picture into the photo library, both of which need native code
/// (`UIActivityViewController`, `writeToSavedPhotosAlbum`). Until that lands, the phone
/// says so plainly rather than failing somewhere deeper down.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
#[tauri::command]
async fn save_file(data: String, filename: String) -> Result<Option<String>, String> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let bytes = B64.decode(data.as_bytes()).map_err(|e| format!("bad file data: {e}"))?;
    match rfd::AsyncFileDialog::new().set_file_name(&filename).save_file().await {
        Some(f) => {
            f.write(&bytes).await.map_err(|e| e.to_string())?;
            Ok(Some(f.path().to_string_lossy().to_string()))
        }
        None => Ok(None),
    }
}

/// iOS: a file goes into the share sheet — the person decides where it lands (Files,
/// Mail, AirDrop). It is written to the app's own temp directory first, because the sheet
/// hands over a file URL, not bytes.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn save_file(app: AppHandle, data: String, filename: String) -> Result<Option<String>, String> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let bytes = B64.decode(data.as_bytes()).map_err(|e| format!("bad file data: {e}"))?;
    let safe = filename.replace(['/', '\\', '\0'], "_");
    let path = std::env::temp_dir().join(if safe.is_empty() { "tokumai-export".into() } else { safe });
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    let p = path.to_string_lossy().to_string();
    let (shown, rx) = (p.clone(), p.clone());
    app.run_on_main_thread(move || {
        if let Err(e) = ios_native::share::present_share_sheet(&shown) {
            log::warn!("[share] {e}");
        }
    })
    .map_err(|e| e.to_string())?;
    Ok(Some(rx))
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn save_file(_data: String, _filename: String) -> Result<Option<String>, String> {
    Err("saving to a file is not in this build yet".into())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
#[tauri::command]
async fn save_image(data: String, filename: String, mime: Option<String>, lossless: Option<bool>) -> Result<Option<String>, String> {
    let _ = (mime, lossless); // the bytes go to disk as they are
    save_file(data, filename).await
}

/// iOS: a picture goes straight to the photo library, which is where somebody looks for it
/// afterwards. iOS asks for permission itself the first time
/// (`NSPhotoLibraryAddUsageDescription`) and writes asynchronously; the answer is
/// Photos' own, so "saved" means saved. A person left staring at the permission prompt
/// is the one way the answer never comes, hence the deadline.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn save_image(app: AppHandle, data: String, filename: String, mime: Option<String>, lossless: Option<bool>) -> Result<Option<String>, String> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let _ = filename;
    let bytes = B64.decode(data.as_bytes()).map_err(|e| format!("bad image data: {e}"))?;
    let mime = mime.unwrap_or_default();
    let lossless = lossless.unwrap_or(false);
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || ios_native::share::save_image_to_photos(&bytes, &mime, lossless, tx)).map_err(|e| e.to_string())?;
    match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
        Ok(answer) => answer.map_err(|e| e.to_string())??,
        Err(_) => return Err("Photos has not answered — if it asked for permission, allow it and save again".into()),
    }
    Ok(Some("photos".into()))
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn save_image(_data: String, _filename: String, _mime: Option<String>, _lossless: Option<bool>) -> Result<Option<String>, String> {
    Err("saving a picture is not in this build yet".into())
}

/// The native image/camera picker. `source` is "library" or "camera"; the answer is the
/// picked photo as JPEG, or null when the sheet was cancelled.
#[cfg(target_os = "ios")]
#[tauri::command]
async fn pick_image(app: AppHandle, source: String) -> Result<Option<Value>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || ios_native::picker::present(&source, tx)).map_err(|e| e.to_string())?;
    let bytes = rx.await.map_err(|e| e.to_string())??;
    Ok(bytes.map(|b| {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        json!({ "mimeType": "image/jpeg", "name": "photo.jpg", "dataB64": B64.encode(&b) })
    }))
}

#[cfg(not(target_os = "ios"))]
#[tauri::command]
async fn pick_image(_source: String) -> Result<Option<Value>, String> {
    Err("the native picker exists only on iOS".into())
}

/// Only plain http(s) links and a support mailto (one address, subject and body only) may
/// reach the system; the opener hands them over as data, never through a shell.
fn is_openable_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) = url.strip_prefix("mailto:") {
        let (addr, query) = rest.split_once('?').unwrap_or((rest, ""));
        let plain = addr.split_once('@').is_some_and(|(u, h)| !u.is_empty() && h.contains('.') && !h.starts_with('.') && !h.ends_with('.'))
            && !addr.contains(',')
            && addr.chars().all(|c| c.is_ascii_alphanumeric() || "._%+-@".contains(c));
        return plain && (query.is_empty() || query.split('&').all(|kv| matches!(kv.split_once('='), Some((k, _)) if k == "subject" || k == "body")));
    }
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
    !rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()
}

#[tauri::command]
fn open_external(app: AppHandle, url: String) -> Result<(), String> {
    if !is_openable_url(&url) {
        return Err("only plain http(s) links and a support mailto are allowed".into());
    }
    // iOS goes through UIKit directly: the opener plugin's Swift package is not linked
    // into the generated Xcode project, so its command fails at runtime there and nowhere
    // else — a dead legal link on the one platform whose review reads them.
    #[cfg(target_os = "ios")]
    {
        return app.run_on_main_thread(move || ios_native::open_url(&url)).map_err(|e| e.to_string());
    }
    #[cfg(not(target_os = "ios"))]
    {
        use tauri_plugin_opener::OpenerExt;
        app.opener().open_url(&url, None::<&str>).map_err(|e| e.to_string())
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // The Nym client's Sphinx crypto is stack-hungry: big stacks for every thread.
    std::env::set_var("RUST_MIN_STACK", "16777216");
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 * 1024 * 1024).build().expect("build tokio runtime");
    tauri::async_runtime::set(rt.handle().clone());
    std::mem::forget(rt);

    tauri::Builder::default()
        .manage(AppState::default())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            // Where the data lives, told to the keystore (a phone keeps what goes with its
            // key beside the data); on iOS, out of every backup.
            match data_dir(app.handle()) {
                Ok(dir) => {
                    keystore::set_data_dir(dir.clone());
                    #[cfg(target_os = "ios")]
                    if let Err(e) = ios_native::exclude_from_backup(&dir) {
                        log::error!("[data] {e}");
                    }
                }
                Err(e) => log::error!("[data] no data directory: {e}"),
            }
            // Android: the TLS verifier needs the Activity's JNI env before the first
            // directory fetch (see init_android_tls_verifier), and the keystore the VM.
            #[cfg(target_os = "android")]
            init_android_tls_verifier();
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(if cfg!(debug_assertions) { log::LevelFilter::Info } else { log::LevelFilter::Warn })
                    .build(),
            )?;
            // Connect and attest right away, so the first question does not wait for it.
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = ensure_ready(&h).await {
                    log::warn!("[enclave] not ready: {e}");
                }
                let _ = directory(&h).await;
            });
            // The Memory Palace: a sync at start, then the upload queue (`palace`).
            tauri::async_runtime::spawn(palace_loop(app.handle().clone()));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            local_state, state,
            account_new, account_restore, account_delete, account_reveal, account_migrate_qr,
            phrase_check_start, phrase_check_verify, phrase_backup_get,
            chat, cancel_chat,
            plan_ladder, plan_checkout, plan_poll, plan_change, plan_forget,
            iap_offers, iap_buy, iap_sync,
            mixnet_route, list_entry_gateways, set_entry_gateway, set_entry_random, set_mixnet_perf, mixnet_ping,
            enclave_doors, set_enclave_door,
            app_hidden, app_resumed, mixnet_heartbeat,
            support_send, support_list, support_fetch, support_seen, support_forget, support_diag,
            vault_list, vault_load, vault_save, vault_remove, vault_purge_webdata,
            save_file, save_image, pick_image, open_external,
            voice::voice_available, voice::voice_start, voice::voice_poll, voice::voice_stop, voice::voice_cancel,
            palace_status, palace_set_config, palace_get, palace_apply, palace_log, palace_sync, palace_wipe, palace_export, palace_import,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The k-th subscription is bought under claim k, ended ones included, so the claims
    /// in use have no gaps and a restore that stops at the first empty one finds them all.
    #[test]
    fn the_next_card_claim_follows_the_last_one_used() {
        let mut p = profile::Profile::default();
        assert_eq!(next_claim(&p), 0);
        p.cards.push(profile::CardSub { k: 0, sub: "sub_a".into(), ended: true, ..Default::default() });
        p.cards.push(profile::CardSub { k: 1, sub: "sub_b".into(), ..Default::default() });
        assert_eq!(next_claim(&p), 2);
    }

    /// A card's months are asked for only when one is missing: held as a note, spent, or
    /// refused for good, it is not; a period that is over has none.
    #[test]
    fn a_card_month_is_missing_only_when_nothing_on_the_device_covers_it() {
        use tokumai_core::subscription::ms_from_civil;
        let account = account::create_account();
        let card = profile::CardSub { k: 0, sub: "sub_a".into(), tier: 1, yearly: false, start_ms: ms_from_civil(2026, 12, 3), until_ms: ms_from_civil(2027, 1, 3), ended: false };
        let paid = card_as_paid(&account, &card);
        assert_eq!(paid.proof["claim"], card_claim_hex(&account, 0));
        let now = ms_from_civil(2026, 12, 7);
        let jan = core_notes::epoch_of_ms(ms_from_civil(2027, 1, 3));
        let mut p = profile::Profile::default();
        assert_eq!(card_missing(&p, &paid, now), vec![jan]);
        p.spent.push(profile::WalletNote { rail: "stripe:sub_a".into(), epoch: jan, ..Default::default() });
        assert!(card_missing(&p, &paid, now).is_empty());
        let mut p = profile::Profile::default();
        p.notes_done.push(format!("!stripe:sub_a:{jan}:{}", card.until_ms));
        assert!(card_missing(&p, &paid, now).is_empty());
        assert!(card_missing(&profile::Profile::default(), &paid, ms_from_civil(2027, 1, 4)).is_empty());
    }

    #[test]
    fn only_plain_links_and_a_narrow_mailto_are_opened() {
        assert!(is_openable_url("https://checkout.stripe.com/c/pay/abc"));
        assert!(is_openable_url("mailto:support@tokumai.example?subject=Hi&body=x"));
        assert!(!is_openable_url("mailto:a@b.example?bcc=c@d.example"));
        assert!(!is_openable_url("mailto:a@b.example,c@d.example"));
        assert!(!is_openable_url("file:///etc/passwd"));
        assert!(!is_openable_url("https:///x"));
        assert!(!is_openable_url("https://x/a b"));
    }

    #[test]
    fn the_fingerprint_is_four_groups_of_four() {
        assert_eq!(fingerprint("abcdefghijklmnopqrst"), "abcd-efgh-ijkl-mnop");
        let _ = rand_hex(4);
    }
}

/// Android: hand rustls-platform-verifier the JNI env and the Activity so TLS checks use
/// the system trust store. Must run before any networking (the Nym client's first directory
/// fetch is TLS). Tauri does not populate `ndk_context` (that panics: "android context was
/// not initialized"); wry's `dispatch` runs a closure on the Android main thread with the
/// JNI env (jni 0.21) and the Activity — we bridge the raw pointers into the verifier's
/// jni 0.22 types.
#[cfg(target_os = "android")]
fn init_android_tls_verifier() {
    tauri::wry::prelude::dispatch(|env, activity, _webview| {
        let raw_vm = match env.get_java_vm() {
            Ok(vm) => vm.get_java_vm_pointer(),
            Err(e) => {
                log::error!("tokumai: android TLS verifier: no JavaVM from the activity env: {e}");
                return;
            }
        };
        let raw_ctx = activity.as_raw();
        // The same VM serves the keystore (keystore::android), for as long as the process lives.
        keystore::android::set_vm(raw_vm.cast());
        let vm = unsafe { jni::JavaVM::from_raw(raw_vm.cast()) };
        let res: Result<(), jni::errors::Error> = vm.attach_current_thread(|env22| {
            let context = unsafe { jni::objects::JObject::from_raw(env22, raw_ctx.cast()) };
            // Kept for the owner check (owner.rs), which needs the activity for its prompt.
            keystore::android::set_activity(env22.new_global_ref(&context)?);
            rustls_platform_verifier::android::init_with_env(env22, context)
        });
        match res {
            Ok(()) => log::info!("tokumai: android TLS verifier initialised"),
            Err(e) => log::error!("tokumai: android TLS verifier init FAILED: {e} — mixnet directory fetches will not work"),
        }
    });
}
