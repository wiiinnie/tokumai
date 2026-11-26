//! The Memory Palace on this device: the copy that counts here, the queue of what still
//! has to reach the enclave, and the sync with the other devices of the same phrase.
//!
//! The palace is made of two Spaces (`tokumai_core::palace`): General, for everything,
//! and Confidential, for what must stay apart. Each is a namespace of its own at the
//! enclave. Here they are kept together, sealed as one file.
//!
//! Local first. A change is merged into the palace and sealed to `<data_dir>/palace.bin`
//! (under a key of its own, from the phrase) before anything else happens; from that
//! moment the memory counts as updated. The blob(s) it touched go into the Space's queue,
//! kept in the same file, so it survives a restart, and go up at the NEXT session.
//!
//! A session (the app started, or came back after an hour away) syncs each Space at a
//! moment of its own, minutes apart, each over a mixnet client of its own — so the enclave
//! does not see the two namespaces of one person arrive together —
//! and never within `SPEND_GAP` of a blind note being minted or redeemed. "Sync now" is
//! the person's own wish and does them one after the other at once.
//!
//! What protects the person: the enclave sees namespaces that no account names and that
//! do not name each other, blobs under HMAC names, and ciphertext. Every palace request
//! goes in an envelope signed by a key made for that one request and thrown away; inside,
//! it is signed by the Space's key.
//!
//! The interface sees plaintext — it shows the palace, builds the index that goes with a
//! question, answers `read_memory` — but never a key.

use crate::keystore::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokumai_core::palace::{self as core, FileEntry, Line, Manifest, MemFile, PalaceKeys, PalaceRoot, SignedFields, CONFIDENTIAL_ID, GENERAL_ID, MANIFEST_ID, SPACES};

const FILE: &str = "palace.bin";
const CONFIG: &str = "palace-config.json";
/// How long after a blind note was minted or redeemed no palace request goes out.
pub const SPEND_GAP_MS: u64 = 90_000;
/// How long after a session began General is synced, and how long after it Confidential.
const FIRST_SLOT_MS: (u64, u64) = (20_000, 90_000);
const NEXT_SLOT_MS: (u64, u64) = (120_000, 480_000);

/// A session has started and its Spaces have not been given their moments yet. What the palace
/// learns during a session is kept on the device and goes up at the NEXT one: hours or
/// days between a conversation and the upload it caused, not seconds — so a namespace's
/// writes cannot be lined up with an account's questions by their timing (2026-11-23).
pub static SESSION: AtomicBool = AtomicBool::new(true);
/// The session that is about to begin was asked for by "Sync now": its Spaces are visited
/// at once, not minutes apart.
pub static AT_ONCE: AtomicBool = AtomicBool::new(false);
/// After this many failed attempts in a row the indicator says so (and keeps trying).
const ATTEMPTS_BEFORE_ERROR: u32 = 5;
/// The longest wait between two attempts.
const BACKOFF_MAX_MS: u64 = 30 * 60_000;

/// When the account last spent or minted a blind note (`lib.rs` notes the moment).
pub static LAST_SPEND_MS: AtomicU64 = AtomicU64::new(0);

/// Counts every time the palace on this device is thrown away (`forget`: a wipe, a new
/// account, the phrase removed). A visit that began before notes the number and writes
/// nothing once it has moved on — or it would bring the deleted palace back, or carry
/// one account's memory into the next account's file (audit R4, 2026-11-26).
static GENERATION: AtomicU64 = AtomicU64::new(0);
pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// Two namespaces of one person are never touched close together, whatever made them
/// due at the same moment — a phone asleep past both moments, a stretch without a
/// route, two wipes in a queue (audit R1 and R2, 2026-11-26: the moments were given
/// minutes apart, and nothing held them apart when they were kept). The last namespace
/// touched and when; another one waits at least `NEXT_SLOT_MS`.
static LAST_TOUCH: std::sync::Mutex<(String, u64)> = std::sync::Mutex::new((String::new(), 0));
/// `target` as in `Config::wipes` (`wipe_space(id)` for a Space). None: go ahead. Some:
/// not before this moment.
pub fn too_soon(target: &str, now: u64) -> Option<u64> {
    let last = LAST_TOUCH.lock().ok()?;
    if last.0.is_empty() || last.0 == target || now.saturating_sub(last.1) >= NEXT_SLOT_MS.0 {
        return None;
    }
    Some(last.1 + rand_between(NEXT_SLOT_MS.0, NEXT_SLOT_MS.1))
}
pub fn touched(target: &str, now: u64) {
    if let Ok(mut last) = LAST_TOUCH.lock() {
        *last = (target.to_string(), now);
    }
}

/// Namespaces whose copy at the enclave is to be deleted (`Config::wipes`): a Space's
/// (by its id — or, for a Space of the day there were Spaces made by hand, its secret),
/// that day's registry, the first layout's.
pub const WIPE_REGISTRY: &str = "registry";
pub const WIPE_FIRST_LAYOUT: &str = "first";
pub fn wipe_space(id: &str) -> String {
    format!("space:{id}")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn rand_between(lo: u64, hi: u64) -> u64 {
    lo + rand::random::<u64>() % (hi - lo + 1)
}

/// What the person chose, and what is still owed to the enclave. Nothing secret.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// None until the person has been asked (the palace is opt-in).
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, rename = "localOnly")]
    pub local_only: bool,
    /// "Delete entire Memory Palace" was chosen and the enclave's copy is not gone yet:
    /// nothing is synced meanwhile — or the old palace would come back from the server.
    #[serde(default, rename = "wipePending")]
    pub wipe_pending: bool,
    /// Namespaces still to be deleted at the enclave (the whole palace, an earlier
    /// layout's): tried until each is gone. Kept here so it survives a restart.
    #[serde(default)]
    pub wipes: Vec<String>,
}

