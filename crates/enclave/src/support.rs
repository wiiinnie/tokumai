//! Support: a report from the app, the operator's answer, and the way back.
//!
//! A report is nobody's. It arrives in an envelope signed by a key made for that one
//! request (like a palace request), and what names it afterwards is a secret the device
//! made up and keeps: the thread's id is the hash of that secret, so whoever holds the
//! secret can read the thread and write to it, and nobody else can find it. No account, no
//! address, no device id. The device asks for the answer when the person opens the support
//! sheet; nothing is pushed and nothing is polled.
//!
//! An account is in a report only when the person put it there (always for a question
//! about a payment, which cannot be answered without it). It comes with a signature by the
//! account's key over the thread's id, so support never looks an account up on a stranger's
//! say-so.
//!
//! What is kept per thread: its id, the category, the subject, the messages, the
//! diagnostics the person chose to attach, one screenshot at most, the account if given,
//! and three times (made, changed, read by nobody). A closed thread goes after
//! `SUPPORT_KEEP_CLOSED_MS`, an untouched one after `SUPPORT_KEEP_MS`.
//!
//! The operations:
//! - `support.send`  → a new thread; `{ticket}`
//! - `support.read`  → the thread a secret names, or `support.gone`
//! - `support.reply` → one more message from the person
//!
//! and for the operator (`admin`): `admin.tickets`, `admin.ticket`,
//! `admin.ticket.reply`, `admin.ticket.close`.

use crate::policy;
use crate::service::{error, Enclave};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

/// Threads waiting for the operator's answer, for the pulse line on the host (the count
/// leaves, nothing else): an alarm there mails the operator when it is above zero.
pub static WAITING: AtomicU64 = AtomicU64::new(0);

pub const CATEGORIES: &[&str] = &["technical", "bug", "payment", "idea", "other"];

#[derive(Deserialize)]
struct Req {
    key: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    diag: String,
    #[serde(default)]
    shot: String,
    /// The account's public key and its signature over the thread's id, when the person
    /// added the account.
    #[serde(default, rename = "accountKey")]
    account_key: String,
    #[serde(default, rename = "accountSig")]
    account_sig: String,
}

#[derive(Deserialize)]
struct AdminReq {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    close: bool,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The thread a secret names.
pub fn thread_id(key_hex: &str) -> Option<String> {
    if !is_hex64(key_hex) {
        return None;
    }
    let key = hex::decode(key_hex).ok()?;
    Some(hex::encode(tokumai_core::account::sha256(&[b"tokumai/support/v1/thread", &key])))
}

/// What the person and the operator call a thread: the first eight characters of its id.
fn ticket(id: &str) -> String {
    format!("T-{}", &id[..8.min(id.len())])
}

fn clean(s: &str, max: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect()
}

impl Enclave {
    /// Threads the operator has not answered yet.
    pub fn tickets_waiting(&self) -> u64 {
        self.ledger.lock().ok().and_then(|l| l.support_waiting().ok()).unwrap_or(0)
    }

    /// Kept in step with the book; called from the tick and after every change.
    pub(crate) fn support_count(&self) {
        WAITING.store(self.tickets_waiting(), Ordering::Relaxed);
    }

    pub(crate) fn support_dispatch(&self, op: &str, body: &str, now: u64) -> Value {
        if body.len() > policy::SUPPORT_MAX_SHOT_BYTES * 2 {
            return error("this report is too large");
        }
        let Ok(r) = serde_json::from_str::<Req>(body) else { return error("malformed support request") };
        let Some(id) = thread_id(&r.key) else { return error("malformed support request") };
        let answer = match op {
            "support.send" => self.support_send(&id, &r, now),
            "support.read" => self.support_read(&id),
            "support.reply" => self.support_reply(&id, &r, now),
            _ => error("unknown operation"),
        };
        self.support_count();
        answer
    }

