//! The support reports of this device: for each one the secret that names it at the
//! enclave (`tokumai_enclave::support`), and what was last read of it. Kept in one file
//! under the vault's key and nowhere else — there is no account behind a report, so it
//! does not follow the person to another device.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// How many reports a device keeps; the oldest go first.
const KEEP: usize = 20;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Thread {
    /// The secret: whoever holds it reads the thread. Never shown, never sent anywhere but
    /// to the enclave inside a sealed request.
    pub key: String,
    /// "T-1a2b3c4d", what the person and the operator call it.
    pub ticket: String,
    pub subject: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub status: String,
    /// When it last changed at the enclave (or was sent).
    pub at: u64,
    #[serde(default)]
    pub msgs: Vec<Value>,
    /// How many messages the person has seen.
    #[serde(default)]
    pub seen: usize,
    /// The enclave no longer keeps it.
    #[serde(default)]
    pub gone: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Store {
    pub threads: Vec<Thread>,
}

fn path(dir: &Path) -> PathBuf {
    dir.join("support.json")
}

pub fn load(dir: &Path) -> Store {
    std::fs::read_to_string(path(dir)).ok().and_then(|raw| crate::vault::open_text(&raw).ok()).and_then(|plain| serde_json::from_str(&plain).ok()).unwrap_or_default()
}

pub fn save(dir: &Path, store: &Store) -> Result<(), String> {
    let plain = serde_json::to_string(store).map_err(|e| e.to_string())?;
    crate::vault::write_text(&path(dir), &crate::vault::seal_text(&plain)?)
}

pub fn new_key() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// The id the enclave keeps the thread under: the hash of its secret (the same function
/// as `tokumai_enclave::support::thread_id`; the account signs it).
pub fn thread_id(key_hex: &str) -> Result<String, String> {
    let key = hex::decode(key_hex).map_err(|e| e.to_string())?;
    Ok(hex::encode(tokumai_core::account::sha256(&[b"tokumai/support/v1/thread", &key])))
}

impl Store {
    pub fn add(&mut self, t: Thread) {
        self.threads.retain(|x| x.key != t.key);
        self.threads.insert(0, t);
        self.threads.truncate(KEEP);
    }

    /// What the enclave said about one thread, taken over.
    pub fn take(&mut self, key: &str, answer: &Value) {
        let Some(t) = self.threads.iter_mut().find(|t| t.key == key) else { return };
        if answer["kind"] == "support.gone" {
            t.gone = true;
            return;
        }
        if answer["kind"] != "support.thread" {
            return;
        }
        t.gone = false;
        t.status = answer["status"].as_str().unwrap_or("open").to_string();
        t.at = answer["updated"].as_u64().unwrap_or(t.at);
        t.msgs = answer["msgs"].as_array().cloned().unwrap_or_default();
    }

    /// For the interface: never the secret.
    pub fn view(&self) -> Value {
        json!({ "threads": self.threads.iter().map(|t| {
            // An answer nobody has looked at: a message of ours past what was seen.
            let unread = t.msgs.iter().skip(t.seen).any(|m| m["who"] == "tokumai");
            json!({ "id": t.ticket, "subject": t.subject, "category": t.category, "status": if t.gone { "no longer kept" } else { t.status.as_str() },
                    "at": t.at, "unread": unread, "answered": t.msgs.iter().any(|m| m["who"] == "tokumai"), "gone": t.gone, "msgs": t.msgs })
        }).collect::<Vec<_>>() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_unread_until_the_thread_was_opened_and_the_secret_never_shows() {
        let mut s = Store::default();
        let key = new_key();
        s.add(Thread { key: key.clone(), ticket: "T-12345678".into(), subject: "It hangs".into(), status: "open".into(), at: 1, msgs: vec![json!({ "who": "you", "text": "x", "at": 1 })], seen: 1, ..Default::default() });
        assert_eq!(s.view()["threads"][0]["unread"], false);
        s.take(&key, &json!({ "kind": "support.thread", "status": "answered", "updated": 5, "msgs": [{ "who": "you", "text": "x", "at": 1 }, { "who": "tokumai", "text": "y", "at": 5 }] }));
        let v = s.view();
        assert_eq!((v["threads"][0]["unread"].as_bool(), v["threads"][0]["status"].as_str(), v["threads"][0]["at"].as_u64()), (Some(true), Some("answered"), Some(5)));
        assert!(!v.to_string().contains(&key), "the secret is not for the interface");
        s.threads[0].seen = 2;
        assert_eq!(s.view()["threads"][0]["unread"], false);
        s.take(&key, &json!({ "kind": "support.gone" }));
        assert_eq!(s.view()["threads"][0]["status"], "no longer kept");
        // The same id here as at the enclave.
        assert_eq!(thread_id(&hex::encode([1u8; 32])).unwrap().len(), 64);
        for i in 0..30 {
            s.add(Thread { key: format!("{i:064x}"), ..Default::default() });
        }
        assert_eq!(s.threads.len(), KEEP);
    }
}