pub fn config(dir: &Path) -> Config {
    std::fs::read_to_string(dir.join(CONFIG)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn set_config(dir: &Path, c: &Config) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    write_atomic(&dir.join(CONFIG), &serde_json::to_string(c).map_err(|e| e.to_string())?)
}

/// One Space as kept on this device.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Local {
    pub manifest: Manifest,
    pub files: BTreeMap<String, MemFile>,
    /// The server's version of each blob (by file id) as last seen or written.
    pub remote: BTreeMap<String, u64>,
    /// Blobs (by file id) changed here and not yet uploaded, with the local revision of
    /// the change — an upload clears an entry only if nothing changed since.
    pub dirty: BTreeMap<String, u64>,
    /// Files deleted here whose blobs are still on the server.
    pub gone: BTreeSet<String>,
    /// The revision at which each of them was deleted: like any change, a deletion goes
    /// to the enclave at the session after the one it was made in (`upload_rev`).
    pub gone_at: BTreeMap<String, u64>,
    pub rev: u64,
    /// Changes up to this revision go up at this session's visit: what was waiting when
    /// the session began. What the session itself learns waits for the next one.
    pub upload_rev: u64,
    /// When this Space is synced next (its moment in the session, or the next attempt
    /// after a failed one); 0: not before the next session.
    pub due_ms: u64,
    pub attempts: u32,
    pub last_sync_ms: u64,
    pub last_error: Option<String>,
    /// The last attempt failed on the way (no route), not at the enclave.
    pub offline: bool,
}

/// Everything kept on this device, sealed as one: both Spaces, by id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub spaces: BTreeMap<String, Local>,
    /// What happened to the memory, newest first, for the person to look up on the palace
    /// screen: what was kept, what was not and why, what arrived from another device.
    /// Kept on this device only, sealed with the rest; never synced.
    pub log: Vec<Value>,
}

/// How many entries the log keeps.
const LOG_ENTRIES: usize = 60;

/// Note something in the log. `entry` says what (`applied`, `skipped`, `remote`); the id,
/// the moment and the Space are added here.
pub fn log_add(s: &mut Store, space: &str, mut entry: Value, now: u64) {
    entry["id"] = json!(core::new_id("e_"));
    entry["ts"] = json!(now);
    entry["space"] = json!(space);
    s.log.insert(0, entry);
    s.log.truncate(LOG_ENTRIES);
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// The palace as kept here — and, when it was just moved over from an earlier layout, the
/// namespaces of that layout to delete at the enclave. The first layout (2026-11-23: one
/// namespace for everything) becomes General, its placeholders written out as the values
/// they stood for; of the day there were Spaces made by hand (2026-11-25) General stays
/// and the rest goes. A file that does not open with this phrase (another account was on
/// the device) is started afresh.
pub fn load(dir: &Path, root: &PalaceRoot) -> (Store, Vec<String>) {
    let Ok(raw) = std::fs::read(path(dir)) else { return (Store::default(), Vec::new()) };
    let open = |k: &PalaceKeys| k.open_local(&raw).ok().and_then(|p| serde_json::from_slice::<Value>(&p).ok());
    // Only what was ever at the enclave is deleted there: a palace that stayed on the
    // device has no namespace to name.
    let synced = |l: &Value| l["remote"].as_object().is_some_and(|o| !o.is_empty()) || l["last_sync_ms"].as_u64().unwrap_or(0) > 0;
    if let Some(s) = open(&root.local()).and_then(|v| serde_json::from_value(v).ok()) {
        return (s, Vec::new());
    }
    if let Some(v) = open(&root.registry_of_a_day()) {
        let mut s = Store::default();
        if let Ok(general) = serde_json::from_value::<Local>(v["spaces"][GENERAL_ID].clone()) {
            s.spaces.insert(GENERAL_ID.into(), general);
        }
        let mut wipes = Vec::new();
        if v["reg_remote"].as_u64().unwrap_or(0) > 0 {
            wipes.push(WIPE_REGISTRY.to_string());
        }
        for x in v["registry"]["spaces"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            if let (Some(id), Some(secret)) = (x["id"].as_str(), x["secret"].as_str()) {
                if id != GENERAL_ID && synced(&v["spaces"][id]) {
                    wipes.push(wipe_space(secret));
                }
            }
        }
        return (s, wipes);
    }
    match open(root.first_layout()) {
        Some(v) => (from_first_layout(&v), if synced(&v) { vec![WIPE_FIRST_LAYOUT.to_string()] } else { Vec::new() }),
        None => {
            // A file that is there and opens under none of this phrase's keys: damaged, or
            // another phrase's. Not written over by the empty palace that follows — set
            // aside once, so that what it held is not lost without a trace (audit R9).
            let aside = dir.join(format!("{FILE}.unreadable"));
            if !aside.exists() {
                let _ = std::fs::rename(path(dir), aside);
            }
            (Store::default(), Vec::new())
        }
    }
}

fn from_first_layout(v: &Value) -> Store {
    let mut l: Local = serde_json::from_value(v.clone()).unwrap_or_default();
    let map: Vec<(String, String)> = v["placeholders"]["map"].as_array().map(|a| a.iter().filter_map(|p| Some((p["ph"].as_str()?.to_string(), p["value"].as_str()?.to_string()))).collect()).unwrap_or_default();
    let plain = |t: &mut String| {
        for (ph, value) in &map {
            if t.contains(ph.as_str()) {
                *t = t.replace(ph.as_str(), value);
            }
        }
    };
    for f in l.manifest.files.iter_mut() {
        plain(&mut f.title);
        plain(&mut f.description);
    }
    for f in l.files.values_mut() {
        f.lines.iter_mut().for_each(|x| plain(&mut x.text));
    }
    // A new namespace: nothing of it is at the enclave yet.
    l.remote.clear();
    l.gone.clear();
    l.dirty.clear();
    (l.attempts, l.due_ms, l.last_error, l.offline) = (0, 0, None, false);
    for id in known_ids(&l) {
        l.rev += 1;
        l.dirty.insert(id, l.rev);
    }
    let mut s = Store::default();
    s.spaces.insert(GENERAL_ID.into(), l);
    s
}

pub fn save(dir: &Path, root: &PalaceRoot, s: &Store) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let sealed = root.local().seal_local(&serde_json::to_vec(s).map_err(|e| e.to_string())?);
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, &sealed).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path(dir))
        .map_err(|e| e.to_string())
}

