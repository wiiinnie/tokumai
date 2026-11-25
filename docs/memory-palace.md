# Memory Palace

A memory that follows the person across chats and devices, like the memory of the big
assistants — end-to-end encrypted, so the operator can neither read it nor tie it to an
account or a payment. Built 2026-11-23; two Spaces since 2026-11-25. It replaces the
handover.md feature (a summary exported at the end of a chat and pasted back in), which is
gone without migration.

The name is the memory technique's (method of loci); code says `palace`.

## What it is made of

| | where |
|---|---|
| keys, blob names, sealing, request signatures, the plaintext shapes (index, files), merging | `crates/core/src/palace.rs` |
| the store: opaque blobs per namespace, TOFU key, replay window, quota | `crates/enclave/src/palace.rs`, tables `palace_ns` / `palace` in `ledger.rs` |
| `read_memory`: the index with a question, the tool, the provider mapping | `crates/enclave/src/memory.rs`, `openai.rs`, `gemini.rs` |
| the device's copy (both Spaces in one sealed file), the queues, what a sync is made of | `app/src-tauri/src/palace.rs` |
| the visits to the enclave, the loop, the commands | section "the Memory Palace" in `app/src-tauri/src/lib.rs` |
| which Space a chat is in and what it may read, index, tool results, extraction, what is never kept, undo | `app/public/palace.js` |
| the words, German and English | `app/public/i18n.js` (`palace.*`) |
| the screens: indicator, Space chip and sheet, palace sheet, opt-in, toast, diff, "Context used" | `app/public/index.html`, "the Memory Palace" |

## Spaces

There are two, always, and nothing to manage:

- **General** — for everything. The extraction sorts what it keeps into topics ("Home",
  "Work", "Nym", "Football"); every General chat can read all of it.
- **Confidential** — for what must stay apart: health, money, the employer. Only
  Confidential chats read it, and it reads nothing from General. It does not keep who the
  person is (below).

A chat is in one of them, or in none. A new chat is in General; the chip beside the
indicator changes that — Confidential, or "No memory" (nothing read, nothing kept). A
**running** chat does not change between General and Confidential: a sheet says why —
what was said so far would go along and tie the two together at the model provider — and
its button starts a new chat in the other. Facts move between the two only by hand (the
"move" choice beside a fact).

How it came to two (2026-11-25): first any number of Spaces made by hand, open or strict.
But a Space is only worth what the person's discipline makes of it — a question about work
asked in a "Hobbies" chat files work under Hobbies and shows the provider both together —
and open Spaces that read General were one linked domain at the provider anyway: folders,
which the topics already are. So: one memory that needs no care, and one sealed room.

What the boundary is worth, said plainly: at the **enclave** each Space is a namespace of
its own under keys of its own, and nothing stored says the two belong together. At the
**model provider** the chats of one Space can be told to belong together by what they say
— all of Confidential is one profile there, as all of General is — and the two profiles
are apart as far as what the person types allows. A name typed into a Confidential chat
names that profile; this is what the line over a new Confidential chat is for.

## Keys

Everything comes from the BIP39 seed of the 24 words, by HKDF-SHA256:

- the palace's root: `tokumai/palace/v2/root`, from the seed;
- a Space's keys: `tokumai/palace/v2/space/<id>/{enc,sign,ns}`, from the root, for
  `general` and `confidential`;
- the key of the device's own copy: `tokumai/palace/v2/local/enc`.

`enc` is an AES-256-GCM key, `sign` an Ed25519 seed, `ns` the namespace's salt. The
account key is `sha256("scrai/account/v1" ‖ seed)` and the note seed comes from the account
key: the palace's keys and the account's share nothing that can be followed from one to
the other without the seed, and neither do the two Spaces (tests:
`the_palace_and_the_account_share_nothing_that_can_be_followed_without_the_seed`,
`the_two_spaces_are_namespaces_of_their_own_and_neither_leads_to_the_other`).

- `namespaceId = sha256(signPub ‖ nsSalt)`.
- `blobId = HMAC-SHA256(encKey, "tokumai/palace/v1/blob:" ‖ fileId)`: the enclave never
  sees a file id or a title.
- A blob is `nonce(12) ‖ AES-256-GCM(plaintext)` with AAD `namespaceId ‖ blobId ‖
  version(u64 BE)`.
- The device's own cache (`palace.bin`: both Spaces) is sealed under its own key.

Two earlier layouts are still read, once: the first (2026-11-23: one namespace for
everything, `tokumai/palace/v1/{enc,sign,ns}` straight from the seed) becomes General,
its placeholders written out as the values they stood for; of the day there were Spaces
made by hand (2026-11-25, listed in a registry namespace) General stays. What either left
at the enclave is deleted.

## On the wire