    fn support_send(&self, id: &str, r: &Req, now: u64) -> Value {
        let text = clean(&r.body, policy::SUPPORT_MAX_TEXT);
        if text.is_empty() {
            return error("a report needs a text");
        }
        let category = if CATEGORIES.contains(&r.category.as_str()) { r.category.as_str() } else { "other" };
        let shot_len = match B64.decode(r.shot.as_bytes()) {
            Ok(b) if b.len() <= policy::SUPPORT_MAX_SHOT_BYTES => b.len(),
            Ok(_) => return error("the screenshot is too large"),
            Err(_) => return error("malformed support request"),
        };
        // The account, proved: signed over this thread's id by the account's key.
        let account = if r.account_key.is_empty() {
            None
        } else {
            match tokumai_core::account::account_owns(&r.account_key, "support", id, &r.account_sig) {
                Some(a) => Some(a),
                None => return error("the account signature does not check out"),
            }
        };
        if category == "payment" && account.is_none() {
            return error("a question about a payment needs the account it is about");
        }
        let Ok(ledger) = self.ledger.lock() else { return error("ledger unavailable") };
        let _ = ledger.support_purge(now.saturating_sub(policy::SUPPORT_KEEP_CLOSED_MS), now.saturating_sub(policy::SUPPORT_KEEP_MS));
        match ledger.support_get(id) {
            Ok(None) => {}
            // The same report again (its answer was lost on the way): the same ticket.
            Ok(Some(_)) => return json!({ "kind": "support.sent", "ticket": ticket(id) }),
            Err(e) => return error(&e),
        }
        // Nobody is behind a report, so nothing but these two numbers keeps the book
        // from being filled by one sender.
        let (threads, shot_bytes, last_hour) = ledger.support_totals(now.saturating_sub(3_600_000)).unwrap_or((0, 0, 0));
        if last_hour >= policy::SUPPORT_MAX_PER_HOUR || threads >= policy::SUPPORT_MAX_THREADS {
            return error("support is receiving more reports than it can take right now — please try again in an hour");
        }
        let shot = if shot_bytes + shot_len as u64 > policy::SUPPORT_TOTAL_SHOT_BYTES { "" } else { r.shot.as_str() };
        let thread = json!({
            "category": category,
            "subject": clean(&r.subject, policy::SUPPORT_MAX_SUBJECT),
            "diag": clean(&r.diag, policy::SUPPORT_MAX_DIAG),
            "account": account,
            "shotBytes": if shot.is_empty() { 0 } else { shot_len },
            "shotDropped": shot.is_empty() && shot_len > 0,
            "msgs": [{ "who": "you", "text": text, "at": now }],
        });
        match ledger.support_put(id, "open", now, now, &thread.to_string(), Some(shot)) {
            Ok(()) => {
                self.stats.add("support:sent", 1);
                json!({ "kind": "support.sent", "ticket": ticket(id) })
            }
            Err(e) => error(&e),
        }
    }

    fn support_read(&self, id: &str) -> Value {
        let Ok(ledger) = self.ledger.lock() else { return error("ledger unavailable") };
        match ledger.support_get(id) {
            Ok(Some(t)) => {
                let thread: Value = serde_json::from_str(&t.json).unwrap_or(Value::Null);
                json!({ "kind": "support.thread", "ticket": ticket(id), "status": t.status, "subject": thread["subject"], "category": thread["category"],
                        "msgs": thread["msgs"], "created": t.created_ms, "updated": t.updated_ms })
            }
            Ok(None) => json!({ "kind": "support.gone" }),
            Err(e) => error(&e),
        }
    }

    fn support_reply(&self, id: &str, r: &Req, now: u64) -> Value {
        let text = clean(&r.body, policy::SUPPORT_MAX_TEXT);
        if text.is_empty() {
            return error("a reply needs a text");
        }
        match self.support_append(id, "you", &text, "open", now) {
            Ok(()) => self.support_read(id),
            Err(e) => error(&e),
        }
    }

    fn support_append(&self, id: &str, who: &str, text: &str, status: &str, now: u64) -> Result<(), String> {
        let ledger = self.ledger.lock().map_err(|_| "ledger unavailable".to_string())?;
        let t = ledger.support_get(id)?.ok_or("this report is no longer kept")?;
        let mut thread: Value = serde_json::from_str(&t.json).map_err(|e| e.to_string())?;
        let msgs = thread["msgs"].as_array_mut().ok_or("this report is unreadable")?;
        if msgs.len() >= policy::SUPPORT_MAX_MSGS {
            return Err("this report is full — please open a new one".into());
        }
        msgs.push(json!({ "who": who, "text": text, "at": now }));
        ledger.support_put(id, status, t.created_ms, now, &thread.to_string(), None)
    }

    // ---- the operator's side (`admin::admin_dispatch`) ---------------------------------