/// The palace on this device, thrown away. Call it holding the lock that guards the file
/// (`AppState::palace_local`): a visit in flight checks `generation()` under the same
/// lock, and writes nothing after this.
pub fn forget(dir: &Path) {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    let _ = std::fs::remove_file(path(dir));
    let _ = std::fs::remove_file(dir.join(format!("{FILE}.unreadable")));
}

impl Local {
    pub fn touch(&mut self, file_id: &str) {
        self.rev += 1;
        self.dirty.insert(file_id.to_string(), self.rev);
    }

    fn entry_mut(&mut self, file_id: &str) -> Option<&mut FileEntry> {
        self.manifest.files.iter_mut().find(|f| f.id == file_id)
    }

    fn title_of(&self, file_id: &str) -> String {
        self.manifest.files.iter().find(|f| f.id == file_id).map(|f| f.title.clone()).unwrap_or_default()
    }

    fn file_changed(&mut self, file_id: &str) {
        if let Some(e) = self.entry_mut(file_id) {
            e.version += 1;
        }
        self.touch(file_id);
        self.touch(MANIFEST_ID);
    }

    fn pending(&self) -> usize {
        self.dirty.len() + self.gone.len()
    }

    /// The live files and lines, for the interface.
    fn view(&self) -> Vec<Value> {
        self.manifest
            .files
            .iter()
            .filter(|f| !f.deleted)
            .map(|f| {
                let lines: Vec<&Line> = self.files.get(&f.id).map(|m| m.lines.iter().filter(|l| !l.deleted).collect()).unwrap_or_default();
                json!({ "id": f.id, "title": f.title, "description": f.description, "neverSend": f.never_send, "version": f.version, "updated": f.updated, "lines": lines })
            })
            .collect()
    }
}

impl Store {
    /// A Space's copy here; None for an id that is not one of the two.
    pub fn local(&mut self, id: &str) -> Option<&mut Local> {
        SPACES.iter().find(|(x, _)| *x == id)?;
        Some(self.spaces.entry(id.to_string()).or_default())
    }

    /// The two Spaces with their live files and lines, for the interface.
    pub fn view(&self) -> Value {
        let none = Local::default();
        let spaces: Vec<Value> = SPACES.iter().map(|(id, title)| json!({ "id": id, "title": title, "strict": *id == CONFIDENTIAL_ID, "files": self.spaces.get(*id).unwrap_or(&none).view() })).collect();
        json!({ "spaces": spaces, "log": self.log })
    }

    pub fn file_count(&self) -> usize {
        self.spaces.values().map(|l| l.manifest.files.iter().filter(|f| !f.deleted).count()).sum()
    }

    /// How many facts are kept here.
    pub fn fact_count(&self) -> usize {
        self.spaces.values().flat_map(|l| l.files.values()).map(|f| f.lines.iter().filter(|x| !x.deleted).count()).sum()
    }

    pub fn pending(&self) -> usize {
        self.spaces.values().map(Local::pending).sum()
    }

    pub fn last_sync_ms(&self) -> u64 {
        self.spaces.values().map(|l| l.last_sync_ms).max().unwrap_or(0)
    }

    pub fn last_error(&self) -> Option<String> {
        self.spaces.values().find_map(|l| l.last_error.clone())
    }

    /// Is anything waiting that no moment of this session will take up?
    pub fn waits_for_next_session(&self) -> bool {
        !SESSION.load(Ordering::Relaxed) && self.spaces.values().any(|l| l.pending() > 0 && l.due_ms == 0)
    }

    /// The Space that is due, if one is.
    pub fn due(&self, now: u64) -> Option<String> {
        SPACES.iter().map(|(id, _)| *id).find(|id| self.spaces.get(*id).is_some_and(|l| l.due_ms != 0 && l.due_ms <= now)).map(String::from)
    }

    /// The text form of everything, for an export the person asked for.
    pub fn export(&self) -> Value {
        let none = Local::default();
        let spaces: Vec<Value> = SPACES
            .iter()
            .map(|(id, title)| {
                let l = self.spaces.get(*id).unwrap_or(&none);
                json!({ "id": id, "title": title, "manifest": l.manifest, "files": l.files.values().collect::<Vec<_>>() })
            })
            .collect();
        json!({ "schema": "tokumai/palace-export@2", "exported": now_ms(), "spaces": spaces })
    }
}

/// Give each Space its moment in the session that has just begun: General first,
/// Confidential minutes later — or both now (`at_once`, for "Sync now"). What was waiting
/// in a Space goes up at its moment; what the session learns waits for the next.
pub fn schedule(s: &mut Store, now: u64, at_once: bool) {
    let mut t = now;
    for (i, (id, _)) in SPACES.iter().enumerate() {
        if !at_once {
            let (lo, hi) = if i == 0 { FIRST_SLOT_MS } else { NEXT_SLOT_MS };
            t += rand_between(lo, hi);
        }
        if let Some(l) = s.local(id) {
            l.due_ms = t.max(1);
            l.upload_rev = l.rev;
        }
    }
}