`palace.list`, `palace.get`, `palace.put` (with `expected`; a stale one answers
`palace.conflict` with the version there is — the "409"), `palace.delete`, `palace.wipe`.
Each body carries `ns`, `pub`, `ts`, `nonce` and an Ed25519 signature over
`tokumai/palace/v1|ns|op|blobId|version|sha256(ct)|ts|nonce`. The key is registered on the
first write (trust on first use); the timestamp must be within five minutes and the nonce
new. The enclave knows nothing of Spaces: a Space is a namespace like any other.

The envelope around it is the usual sealed request, but signed by an account made for that
one request and thrown away — **never the account's** — and it travels over a mixnet client
made for that one namespace's visit and dropped after it, never the account's client. The
enclave does not count it as an account seen.

What the enclave stores per blob: namespace, blob id, version, ciphertext, size, written
at. Nothing else. Quota: 256 KB a blob, 2 MB and 512 blobs a namespace, 1 GB in all (the
book lives on a 4 GiB volume). The operator's console shows totals only: namespaces,
blobs, bytes.

## Sync

Local first. A change is merged into the device's copy and sealed to disk before anything
else; from then on it counts as saved. The blobs it touched go into the Space's queue, kept
in the same file (it survives a restart), and are uploaded at the NEXT session — when the
app starts or comes back after an hour or more in the background (`palace::SESSION`). Hours
or days lie between a conversation and the upload it caused, so a namespace's writes cannot
be lined up with an account's questions by their timing; the extraction itself is the
account's own request like any question and needs no delay.

A session gives each Space a moment of its own (`palace::schedule`): General 20–90 s
after it began, Confidential 2–8 minutes after that — each visit over its own mixnet
client, never within 90 s of a blind note being minted or redeemed
(`palace::SPEND_GAP_MS`). So the enclave does not see one person's two namespaces arrive
together. A visit lists, fetches what changed — the index first, then the files — merges,
and uploads what was waiting when the session began (`Local::upload_rev`); what the
session itself learns waits for the next one. If the app closes before a Space's moment,
the next session has it. "Sync now" is the person's own wish: both at once, one after the
other (just after a payment note it says it will start by itself in about a minute).

Until then the indicator says "Saved on this device · uploads next session". Failures back
off (10 s doubling to 30 min, with jitter); after five in a row the indicator says "failed".

Merging (`core::palace::merge_*`): files and lines are united by id; for the same id the
later edit wins and a deletion always wins (tombstones carry the hash of the words, not the
words); a live line whose words a tombstone of the same age or newer carries is gone;
duplicates by normalised words keep the smallest id, so every device converges on the same
result. An undone deletion comes back as a new line. A conflict on upload: fetch, merge,
seal again, retry.

A new device: the phrase, the opt-in, then each Space at its moment. Nothing to export or
import.

## The model and the palace

With each question goes the index of what the chat may read: title and description of each
file of its Space that has something sendable — and nothing of the other Space
(`palace.js::filesFor`). The enclave tells the model what the palace is and offers
one tool, `read_memory(file_id)`. A call comes back to the app in the answer
(`toolCalls`); the app reads the file from its own copy — only from among the files the
chat may read — leaves out every line and file marked "never send", cuts it to 15 KB, and
asks again with the call and the result appended. Three reads per question at most: after
that the tool stays declared but may not be called (`tool_choice: none` / `mode: NONE`).
Every round is an ordinary chat request, held and billed as such; nothing of it is kept in
the enclave.

Under an answer that read memory stands "Context used: General"; unfolded it
shows, file by file, exactly the words that went to the model (kept with the answer in the
vault).

Why `read_memory` stayed (2026-11-25, after the mixnet team's remark that the same memory
text across prompts lets a provider link them): choosing on the device what to send would
keep a chat that needs no memory unlinkable, but needs an embedding model in the app on
every platform; most chats need the memory anyway, and "No memory" is one tap away. Rephrasing memory on the device was dropped too: a provider links by what
is said, not by the wording. The lever is keeping the confidential apart.

Providers: OpenAI (`function_call` / `function_call_output`) and Gemini (`functionCall`
with its thought signature handed back, `functionResponse`). Not for picture models. Grok
is not a provider here.

## Writing memory

A chat is looked at for memory once it is **left behind**, never while it is going on
(what was said is in the chat itself; a request then costs and brings nothing — until
2026-11-25 it ran after 60 s without input, which in practice was after every answer):

- when another chat is opened or a new one begun — while the next question is being
  typed; a question sent before the result is back waits for it (25 s at most), so what
  was just learned already counts;
- when the app starts, or comes back after an hour or more in the background, as soon as
  the route stands — this catches every chat the app was put away in;
- by hand ("Save to Memory Palace" on the chat in the rail).