    pub(crate) fn admin_tickets(&self) -> Value {
        let Ok(ledger) = self.ledger.lock() else { return error("ledger unavailable") };
        let list = ledger.support_list().unwrap_or_default();
        let rows: Vec<Value> = list
            .iter()
            .map(|t| {
                let thread: Value = serde_json::from_str(&t.json).unwrap_or(Value::Null);
                let msgs = thread["msgs"].as_array().cloned().unwrap_or_default();
                json!({ "id": t.id, "ticket": ticket(&t.id), "status": t.status, "created": t.created_ms, "updated": t.updated_ms,
                        "category": thread["category"], "subject": thread["subject"], "messages": msgs.len(),
                        "lastFrom": msgs.last().map(|m| m["who"].clone()).unwrap_or(Value::Null),
                        "hasShot": thread["shotBytes"].as_u64().unwrap_or(0) > 0, "hasAccount": thread["account"].is_string() })
            })
            .collect();
        json!({ "kind": "admin.tickets", "tickets": rows, "waiting": list.iter().filter(|t| t.status == "open").count() })
    }

    pub(crate) fn admin_ticket(&self, op: &str, body: &str, now: u64) -> Value {
        let Ok(r) = serde_json::from_str::<AdminReq>(body) else { return error("malformed request") };
        if !is_hex64(&r.id) {
            return error("malformed request");
        }
        let done = match op {
            "admin.ticket" => Ok(()),
            "admin.ticket.reply" => {
                let text = clean(&r.text, policy::SUPPORT_MAX_TEXT);
                if text.is_empty() {
                    return error("an answer needs a text");
                }
                self.support_append(&r.id, "tokumai", &text, if r.close { "closed" } else { "answered" }, now)
            }
            "admin.ticket.close" => self.ledger.lock().map_err(|_| "ledger unavailable".to_string()).and_then(|l| l.support_status(&r.id, "closed", now)),
            _ => return error("unknown operation"),
        };
        if let Err(e) = done {
            return error(&e);
        }
        self.support_count();
        let Ok(ledger) = self.ledger.lock() else { return error("ledger unavailable") };
        match ledger.support_get(&r.id) {
            Ok(Some(t)) => {
                let thread: Value = serde_json::from_str(&t.json).unwrap_or(Value::Null);
                // The screenshot only when one thread is opened, never in the list.
                let shot = if op == "admin.ticket" { ledger.support_shot(&r.id).unwrap_or_default() } else { String::new() };
                json!({ "kind": "admin.ticket", "id": t.id, "ticket": ticket(&t.id), "status": t.status, "created": t.created_ms, "updated": t.updated_ms,
                        "thread": thread, "shot": shot })
            }
            Ok(None) => error("this report is no longer kept"),
            Err(e) => error(&e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Db, Platform};

    fn enclave() -> Enclave {
        Enclave::start(Platform {
            attester: Box::new(tokumai_attest::sim::SimAttester::new([5; 32], "image-1")),
            keys: Box::new(crate::seal::FixedKeyProvider([9; 32])),
            providers: crate::provider::Providers::mock(),
            db: Db::Memory,
            pricing: tokumai_core::pricing::PricingTable::parse(crate::policy::PRICING_JSON).unwrap(),
            dev_mode: false,
            stripe: None,
            apple_api: None,
            witness: None,
            admin: Some("the-operator".into()),
        })
        .unwrap()
    }

    fn key(n: u8) -> String {
        hex::encode([n; 32])
    }

    #[test]
    fn a_report_is_answered_and_read_by_whoever_holds_its_secret() {
        let e = enclave();
        let now = crate::now_ms();
        let sent = e.support_dispatch("support.send", &json!({ "key": key(1), "category": "bug", "subject": "It hangs", "body": "The app hangs at start.", "diag": "app 0.9.0" }).to_string(), now);
        assert_eq!(sent["kind"], "support.sent", "{sent}");
        let id = thread_id(&key(1)).unwrap();
        assert_eq!(sent["ticket"], format!("T-{}", &id[..8]));
        assert_eq!(e.tickets_waiting(), 1);
        // The same report again is the same ticket, not a second one.
        let again = e.support_dispatch("support.send", &json!({ "key": key(1), "body": "The app hangs at start." }).to_string(), now);
        assert_eq!(again["ticket"], sent["ticket"]);
        assert_eq!(e.admin_tickets()["tickets"].as_array().unwrap().len(), 1);
        // Another secret finds nothing.
        assert_eq!(e.support_dispatch("support.read", &json!({ "key": key(2) }).to_string(), now)["kind"], "support.gone");
        // The operator answers; nobody waits any more; the person reads it.
        let a = e.admin_dispatch("the-operator", "admin.ticket.reply", &json!({ "id": id, "text": "Which phone?" }).to_string(), now + 1);
        assert_eq!(a["status"], "answered", "{a}");
        assert_eq!(e.tickets_waiting(), 0);
        let read = e.support_dispatch("support.read", &json!({ "key": key(1) }).to_string(), now + 2);
        assert_eq!(read["msgs"].as_array().unwrap().len(), 2);
        assert_eq!(read["msgs"][1]["who"], "tokumai");
        // The person writes back: it waits again.
        let back = e.support_dispatch("support.reply", &json!({ "key": key(1), "body": "An iPhone 17e." }).to_string(), now + 3);
        assert_eq!((back["status"].as_str(), back["msgs"].as_array().unwrap().len()), (Some("open"), 3));
        assert_eq!(e.tickets_waiting(), 1);
        let closed = e.admin_dispatch("the-operator", "admin.ticket.close", &json!({ "id": id }).to_string(), now + 4);
        assert_eq!(closed["status"], "closed");
        assert_eq!(e.tickets_waiting(), 0);
        // Not for anyone but the operator.
        assert_eq!(e.admin_dispatch("someone", "admin.tickets", "{}", now)["kind"], "error");
    }

    #[test]
    fn an_account_is_in_a_report_only_with_its_own_signature() {
        let e = enclave();
        let now = crate::now_ms();
        let acct = tokumai_core::account::create_account();
        let id = thread_id(&key(3)).unwrap();
        let body = |sig: String, category: &str| json!({ "key": key(3), "category": category, "body": "Where is my month?", "accountKey": acct.public_key_pem, "accountSig": sig }).to_string();
        // Signed for another thread: refused.
        let wrong = e.support_dispatch("support.send", &body(acct.sign("support", &thread_id(&key(4)).unwrap()), "payment"), now);
        assert_eq!(wrong["kind"], "error", "{wrong}");
        // A payment question without the account: refused.
        let bare = e.support_dispatch("support.send", &json!({ "key": key(3), "category": "payment", "body": "Where is my month?" }).to_string(), now);
        assert_eq!(bare["kind"], "error");
        let ok = e.support_dispatch("support.send", &body(acct.sign("support", &id), "payment"), now);
        assert_eq!(ok["kind"], "support.sent", "{ok}");
        let t = e.admin_dispatch("the-operator", "admin.ticket", &json!({ "id": id }).to_string(), now);
        assert_eq!(t["thread"]["account"], acct.account_id);
        // Without one, none is kept.
        e.support_dispatch("support.send", &json!({ "key": key(5), "body": "An idea." }).to_string(), now);
        let t = e.admin_dispatch("the-operator", "admin.ticket", &json!({ "id": thread_id(&key(5)).unwrap() }).to_string(), now);
        assert!(t["thread"]["account"].is_null());
    }

    #[test]
    fn a_screenshot_has_a_size_and_reports_have_a_rate() {
        let e = enclave();
        let now = crate::now_ms();
        let shot = B64.encode(vec![7u8; 1000]);
        e.support_dispatch("support.send", &json!({ "key": key(1), "body": "See the picture.", "shot": shot }).to_string(), now);
        let id = thread_id(&key(1)).unwrap();
        let list = e.admin_tickets();
        assert_eq!(list["tickets"][0]["hasShot"], true);
        assert!(!list.to_string().contains(&shot), "the list carries no picture");
        assert_eq!(e.admin_dispatch("the-operator", "admin.ticket", &json!({ "id": id }).to_string(), now)["shot"], shot);
        let big = B64.encode(vec![7u8; policy::SUPPORT_MAX_SHOT_BYTES + 1]);
        assert_eq!(e.support_dispatch("support.send", &json!({ "key": key(2), "body": "x", "shot": big }).to_string(), now)["kind"], "error");
        // The hour's limit.
        let mut refused = false;
        for i in 0..(policy::SUPPORT_MAX_PER_HOUR + 2) {
            let k = hex::encode(tokumai_core::account::sha256(&[&i.to_le_bytes()]));
            if e.support_dispatch("support.send", &json!({ "key": k, "body": "again" }).to_string(), now)["kind"] == "error" {
                refused = true;
                break;
            }
        }
        assert!(refused);
        // Closed and old: gone at the next report's arrival.
        e.admin_dispatch("the-operator", "admin.ticket.close", &json!({ "id": id }).to_string(), now);
        let later = now + policy::SUPPORT_KEEP_CLOSED_MS + 3_600_001;
        e.support_dispatch("support.send", &json!({ "key": key(9), "body": "later" }).to_string(), later);
        assert_eq!(e.support_dispatch("support.read", &json!({ "key": key(1) }).to_string(), later)["kind"], "support.gone");
    }
}