/// An export brought back (`Store::export`, or the first layout's, which goes into
/// General): each of the two Spaces is merged into the one here. Returns how many facts
/// it changed here.
pub fn import(s: &mut Store, data: &Value) -> Result<usize, String> {
    // What a namespace may hold at the enclave is 2 MB: a file beyond that could be
    // taken in here and then never go up, and hold everything after it back.
    if data.to_string().len() > 2_000_000 {
        return Err("this export is larger than a Memory Palace can be (2 MB)".into());
    }
    let first;
    let spaces: &[Value] = match data["schema"].as_str() {
        Some("tokumai/palace-export@2") => data["spaces"].as_array().map(Vec::as_slice).unwrap_or(&[]),
        Some("tokumai/palace-export@1") => {
            first = [json!({ "id": GENERAL_ID, "manifest": data["manifest"], "files": data["files"] })];
            &first
        }
        _ => return Err("this is not a Memory Palace export".into()),
    };
    let mut n = 0;
    for sp in spaces {
        let Some(l) = sp["id"].as_str().and_then(|id| s.local(id)) else { continue };
        n += merge_remote(l, MANIFEST_ID, sp["manifest"].to_string().as_bytes())?;
        for f in sp["files"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let fid = f["id"].as_str().unwrap_or("").to_string();
            if fid.is_empty() || fid == MANIFEST_ID || !l.manifest.files.iter().any(|e| e.id == fid) {
                continue;
            }
            n += merge_remote(l, &fid, f.to_string().as_bytes())?;
        }
        for fid in known_ids(l) {
            l.touch(&fid);
        }
    }
    Ok(n)
}

/// One change, as the interface (or the extraction) asks for it.
#[derive(Debug, Clone, Deserialize)]
pub struct Op {
    pub op: String,
    #[serde(default, rename = "fileId")]
    pub file_id: Option<String>,
    #[serde(default, rename = "newFileTitle")]
    pub new_file_title: Option<String>,
    #[serde(default, rename = "newFileDescription")]
    pub new_file_description: Option<String>,
    #[serde(default, rename = "lineId")]
    pub line_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "neverSend")]
    pub never_send: Option<bool>,
}

const MAX_LINE_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 80;
const MAX_DESCRIPTION_CHARS: usize = 240;

fn clip(s: &str, n: usize) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(n).collect()
}

/// Apply changes, in order. Returns what actually changed, for the "Memory updated"
/// sheet and its undo: `{op, fileId, fileTitle, lineId, text, before}`.
pub fn apply(l: &mut Local, ops: &[Op], now: u64) -> Vec<Value> {
    let mut done = Vec::new();
    for o in ops {
        // A file named by title is found by title (case aside) or made.
        let file_id = match (&o.file_id, &o.new_file_title) {
            (Some(id), _) if l.manifest.files.iter().any(|f| &f.id == id && !f.deleted) => Some(id.clone()),
            (_, Some(title)) if !title.trim().is_empty() => {
                let t = clip(title, MAX_TITLE_CHARS);
                match l.manifest.files.iter().find(|f| !f.deleted && f.title.to_lowercase() == t.to_lowercase()) {
                    Some(f) => Some(f.id.clone()),
                    None if o.op == "add" => {
                        let id = core::new_id("f_");
                        l.manifest.files.push(FileEntry {
                            id: id.clone(),
                            title: t,
                            description: clip(o.new_file_description.as_deref().unwrap_or(""), MAX_DESCRIPTION_CHARS),
                            version: 0,
                            never_send: false,
                            updated: now,
                            deleted: false,
                        });
                        l.files.insert(id.clone(), MemFile::new(&id));
                        l.touch(MANIFEST_ID);
                        Some(id)
                    }
                    None => None,
                }
            }
            _ => None,
        };
        match o.op.as_str() {
            "add" | "restore" => {
                let Some(fid) = file_id else { continue };
                let text = clip(o.text.as_deref().unwrap_or(""), MAX_LINE_CHARS);
                if text.is_empty() {
                    continue;
                }
                let file = l.files.entry(fid.clone()).or_insert_with(|| MemFile::new(&fid));
                let h = core::text_hash(&text);
                if file.lines.iter().any(|x| !x.deleted && core::text_hash(&x.text) == h) {
                    continue; // already known
                }
                let id = core::new_id("l_");
                file.lines.push(Line { id: id.clone(), text: text.clone(), never_send: o.never_send.unwrap_or(false), updated: now, deleted: false, h: String::new() });
                l.file_changed(&fid);
                done.push(json!({ "op": "add", "fileId": fid, "fileTitle": l.title_of(&fid), "lineId": id, "text": text }));
            }
            "update" => {
                let (Some(fid), Some(lid)) = (file_id, &o.line_id) else { continue };
                let text = clip(o.text.as_deref().unwrap_or(""), MAX_LINE_CHARS);
                let Some(line) = l.files.get_mut(&fid).and_then(|f| f.lines.iter_mut().find(|x| &x.id == lid && !x.deleted)) else { continue };
                if text.is_empty() || line.text == text {
                    continue;
                }
                let before = std::mem::replace(&mut line.text, text.clone());
                line.updated = now;
                l.file_changed(&fid);
                done.push(json!({ "op": "update", "fileId": fid, "fileTitle": l.title_of(&fid), "lineId": lid, "text": text, "before": before }));
            }
            "delete" => {
                let (Some(fid), Some(lid)) = (file_id, &o.line_id) else { continue };
                let Some(line) = l.files.get_mut(&fid).and_then(|f| f.lines.iter_mut().find(|x| &x.id == lid && !x.deleted)) else { continue };
                let before = line.text.clone();
                let never = line.never_send;
                core::tombstone(line, now);
                l.file_changed(&fid);
                done.push(json!({ "op": "delete", "fileId": fid, "fileTitle": l.title_of(&fid), "lineId": lid, "before": before, "neverSend": never }));
            }
            "line.flag" => {
                let (Some(fid), Some(lid)) = (file_id, &o.line_id) else { continue };
                let Some(line) = l.files.get_mut(&fid).and_then(|f| f.lines.iter_mut().find(|x| &x.id == lid && !x.deleted)) else { continue };
                line.never_send = o.never_send.unwrap_or(false);
                line.updated = now;
                l.file_changed(&fid);
                done.push(json!({ "op": "line.flag", "fileId": fid, "lineId": lid }));
            }
            "file.update" => {
                let Some(fid) = file_id else { continue };
                let Some(e) = l.entry_mut(&fid) else { continue };
                if let Some(t) = &o.title {
                    let t = clip(t, MAX_TITLE_CHARS);
                    if !t.is_empty() {
                        e.title = t;
                    }
                }
                if let Some(d) = &o.description {
                    e.description = clip(d, MAX_DESCRIPTION_CHARS);
                }
                if let Some(n) = o.never_send {
                    e.never_send = n;
                }
                e.updated = now;
                l.touch(MANIFEST_ID);
                done.push(json!({ "op": "file.update", "fileId": fid }));
            }
            "file.delete" => {
                let Some(fid) = file_id else { continue };
                let Some(e) = l.entry_mut(&fid) else { continue };
                e.deleted = true;
                e.updated = now;
                let title = e.title.clone();
                l.files.remove(&fid);
                l.dirty.remove(&fid);
                l.gone.insert(fid.clone());
                l.touch(MANIFEST_ID);
                l.gone_at.insert(fid.clone(), l.rev);
                done.push(json!({ "op": "file.delete", "fileId": fid, "fileTitle": title }));
            }
            _ => {}
        }
    }
    done
}