Not when the app goes to the background: frozen mid-request, it would be paid for and
lost. Which chats have something to look at is a list of chat ids on the device.

The app sends the turns since the last extraction (at least two, at least one of them the
person's) and the index of the chat's Space to the cheapest text model of the provider the
chat was held with, with a prompt that asks for JSON only: durable facts, no inferences.
Several chats left behind go into **one** request when they are of the same Space and the
same provider — never chats of the two Spaces together, never a chat to a provider that
has not seen it; a very long chat goes in parts of 60 000 characters.
The answer becomes changes to **that Space and no other** (`palace.js::parseExtraction`; a
correction names the old fact by its words, so the lines themselves are never sent). Then:
"Memory updated · General · View · Undo" — or, with "Ask before saving", the sheet with
checkboxes first. The cost shows under the answer as "Memory update".

**What is never kept**, and the person is told each time, with the reason ("Not saved: …"
in the toast and the sheet):

| | where | by the rule the model is given | by a check on the device |
|---|---|---|---|
| recovery phrase, card number, IBAN, API key of a known make | anywhere | yes | yes — 12+ words of the BIP39 list in a row, Luhn, mod 97, the key's prefix |
| password, PIN, account numbers of other shapes | anywhere | yes | no: they have no shape to check |
| name, names of people close, street address, date of birth | Confidential | yes | no |
| email address, phone number | Confidential | yes | yes |

The rule does most of the work, in any language; the check is the net beneath for what
has a shape. A city, an employer, an age are kept in Confidential: they are what it is
for, and do not say who. This does not stop what is typed from reaching the provider in
that chat — it stops it from going out again with every later one. What the person adds by
hand on the palace screen is theirs to decide and is not checked.

Off, "No memory" for the chat, or no palace: nothing runs.

## No check of what is typed

There is none (2026-11-25). The Data Guard (attachments, OCR) went on 2026-11-23, the
personal-information check with its placeholders two days later. What the person types is
sent as typed, and kept as typed but for the rules above — in General a real name too. The reasoning: a name typed into a chat names
that chat at the provider whatever a check does afterwards, and what limits how far it
reaches is the Space, not a placeholder. What stays in the person's hands: "never send"
on a fact or a file, deleting it, "No memory" for a chat, Confidential.

## Threat model: what changes

| Aspect | Before (stateless) | With the Memory Palace | Mitigation |
|---|---|---|---|
| Content at the server | Nothing stored | Ciphertext only; the keys never leave the devices | AES-256-GCM, keys from the phrase |
| Linkability at the server | Every request unlinkable | **Two long-lived pseudonyms, one per Space**, each with an activity pattern: sync times, sizes, how often it changes | Keys of its own per Space, visits minutes apart over separate mixnet clients, throwaway envelope keys, no IP anywhere, uploads a session late; padding later |
| Palace ↔ payment | n/a | None by design | Separate derivation, separate requests and clients, 90 s away from any note |
| Linkability at the model provider | Within one chat | **By content, across the chats of one Space**: General is one profile, Confidential another — apart unless the person types the link | Two Spaces that never read each other, no change of Space in a running chat, "never send", "No memory" chats |
| A real name typed into a chat | Names that chat | Names the chat — and the profile of the Space it is in | Confidential does not keep it, so it does not go out again; the line over a new Confidential chat asks to leave it out. What the provider already has, it has |
| Value of the phrase | Access and credit | **Access and the whole memory** | Said at the opt-in; the phrase is already behind the device's owner check |
| Data at rest, legal requests | None | Ciphertext only, unreadable without the phrase | "Delete entire Memory Palace" removes every namespace at the server and the device's copy; the book's snapshots are kept 14 days (`probe.sh backups`), so a deleted blob is gone from every copy after that |

Residual, said plainly: with few users, two namespaces that are visited minutes apart
session after session can still be guessed to belong together by someone who watches the
enclave's book over time; "Sync now" visits them one after the other.

Opt-in at first start with the trade-off said plainly; "This device only" keeps no server
copy at all.

## Not yet (Tokumai 2.0)

A model of our own in an attested enclave (which removes the provider as an observer),
retrieval inside the enclave, choosing on the device what to send (embeddings), padding
blobs to size buckets and dummy reads, a storage quota paid with a separate note. Known
limits now: what a chat taught is extracted at the next start and uploaded at the session
after that, so it reaches another device two openings of the app later; a desktop app left open for days starts no new session, so nothing goes up
until it is restarted or "Sync now" is tapped; a wipe on one device does not reach the copies other devices hold
(they keep theirs until they wipe too, and a change made there uploads again); the status
lines are the app's own, not frames from the enclave (the enclave answers whole, it does
not stream); the enclave image pinned on 2026-11-23 still tells the model about
placeholders in one sentence of the `read_memory` instruction — gone from the source,
gone from the next image.
