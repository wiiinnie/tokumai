# Audit of the Memory Palace rework (commit a9307d6), 2026-11-25

Two read-only reviews by separate reviewers, one of the interface (`app/public/`), one
of the Rust side (`crates/core/src/palace.rs`, `app/src-tauri/src/palace.rs`, the palace
section of `app/src-tauri/src/lib.rs`). "Confirmed" means the reviewer traced the code path;
"plausible" means it needs a test.

**Fixed on 2026-11-26** (the commit after the one that added this file): I1, I2, I3, I4,
I5, I6, I7, I10, I11, I12 (the non-string entry), and of I8 the overwritten sheet; R1,
R2, R3, R4, R5, R6 (the stalled queue and the import's size; tombstones are still never
pruned), R7, R9, and of R10 the `manifest` id, the partial import and the unbounded
`skipped`. **Still open:** I8 (rename rows blank in the "ask" sheet), I9, I12 ("Context
used" omits refused reads), R8, R10 (duplicate visit after "Sync now"; deleted facts'
text in the log until cleared), R11.

## Interface

| # | Severity | Where | What |
|---|---|---|---|
| I1 | high | `index.html` `spacePick`, `palace.js` `switchVerdict` | A running chat changes General ↔ Confidential in two taps via "No memory": both steps return "ok", no sheet, no new chat. The next question sends the old transcript beside the other memory's index. Fix: remember the first Space a chat with messages had; any change to the other one is "new". |
| I2 | high | `index.html` `palVendorOf`, `palaceExtract` | Extraction sends all pending turns to the provider of the LAST answer. A model switch mid-chat (OpenAI text, then a Google picture; or with topic-shift pruning) sends turns to a provider that never saw them. The fallbacks (`sess.model`, `currentModel`) do the same. Fix: split pending turns by the vendor of each answer; no fallback; skip unknown. |
| I3 | medium | `palace.js` `parseExtraction` | The never-kept check covers the fact text only, not a new file's title/description or a rename. An IBAN or email as a title passes and then goes out in the index with every question. |
| I4 | medium | `palace.js` `hasSecret` | Card and IBAN checks test only the greedy match: a card followed by its expiry or CVC, dotted/NBSP/full-width digits, an IBAN followed by a BIC or bank name, lower case, hyphens — all kept. Fix: normalise, then test every window. |
| I5 | medium | `index.html` `palChat` | "Three reads per question" is three rounds: every call of a round is answered. One reply with N parallel calls gets N files. Fix: count calls. |
| I6 | low | `palace.js` `PHONE`, `KEY` | US and bracketed phone forms are not seen in Confidential; false positive on "0800 12345 euros"; `sk_live_…`, `github_pat_…` pass. |
| I7 | low | `index.html` `palExtractGroup` | Look-back saves its own loaded copy of a chat: if the chat was reopened meanwhile, `palaceAt` is lost (turns extracted and billed twice) or a newer exchange is overwritten. |
| I8 | low | `index.html` `showPalAsk` | "Ask before saving": a second group in one look-back overwrites the first group's pending sheet (its turns already marked done); rename ops show as a blank row. |
| I9 | low | `index.html` `palSetSpace` | Changing Space while busy drops the pending turns silently (safe for privacy, facts lost). |
| I10 | plausible, low | `palExtractGroup` | `chatRaw` has no timeout: a hung request keeps `palExtracting`/`palWork` set until restart; every question then waits 25 s. |
| I11 | plausible, low | `palace.js` `spaceIdFor` | Chats from before the palace was on become General with `palaceAt` 0: one new answer and the whole old history is extracted. |
| I12 | plausible, low | `esc()` / `memUsedHtml` | `esc()` throws on a truthy non-string; a malformed `memUsed` entry breaks that chat's rendering. "Context used" omits "not available" answers. |

Found sound: escaping in every new view, the event delegation, `spaceIdFor` on odd values,
`read_memory` answering only from the chat's Space, batching by Space and provider,
"No memory" chats never extracted, what `localStorage` holds, no stuck question.

## Rust side

| # | Severity | Where | What |
|---|---|---|---|
| R1 | high | `lib.rs` `palace_loop`, `palace.rs` `due`, `failed` | `due_ms` is wall-clock and no gap is enforced at visit time. After a short sleep or an offline stretch both Spaces are due and are visited 5 s apart: the enclave sees both namespaces in one burst. Fix: keep the time of the last visit and refuse another Space within N minutes; draw Confidential's slot when General has finished. |
| R2 | high | `lib.rs` `palace_wipe`, loop | "Delete entire Memory Palace" (and the migration wipes) send the wipes on consecutive 5 s ticks: links the namespaces. Fix: space wipes like visits. |
| R3 | medium | `lib.rs` `palace_wipe`, `with_store` | Server wipes are queued only when the palace is on and not local-only, and run only then. A palace that synced earlier keeps its server copy and comes back. Migration wipes are dropped if local-only is on at that moment. |
| R4 | medium | `lib.rs` `palace_wipe`, account change | `forget` runs without the visit lock: a visit in flight re-fetches the wiped palace; after an account change it writes the OLD account's memory into the new account's `palace.bin`, to be uploaded under the new namespace. Fix: take `palace_net`, or a generation counter. |
| R5 | medium | `index.html` `palToggle`, `lib.rs` | Any palace toggle starts a new session, which resets `upload_rev`: this session's facts go up 20–90 s later. Deletions (`gone`) are not gated by `upload_rev` at all. |
| R6 | medium | `lib.rs` upload queue, `palace.rs` `import` | One blob over 256 KB (or the quota) aborts the visit; the queue order is fixed, so nothing after it ever uploads. Reachable by import (no limits) and by growth (tombstones are never pruned). |
| R7 | medium-low | `lib.rs` fetch | Fetch uses `remote > local version`: after a wipe elsewhere and a re-upload from version 1, a device that remembers version 7 never fetches. Blobs the enclave lost are not marked dirty. |
| R8 | low | `lib.rs` | The 90 s gap after a payment note is one-directional: a note call can start during a palace request. |
| R9 | low | `palace.rs` `load` | An unreadable `palace.bin` is silently replaced by an empty store at the next save (every 5 s). No fsync. |
| R10 | low | several | An index entry with id `manifest` is accepted; `import` saves a partial merge on error; "Sync now" can be followed by a duplicate visit; hand-made Space secrets sit in plaintext `palace-config.json` until wiped; the log keeps deleted facts' text until cleared and `skipped` is unbounded. |
| R11 | plausible | `core` merge | Equal `updated` on two devices: each keeps its own copy (divergence). A tombstone from a fast clock drops a fact re-added elsewhere. A re-uploaded deleted file can stay orphaned at the enclave. |

Found sound: key derivation and domain separation, blob sealing and its AAD, no rollback
or forgery by the enclave, request signing, a fresh mixnet client and throwaway envelope
key per visit and per wipe, the wipe queue cannot stall, no sync during a pending wipe,
no lost edit during a put, no panic on server or import data, no keys or facts in logs,
the activity log sealed and out of exports.