/// Merge what another device wrote (one blob of a Space, by file id) into the copy here. Returns how
/// many facts the merge changed here (added, changed or removed), for "updated from another
/// device (3 changes)".
pub fn merge_remote(l: &mut Local, file_id: &str, plain: &[u8]) -> Result<usize, String> {
    let live = |f: &MemFile| -> BTreeMap<String, String> { f.lines.iter().filter(|x| !x.deleted).map(|x| (x.id.clone(), x.text.clone())).collect() };
    match file_id {
        MANIFEST_ID => {
            let mut theirs: Manifest = serde_json::from_slice(plain).map_err(|e| format!("the palace index is unreadable: {e}"))?;
            // A file cannot bear the index's own name (its facts would never sync), nor none.
            theirs.files.retain(|f| !f.id.is_empty() && f.id != MANIFEST_ID);
            let merged = core::merge_manifest(&l.manifest, &theirs);
            let changed = merged.files.iter().filter(|f| !l.manifest.files.contains(f)).count();
            // A file deleted elsewhere goes here too.
            for f in merged.files.iter().filter(|f| f.deleted) {
                l.files.remove(&f.id);
                l.dirty.remove(&f.id);
            }
            l.manifest = merged;
            Ok(changed)
        }
        id => {
            if l.manifest.files.iter().any(|f| f.id == id && f.deleted) {
                return Ok(0);
            }
            let theirs: MemFile = serde_json::from_slice(plain).map_err(|e| format!("a palace file is unreadable: {e}"))?;
            let mine = l.files.get(id).cloned().unwrap_or_else(|| MemFile::new(id));
            let merged = core::merge_file(&mine, &theirs);
            let (a, b) = (live(&mine), live(&merged));
            let changed = b.iter().filter(|(k, v)| a.get(*k) != Some(v)).count() + a.keys().filter(|k| !b.contains_key(*k)).count();
            l.files.insert(id.to_string(), merged);
            Ok(changed)
        }
    }
}

/// The plaintext of one blob, by file id.
pub fn plaintext(l: &Local, file_id: &str) -> Vec<u8> {
    match file_id {
        MANIFEST_ID => serde_json::to_vec(&l.manifest),
        id => serde_json::to_vec(&l.files.get(id).cloned().unwrap_or_else(|| MemFile::new(id))),
    }
    .unwrap_or_default()
}

/// Every file id whose blob there may be: the index, and every file it names.
pub fn known_ids(l: &Local) -> Vec<String> {
    let mut ids = vec![MANIFEST_ID.to_string()];
    ids.extend(l.manifest.files.iter().filter(|f| !f.deleted).map(|f| f.id.clone()));
    ids
}

/// A failed attempt at a Space: wait longer each time, up to half an hour, and remember why.
pub fn failed(l: &mut Local, why: &str, offline: bool, now: u64) {
    l.attempts = l.attempts.saturating_add(1);
    let wait = (10_000u64 << l.attempts.min(12)).min(BACKOFF_MAX_MS);
    l.due_ms = now + wait + rand_between(0, wait / 4);
    l.last_error = Some(why.chars().take(200).collect());
    l.offline = offline;
}

/// A Space is in step: nothing more of it until the next session.
pub fn succeeded(l: &mut Local, now: u64) {
    l.attempts = 0;
    l.last_error = None;
    l.offline = false;
    l.last_sync_ms = now;
    l.due_ms = 0;
}

/// The indicator's state (`palace.sync.*` in the interface), over all Spaces.
pub fn state(cfg: &Config, has_account: bool, syncing: bool, s: &Store) -> &'static str {
    if !has_account {
        return "locked";
    }
    if cfg.enabled != Some(true) {
        return "off";
    }
    if cfg.local_only {
        return "local_only";
    }
    if syncing {
        return "syncing";
    }
    if s.spaces.values().any(|l| l.attempts >= ATTEMPTS_BEFORE_ERROR && !l.offline) {
        return "error";
    }
    if s.spaces.values().any(|l| l.offline && l.attempts > 0) {
        return "offline";
    }
    if s.pending() > 0 {
        return "pending_upload";
    }
    "up_to_date"
}

// ---- the requests -------------------------------------------------------------------

/// A signed palace request body, for the namespace `keys` are the keys of (a Space's). The envelope it travels in is signed by a throwaway key (`lib.rs`),
/// never by the account.
pub fn body(keys: &PalaceKeys, op: &str, blob_id: &str, blob_ids: &[String], expected: u64, ct: &[u8]) -> (String, Value) {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    let nonce = core::new_id("n_") + &core::new_id("");
    let ts = now_ms();
    let joined = blob_ids.join(",");
    let (b, v) = match op {
        "get" => (joined.as_str(), 0),
        "put" => (blob_id, expected + 1),
        "delete" => (blob_id, expected),
        _ => ("", 0),
    };
    let hash = core::ct_hash(ct);
    let sig = keys.sign_request(&SignedFields { op, blob_id: b, version: v, ct_sha256: &hash, ts, nonce: &nonce });
    let mut body = json!({ "ns": keys.namespace(), "pub": keys.sign_pub_hex(), "ts": ts, "nonce": nonce, "sig": sig });
    match op {
        "get" => body["blobIds"] = json!(blob_ids),
        "put" => {
            body["blobId"] = json!(blob_id);
            body["expected"] = json!(expected);
            body["ct"] = json!(B64.encode(ct));
        }
        "delete" => {
            body["blobId"] = json!(blob_id);
            body["expected"] = json!(expected);
        }
        _ => {}
    }
    (format!("palace.{op}"), body)
}

#[cfg(test)]
mod tests {
    use super::*;
    const M: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";

    fn op(v: Value) -> Op {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_change_is_local_first_and_waits_for_the_next_session() {
        let mut l = Local::default();
        let now = 1_000_000;
        let done = apply(&mut l, &[op(json!({ "op": "add", "newFileTitle": "Work", "newFileDescription": "Job, role", "text": "Works at Telekom" }))], now);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["fileTitle"], "Work");
        let fid = done[0]["fileId"].as_str().unwrap().to_string();
        assert!(l.dirty.contains_key(&fid) && l.dirty.contains_key(MANIFEST_ID));
        assert_eq!(l.due_ms, 0, "nothing goes up in the session that learned it");
        // The same fact again is not a change; a file named by its title is reused.
        assert!(apply(&mut l, &[op(json!({ "op": "add", "newFileTitle": "work", "text": "works at telekom." }))], now).is_empty());
        assert_eq!(l.manifest.files.len(), 1);
        // Undo of an add is a delete; undo of a delete comes back as a new line.
        let lid = done[0]["lineId"].as_str().unwrap();
        let del = apply(&mut l, &[op(json!({ "op": "delete", "fileId": fid, "lineId": lid }))], now + 1);
        assert_eq!(del[0]["before"], "Works at Telekom");
        let back = apply(&mut l, &[op(json!({ "op": "restore", "fileId": fid, "text": "Works at Telekom" }))], now + 2);
        assert_ne!(back[0]["lineId"], lid);
        assert_eq!(l.view()[0]["lines"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn the_cache_opens_only_with_the_phrase_and_two_devices_converge() {
        let dir = std::env::temp_dir().join(format!("tokumai-palace-{}", core::new_id("")));
        let root = PalaceRoot::from_mnemonic(M).unwrap();
        let mut on_phone = Store::default();
        let phone = on_phone.local(GENERAL_ID).unwrap();
        let fid = apply(phone, &[op(json!({ "op": "add", "newFileTitle": "Home", "text": "Lives in Berlin" }))], 1)[0]["fileId"].as_str().unwrap().to_string();
        save(&dir, &root, &on_phone).unwrap();
        let (back, wipes) = load(&dir, &root);
        assert!(wipes.is_empty());
        assert_eq!(back.spaces[GENERAL_ID].manifest, on_phone.spaces[GENERAL_ID].manifest);
        let stranger = PalaceRoot::from_mnemonic(&tokumai_core::account::create_account().mnemonic).unwrap();
        assert_eq!(load(&dir, &stranger).0.file_count(), 0, "another phrase starts afresh");
        let _ = std::fs::remove_dir_all(&dir);
        // A second device with the same phrase gets the index and the file, merges them,
        // and adds its own fact; the phone merges that back.
        let mut phone = on_phone.spaces[GENERAL_ID].clone();
        let mut laptop = Local::default();
        merge_remote(&mut laptop, MANIFEST_ID, &plaintext(&phone, MANIFEST_ID)).unwrap();
        assert_eq!(merge_remote(&mut laptop, &fid, &plaintext(&phone, &fid)).unwrap(), 1);
        apply(&mut laptop, &[op(json!({ "op": "add", "fileId": fid, "text": "Has a dog" }))], 5);
        apply(&mut phone, &[op(json!({ "op": "add", "fileId": fid, "text": "Cycles to work" }))], 6);
        assert_eq!(merge_remote(&mut phone, &fid, &plaintext(&laptop, &fid)).unwrap(), 1);
        merge_remote(&mut laptop, &fid, &plaintext(&phone, &fid)).unwrap();
        let texts = |l: &Local| {
            let mut t: Vec<String> = l.files[&fid].lines.iter().filter(|x| !x.deleted).map(|x| x.text.clone()).collect();
            t.sort();
            t
        };
        assert_eq!(texts(&phone), texts(&laptop));
        assert_eq!(texts(&phone).len(), 3);
    }

    #[test]
    fn the_indicator_says_what_is_true() {
        let on = Config { enabled: Some(true), ..Config::default() };
        let mut s = Store::default();
        assert_eq!(state(&on, false, false, &s), "locked");
        assert_eq!(state(&Config::default(), true, false, &s), "off");
        assert_eq!(state(&on, true, true, &s), "syncing");
        assert_eq!(state(&on, true, false, &s), "up_to_date");
        let l = s.local(GENERAL_ID).unwrap();
        apply(l, &[op(json!({ "op": "add", "newFileTitle": "X", "text": "y" }))], 1);
        assert_eq!(state(&on, true, false, &s), "pending_upload");
        let l = s.local(GENERAL_ID).unwrap();
        failed(l, "no route", true, 2);
        assert_eq!(state(&on, true, false, &s), "offline");
        let l = s.local(GENERAL_ID).unwrap();
        for _ in 0..ATTEMPTS_BEFORE_ERROR {
            failed(l, "refused", false, 3);
        }
        assert!(l.due_ms <= 3 + BACKOFF_MAX_MS + BACKOFF_MAX_MS / 4);
        assert_eq!(state(&on, true, false, &s), "error");
    }

    #[test]
    fn there_are_two_spaces_and_a_fact_is_in_the_one_it_was_given_to() {
        let mut s = Store::default();
        assert!(s.local("s_other").is_none() && s.local("").is_none());
        apply(s.local(CONFIDENTIAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "Health", "text": "Allergic to penicillin" }))], 2);
        apply(s.local(GENERAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "Home", "text": "Lives in Hamburg" }))], 2);
        let view = s.view();
        let spaces = view["spaces"].as_array().unwrap();
        assert_eq!(spaces.iter().map(|x| (x["id"].as_str().unwrap(), x["strict"].as_bool().unwrap())).collect::<Vec<_>>(), [(GENERAL_ID, false), (CONFIDENTIAL_ID, true)]);
        assert_eq!(spaces[0]["files"][0]["lines"][0]["text"], "Lives in Hamburg");
        assert_eq!(spaces[1]["files"][0]["lines"][0]["text"], "Allergic to penicillin");
        assert!(!spaces[0].to_string().contains("penicillin"));
        // Each has keys and a namespace of its own.
        let root = PalaceRoot::from_mnemonic(M).unwrap();
        assert_ne!(root.space(GENERAL_ID).namespace(), root.space(CONFIDENTIAL_ID).namespace());
    }

    #[test]
    fn the_log_keeps_the_newest_and_stays_on_the_device() {
        let mut s = Store::default();
        for i in 0..LOG_ENTRIES + 5 {
            log_add(&mut s, GENERAL_ID, json!({ "skipped": ["secret"], "n": i }), i as u64);
        }
        assert_eq!(s.log.len(), LOG_ENTRIES);
        assert_eq!(s.log[0]["n"], LOG_ENTRIES + 4);
        assert_eq!(s.log[0]["space"], GENERAL_ID);
        assert!(s.log[0]["id"].as_str().unwrap().starts_with("e_"));
        assert_eq!(s.view()["log"].as_array().unwrap().len(), LOG_ENTRIES);
        assert!(s.export().get("log").is_none(), "an export is the memory, not what happened to it");
    }

    #[test]
    fn a_session_gives_each_space_a_moment_of_its_own() {
        let mut s = Store::default();
        let now = 10_000_000;
        apply(s.local(CONFIDENTIAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "X", "text": "y" }))], 1);
        assert_eq!(s.due(now + BACKOFF_MAX_MS), None, "nothing is due before a session gives it a moment");
        schedule(&mut s, now, false);
        let (g, c) = (s.spaces[GENERAL_ID].due_ms, s.spaces[CONFIDENTIAL_ID].due_ms);
        assert!(g >= now + FIRST_SLOT_MS.0 && g <= now + FIRST_SLOT_MS.1);
        assert!(c - g >= NEXT_SLOT_MS.0, "the two are minutes apart");
        assert_eq!(s.due(now), None);
        assert_eq!(s.due(g), Some(GENERAL_ID.to_string()));
        succeeded(s.local(GENERAL_ID).unwrap(), g);
        assert_eq!(s.due(g), None);
        // What the session learns after it began waits for the next one.
        let before = s.spaces[CONFIDENTIAL_ID].upload_rev;
        apply(s.local(CONFIDENTIAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "X", "text": "z" }))], 2);
        assert!(s.spaces[CONFIDENTIAL_ID].dirty.values().any(|rev| *rev > before));
        // "Sync now": both at once, with everything that waits.
        schedule(&mut s, now, true);
        assert!(s.spaces.values().all(|l| l.due_ms == now && l.upload_rev == l.rev));
    }

    #[test]
    fn a_palace_of_the_first_layout_becomes_general_with_its_values_written_out() {
        let dir = std::env::temp_dir().join(format!("tokumai-palace-{}", core::new_id("")));
        let root = PalaceRoot::from_mnemonic(M).unwrap();
        let mut old = Local::default();
        let fid = apply(&mut old, &[op(json!({ "op": "add", "newFileTitle": "Family", "text": "Daughter is called [PERSON_1]" }))], 1)[0]["fileId"].as_str().unwrap().to_string();
        // Never synced: there is nothing at the enclave to delete.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), root.first_layout().seal_local(&serde_json::to_vec(&old).unwrap())).unwrap();
        assert!(load(&dir, &root).1.is_empty());
        old.remote.insert(fid.clone(), 3);
        let mut v = serde_json::to_value(&old).unwrap();
        v["placeholders"] = json!({ "schema": "tokumai/palace-placeholders@1", "map": [{ "ph": "[PERSON_1]", "value": "Anna", "kind": "person", "updated": 1 }] });
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), root.first_layout().seal_local(&serde_json::to_vec(&v).unwrap())).unwrap();
        let (s, wipes) = load(&dir, &root);
        assert_eq!(wipes, [WIPE_FIRST_LAYOUT]);
        let g = &s.spaces[GENERAL_ID];
        assert_eq!(g.files[&fid].lines[0].text, "Daughter is called Anna");
        assert!(g.remote.is_empty() && g.dirty.contains_key(&fid) && g.dirty.contains_key(MANIFEST_ID), "all of it goes up under the new namespace");
        save(&dir, &root, &s).unwrap();
        assert!(load(&dir, &root).1.is_empty(), "moved once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn of_the_day_of_spaces_made_by_hand_general_stays_and_the_rest_is_deleted() {
        let dir = std::env::temp_dir().join(format!("tokumai-palace-{}", core::new_id("")));
        let root = PalaceRoot::from_mnemonic(M).unwrap();
        let mut general = Local::default();
        let fid = apply(&mut general, &[op(json!({ "op": "add", "newFileTitle": "Home", "text": "Lives in Hamburg" }))], 1)[0]["fileId"].as_str().unwrap().to_string();
        general.remote.insert(fid.clone(), 2);
        let v = json!({
            "registry": { "schema": "tokumai/palace-registry@1", "spaces": [
                { "id": "general", "title": "General", "secret": "general" },
                { "id": "s_1", "title": "Health", "secret": "abc123", "strict": true },
                { "id": "s_2", "title": "Never synced", "secret": "def456" },
            ] },
            "reg_remote": 2,
            "spaces": { "general": general, "s_1": { "last_sync_ms": 5 }, "s_2": Local::default() },
        });
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), root.registry_of_a_day().seal_local(&serde_json::to_vec(&v).unwrap())).unwrap();
        let (s, wipes) = load(&dir, &root);
        assert_eq!(wipes, [WIPE_REGISTRY.to_string(), wipe_space("abc123")]);
        assert_eq!(s.spaces.keys().collect::<Vec<_>>(), [GENERAL_ID]);
        assert_eq!(s.spaces[GENERAL_ID].remote[&fid], 2, "General's namespace is the same as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_namespaces_are_never_touched_close_together_and_a_deletion_waits_like_any_change() {
        let now = 50_000_000;
        assert_eq!(too_soon(&wipe_space(GENERAL_ID), now), None, "nothing was touched yet");
        touched(&wipe_space(GENERAL_ID), now);
        assert_eq!(too_soon(&wipe_space(GENERAL_ID), now + 1_000), None, "the same namespace again is no link");
        let until = too_soon(&wipe_space(CONFIDENTIAL_ID), now + 5_000).expect("another namespace, five seconds later");
        assert!(until >= now + NEXT_SLOT_MS.0 && until <= now + NEXT_SLOT_MS.1);
        assert!(too_soon(WIPE_REGISTRY, now + NEXT_SLOT_MS.0 - 1).is_some());
        assert_eq!(too_soon(&wipe_space(CONFIDENTIAL_ID), now + NEXT_SLOT_MS.0), None);
        // A file deleted during a session is deleted at the enclave at the next one.
        let mut l = Local::default();
        let fid = apply(&mut l, &[op(json!({ "op": "add", "newFileTitle": "X", "text": "y" }))], 1)[0]["fileId"].as_str().unwrap().to_string();
        l.upload_rev = l.rev;
        apply(&mut l, &[op(json!({ "op": "file.delete", "fileId": fid }))], 2);
        assert!(l.gone.contains(&fid) && l.gone_at[&fid] > l.upload_rev);
        // The palace thrown away: whoever began before knows.
        let before = generation();
        forget(&std::env::temp_dir().join(format!("tokumai-palace-{}", core::new_id(""))));
        assert!(generation() > before);
    }

    #[test]
    fn an_export_comes_back_into_the_space_it_names() {
        let mut a = Store::default();
        apply(a.local(CONFIDENTIAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "Health", "text": "Allergic to penicillin" }))], 2);
        apply(a.local(GENERAL_ID).unwrap(), &[op(json!({ "op": "add", "newFileTitle": "Home", "text": "Lives in Berlin" }))], 2);
        let mut export = a.export();
        export["spaces"].as_array_mut().unwrap().push(json!({ "id": "s_gone", "title": "Hobbies", "manifest": {}, "files": [] }));
        let mut b = Store::default();
        assert_eq!(import(&mut b, &export).unwrap(), 4, "two files, two facts; a Space there is not is left out");
        let texts = |s: &Store, id: &str| -> Vec<String> { s.spaces[id].files.values().flat_map(|f| f.lines.iter().map(|l| l.text.clone())).collect() };
        assert_eq!(texts(&b, CONFIDENTIAL_ID), ["Allergic to penicillin"]);
        assert_eq!(texts(&b, GENERAL_ID), ["Lives in Berlin"]);
        assert!(b.pending() > 0);
        assert!(import(&mut b, &json!({ "schema": "something else" })).is_err());
    }
}
