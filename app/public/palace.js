// ---------------------------------------------------------------------------
// palace.js — the Memory Palace's logic on the interface side. Pure: no storage, no DOM,
// no network (the sealed copy, the queues and the sync are Rust's, `palace.rs`).
//
// - the two Spaces: which one a chat is in (General unless it says Confidential — or
//   none), and that a chat reads its own Space only;
// - the index that goes with a question (title + description per file, never a file's
//   contents, never a file marked "never send");
// - the answer to a `read_memory` call (the file's lines minus the "never send" ones, cut
//   to the size the enclave accepts);
// - the extraction: which turns are new since the last one, the prompt, and reading the
//   model's JSON back into changes the Rust side applies — and what is never kept
//   (secrets, anywhere; who the person is, in Confidential), with the reason;
// - the "Memory updated" sheet: changes grouped by file, and their undo.
// ---------------------------------------------------------------------------

import { BIP39_EN } from "./bip39-en.js";

export const PALACE_DEFAULTS = Object.freeze({
  updates: "auto",      // "auto" | "ask" | "off"
});
/** How much conversation one extraction request carries at most (characters). */
export const BATCH_CHARS = 60_000;

/** What the enclave accepts per `read_memory` result, with room to spare. */
export const MAX_RESULT_BYTES = 15 * 1024;
/** `read_memory` calls per question, as the enclave counts them. */
export const MAX_READS = 3;
export const MAX_INDEX = 64;

/** The Space for everything, and the one for what must stay apart. There are these two. */
export const GENERAL = "general";
export const CONFIDENTIAL = "confidential";

const bytes = (s) => new TextEncoder().encode(s).length;

export function spaceOf(palace, id) {
  return ((palace && palace.spaces) || []).find((s) => s.id === id) || null;
}

/**
 * The Space a chat is in: "" for none (no memory is read or written). A chat is in
 * General unless it says Confidential; a chat that names anything else (a Space of the
 * day there were Spaces made by hand) has no memory.
 * @param {{space?:string, incognito?:boolean}} session
 */
export function spaceIdFor(session, { on = true } = {}) {
  if (!on) return "";
  session = session || {};   // no chat yet: the next one starts in General
  if (session.incognito || session.space === "") return "";
  if (!session.space || session.space === GENERAL) return GENERAL;
  return session.space === CONFIDENTIAL ? CONFIDENTIAL : "";
}

/**
 * The files a chat in a Space may read, each with the Space it is from: the Space's own,
 * and nothing of the other.
 */
export function filesFor(palace, spaceId) {
  const sp = spaceOf(palace, spaceId);
  return sp ? (sp.files || []).map((f) => ({ ...f, space: sp.title })) : [];
}

/**
 * May a chat that is running change its memory to `to`? Never to the OTHER Space than the
 * one it has been in (`was`: the Space its first question was asked in): what was said so
 * far stays in the chat, and would tie the two together at the model provider — a new
 * chat is the way ("new"). That holds whatever stands between, "No memory" included: a
 * chat that left General for no memory cannot enter Confidential (until 2026-11-26 it
 * could, in two taps). To or from no memory, and back into its own Space, nothing is
 * tied ("ok").
 * @returns {"same"|"ok"|"new"}
 */
export function switchVerdict(from, to, was = "") {
  if (from === to) return "same";
  const home = was || from;
  return to && home && to !== home ? "new" : "ok";
}

// ---- what is never kept ---------------------------------------------------------------
// The extraction is told the rules and mostly keeps them; these are the net beneath, for
// what has a shape that can be checked on the device. A password has none: for that the
// rule is all there is.

function luhn(num) {
  let sum = 0, alt = false;
  for (let i = num.length - 1; i >= 0; i--) {
    let d = +num[i];
    if (alt) { d *= 2; if (d > 9) d -= 9; }
    sum += d; alt = !alt;
  }
  return sum % 10 === 0;
}
function ibanValid(raw) {
  const t = raw.replace(/\s/g, "").toUpperCase();
  if (!/^[A-Z]{2}\d{2}[A-Z0-9]{11,30}$/.test(t)) return false;
  const n = (t.slice(4) + t.slice(0, 4)).replace(/[A-Z]/g, (c) => String(c.charCodeAt(0) - 55));
  let rem = 0;
  for (const ch of n) rem = (rem * 10 + +ch) % 97;
  return rem === 1;
}
const KEY = /(?:sk-[A-Za-z0-9_\-]{20,}|sk_(?:live|test)_[A-Za-z0-9]{16,}|AKIA[0-9A-Z]{16}|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|xox[abprs]-[A-Za-z0-9\-]{10,}|AIza[0-9A-Za-z_\-]{30,})/;
const EMAIL = /[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}/;
// International (+49 170 …, +1 (555) 123-4567), national with a leading 0, and the North
// American shape (555-123-4567, (555) 123 4567).
const PHONE = /(?<![\w+.\/])(?:(?:\+|00)[1-9]\d{0,2}[\s\-/.]?(?:\(\d{1,4}\)[\s\-/.]?)?\d(?:[\s\-/.]?\d){6,13}|0\d{2,4}(?:[\s\-/.]?\d){5,11}(?!\s*(?:euro|eur|€|\$|usd|dollar))|\(?\d{3}\)?[\s.\-]\d{3}[\s.\-]\d{4})(?![\w.])/i;

/** As compared: full-width digits and odd spaces made plain. */
const plain = (text) => String(text || "").normalize("NFKC").replace(/[\u00a0\u2000-\u200b\u202f]/g, " ");

/**
 * A card number anywhere in the text: 13 to 19 digits with a valid check digit, read from
 * the start of any group of digits — so an expiry date or a security code written after
 * the number does not hide it, nor does a number before it.
 */
function hasCard(text) {
  const t = plain(text);
  for (const run of t.matchAll(/\d(?:[ .\-]{0,2}\d)+/g)) {
    const groups = run[0].split(/[ .\-]+/);
    for (let g = 0; g < groups.length; g++) {
      const digits = groups.slice(g).join("");
      for (let n = 13; n <= Math.min(19, digits.length); n++) {
        // A whole number of groups, never the middle of one. The usual lengths (15, 16)
        // anywhere; the rare ones only as the whole of what is written, or every long
        // number would be a card one time in ten for each of them.
        let k = 0, at = g;
        while (at < groups.length && k < n) k += groups[at++].length;
        const usual = n === 15 || n === 16, whole = g === 0 && at === groups.length;
        if (k === n && (usual || whole) && luhn(digits.slice(0, n))) return true;
      }
    }
  }
  return false;
}

const IBAN_LENGTH = Object.fromEntries("AD24 AE23 AL28 AT20 AZ28 BA20 BE16 BG22 BH22 BR29 BY28 CH21 CR22 CY28 CZ24 DE22 DK18 DO28 EE20 EG29 ES24 FI18 FO18 FR27 GB22 GE22 GI23 GL18 GR27 GT28 HR21 HU28 IE22 IL23 IQ23 IS26 IT27 JO30 KW30 KZ20 LB28 LC32 LI21 LT20 LU20 LV21 MC27 MD24 ME22 MK19 MR27 MT31 MU30 NL18 NO15 PK24 PL28 PS29 PT25 QA29 RO24 RS22 SA24 SC31 SE24 SI19 SK24 SM27 ST25 SV28 TL23 TN24 TR26 UA29 VA22 VG24 XK20".split(" ").map((x) => [x.slice(0, 2), Number(x.slice(2))]));
/** An IBAN anywhere in the text, whatever follows it (a BIC, a bank's name), in any case. */
function hasIban(text) {
  const t = plain(text).toUpperCase().replace(/-/g, " ");
  for (const m of t.matchAll(/(?<![A-Z0-9])[A-Z]{2}\d{2}(?: ?[A-Z0-9]){11,30}/g)) {
    const flat = m[0].replace(/ /g, "");
    // At the country's own length (what follows is something else); a country not on the
    // list, as written.
    const n = IBAN_LENGTH[flat.slice(0, 2)];
    if (n ? flat.length >= n && ibanValid(flat.slice(0, n)) : ibanValid(flat.slice(0, 34))) return true;
  }
  return false;
}

/** Twelve or more words of the recovery-phrase list in a row. */
function hasPhrase(text) {
  let run = 0;
  for (const w of String(text).toLowerCase().split(/[^a-z]+/)) {
    if (!w) continue;
    run = BIP39_EN.has(w) ? run + 1 : 0;
    if (run >= 12) return true;
  }
  return false;
}

/** A card number (check digit), an IBAN (check digits), a recovery phrase, an API key of a known make. */
export function hasSecret(text) {
  const t = String(text || "");
  return hasPhrase(t) || KEY.test(t) || hasCard(t) || hasIban(t);
}

/** An email address or a phone number. */
export function hasContact(text) {
  const t = plain(text);
  return EMAIL.test(t) || PHONE.test(t);
}

/**
 * Why a fact is not kept in a Space, or "" when it may be: "secret" (anywhere),
 * "identity" (Confidential keeps what is confidential, not who it is about).
 */
export function notKept(text, spaceId) {
  if (hasSecret(text)) return "secret";
  if (spaceId === CONFIDENTIAL && hasContact(text)) return "identity";
  return "";
}

/**
 * The index sent with a question.
 * @param {Array} files  the files the chat may read (`filesFor`)
 */
export function buildIndex(files) {
  return (files || [])
    .filter((f) => !f.neverSend && (f.lines || []).some((l) => !l.neverSend))
    .slice(0, MAX_INDEX)
    .map((f) => ({ id: f.id, title: (f.title || "").slice(0, 80), description: (f.description || "").slice(0, 240) }));
}

/**
 * What goes back for `read_memory(fileId)`: one fact per line. A file that is not among
 * those the chat may read, or must never be sent, answers that it is not available — the
 * model is not told why.
 * @returns {{content:string, title:string, space:string, found:boolean}}
 */
export function toolResult(files, fileId) {
  const f = (files || []).find((x) => x.id === fileId);
  if (!f || f.neverSend) return { content: "This file is not available.", title: f ? f.title : "", space: f ? f.space || "" : "", found: false };
  const lines = (f.lines || []).filter((l) => !l.neverSend && l.text).map((l) => "- " + l.text);
  let out = lines.join("\n");
  while (out && bytes(out) > MAX_RESULT_BYTES) {
    lines.pop();
    out = lines.join("\n") + "\n- (more facts left out)";
  }
  return { content: out || "This file is empty.", title: f.title, space: f.space || "", found: true };
}

/**
 * The turns not yet looked at for memory: everything after `session.palaceAt` (an index
 * into the messages). Only questions and answers count.
 */
export function pendingTurns(session) {
  const msgs = (session && session.messages) || [];
  const from = Math.max(0, Number(session && session.palaceAt) || 0);
  return msgs.slice(from).filter((m) => (m.role === "you" || m.role === "ai") && (m.text || "").trim() && !m.streaming);
}

/**
 * The turns of a chat to look at now, for ONE provider: the first run of pending
 * exchanges that the same provider answered — a question belongs to whoever answered it.
 * A chat whose model changed on the way is looked at in parts, each by the provider that
 * saw it; an exchange nobody known answered is passed over (`turns` empty, `upto` behind
 * it). Of a very long run, as much as fits one request, the rest the next time. `upto`
 * is where the chat has been looked at after this (an index into its messages).
 * @param {(m:object)=>string} vendorOf  the provider of an answer ("" when unknown)
 */
export function batchOf(session, maxChars = BATCH_CHARS, vendorOf = () => "any") {
  const msgs = (session && session.messages) || [];
  const all = pendingTurns(session);
  // Exchanges: the questions up to an answer, and that answer.
  const runs = [];
  let open = [];
  for (const m of all) {
    open.push(m);
    if (m.role === "ai") { runs.push({ turns: open, vendor: vendorOf(m) || "" }); open = []; }
  }
  const after = (m) => msgs.indexOf(m) + 1;
  if (!runs.length) return { turns: [], upto: Math.max(0, Number(session && session.palaceAt) || 0), size: 0, vendor: "" };
  const vendor = runs[0].vendor;
  if (!vendor) { const t = runs[0].turns; return { turns: [], upto: after(t[t.length - 1]), size: 0, vendor: "" }; }
  const turns = [];
  let size = 0, last = null;
  for (const r of runs) {
    if (r.vendor !== vendor) break;
    const n = r.turns.reduce((k, m) => k + (m.text || "").length, 0);
    if (turns.length && size + n > maxChars) break;
    turns.push(...r.turns); size += n; last = r.turns[r.turns.length - 1];
  }
  // Everything pending went in (a last question without an answer waits for its answer).
  const whole = turns.length === all.length - open.length && !open.length;
  return { turns, upto: whole ? msgs.length : after(last), size, vendor };
}

/** Worth a request: at least two new turns, at least one of them yours. */
export function worthExtracting(turns) {
  return turns.length >= 2 && turns.some((m) => m.role === "you" && (m.text || "").trim().length > 0);
}

const RULES = `You maintain the user's Memory Palace: short, durable facts about the user, filed by topic.
Read the conversation and decide what to remember. Rules:
- Only durable facts about the user: name, age, where they live, family, role and work, what they own or use (a car, a phone), preferences, ongoing projects, people and things that keep mattering. Every such fact the user states is worth keeping. No one-off details, no tasks, no small talk, nothing about the assistant.
- Only what the user said or clearly confirmed. Never infer or guess.
- Keep EVERY durable fact of a message: a sentence that holds several ("I grow tomatoes and play football in a club") gives several facts, each on its own.
- One fact per line, short, in the third person ("Prefers short answers"). Write in the language the user writes in.
- File each fact under an existing file id from the index when one fits. Each fact goes into exactly one file, never two.
- Files are small, one topic each, so that a question reads only what it needs: "Home" (where they live), "Family", "Car", "Work", "Health" (only what the user volunteers), "Answer style" (how they like answers), and one per hobby, interest or project ("Aquariums", "Plant breeding", "House renovation"). A weather question should need only "Home"; never put unrelated facts together in one file.
- A new file has no id yet: give "newFileTitleEnglish" on EVERY fact that goes into it, also the second and third. Never invent a "fileId".
- A new file needs a title (one or two words) and a short description of what it holds, both in English, whatever language the facts are in.
- NEVER keep a secret, whatever the user says about it: a password or PIN, a card number, a bank account number or IBAN, a recovery phrase or seed words, an API key or access token. Leave it out and add {"op":"skip","reason":"secret"} instead.
- If the user corrects or withdraws a fact, use "update" (with "old": the old fact's words and "text": the new one) or "delete" (with "old").
- If there is nothing worth remembering, return [].
Answer with JSON only, no prose and no code fences: an array of
{"op":"add","fileId":"…","text":"…"} | {"op":"add","newFileTitleEnglish":"…","newFileDescriptionEnglish":"…","text":"…"} |
{"op":"update","fileId":"…","old":"…","text":"…"} | {"op":"delete","fileId":"…","old":"…"} |
{"op":"rename","fileId":"…","titleEnglish":"…","descriptionEnglish":"…"} — only for an existing file whose title or description is not in English, or no longer says what the file holds — |
{"op":"skip","reason":"secret"} | {"op":"skip","reason":"identity"} — one for each thing you left out because a rule says it is never kept.
File titles and descriptions are ALWAYS English ("Gardening", not "Gärtnern"), even when the user writes German; only "text" keeps the user's language.`;

const CONFIDENTIAL_RULES = `This is the user's CONFIDENTIAL space: it keeps what is sensitive (health, money, work, legal matters), and never who the user is.
- Do NOT keep the user's name, the names of people close to them, a street address, a date of birth, an email address or a phone number. Leave it out and add {"op":"skip","reason":"identity"} instead.
- A city or region, an employer, an age or a year of birth are fine.
- "About me", "Home" and "Family" are not files of this space; file by the sensitive topic ("Health", "Finances", "Employer", "Legal").`;

/**
 * The request that asks a model for new facts: the rules, the index of the Space (what is
 * kept goes into that Space and no other), the new turns — of one chat, or of several
 * chats of the same Space left behind (an array of arrays), in one request.
 * @param {Array} turns  `[{role,text}]`, or `[[{role,text}], …]` for several chats
 * @param {string} [spaceId]  General or Confidential
 */
export function extractionMessages(turns, index, spaceId = GENERAL) {
  const chats = Array.isArray(turns[0]) ? turns : [turns];
  const say = (list) => list.map((m) => (m.role === "you" ? "User: " : "Assistant: ") + m.text.trim()).join("\n\n");
  const conv = chats.length === 1 ? `Conversation:\n${say(chats[0])}`
    : "Separate conversations of the same user:\n\n" + chats.map((c, i) => `Conversation ${i + 1}:\n${say(c)}`).join("\n\n---\n\n");
  const idx = index.length ? index.map((e) => `- ${e.id}: ${e.title}${e.description ? " — " + e.description : ""}`).join("\n") : "(empty)";
  const where = spaceId === CONFIDENTIAL ? CONFIDENTIAL_RULES + "\n\n" : "";
  return [
    { role: "system", content: RULES },
    { role: "user", content: `${where}Memory Palace index:\n${idx}\n\n${conv}\n\nReturn the JSON array now.` },
  ];
}

const norm = (s) => String(s || "").toLowerCase().replace(/\s+/g, " ").replace(/[.!;,]+$/, "").trim();

/** Words that say nothing about the fact itself ("Der Nutzer fährt …", "The user drives …"). */
const FILLER = new Set(["der", "die", "das", "nutzer", "nutzerin", "user", "the", "is", "ist", "a", "an", "ein", "eine", "einen"]);

function words(s) {
  return new Set(norm(s).split(/[^\p{L}\p{N}\[\]_]+/u).filter((w) => w.length > 1));
}

/** The line of a file that best matches `old` (same words, or most of them). */
export function findLine(file, old) {
  if (!file || !old) return null;
  const want = norm(old);
  const lines = (file.lines || []).filter((l) => !l.deleted);
  const exact = lines.find((l) => norm(l.text) === want);
  if (exact) return exact;
  const w = words(old);
  let best = null, score = 0;
  for (const l of lines) {
    const lw = words(l.text);
    const common = [...w].filter((x) => lw.has(x)).length;
    const s = common / Math.max(w.size, lw.size, 1);
    if (s > score) { best = l; score = s; }
  }
  return score >= 0.6 ? best : null;
}

/**
 * The model's answer → changes the Rust side applies (`palace_apply`) to the chat's
 * Space, and why anything was not kept. Anything that is not well-formed, or names a file
 * that Space does not have, is left out. A fact the model wanted kept against the rules —
 * a secret anywhere, a contact detail in Confidential — is dropped here and counted.
 * @param {{id?:string, files:Array}} palace  the Space
 * @returns {{ops:Array, skipped:Array<"secret"|"identity">}}  each reason once
 */
export function parseExtraction(text, palace) {
  const none = { ops: [], skipped: [] };
  let raw = String(text || "").trim();
  const fence = /```(?:json)?\s*([\s\S]*?)```/i.exec(raw);
  if (fence) raw = fence[1].trim();
  const a = raw.indexOf("["), b = raw.lastIndexOf("]");
  if (a < 0 || b <= a) return none;
  let arr;
  try { arr = JSON.parse(raw.slice(a, b + 1)); } catch (_) { return none; }
  if (!Array.isArray(arr)) return none;
  const skipped = new Set();
  const alias = new Map();
  let lastNew = "";
  const files = (palace && palace.files) || [];
  const ops = [];
  // Every fact already kept, anywhere, and those added in this answer: a new one whose
  // words one of them already holds is the same fact again, often in another file
  // ("Fährt einen Porsche 911" beside "Der Nutzer fährt einen Porsche 911").
  const known = files.flatMap((f) => (f.lines || []).filter((l) => !l.deleted).map((l) => words(l.text)));
  const isKnown = (t) => {
    const w = [...words(t)].filter((x) => !FILLER.has(x));
    return w.length > 0 && known.some((k) => w.every((x) => k.has(x)));
  };
  for (const o of arr.slice(0, 40)) {
    if (!o || typeof o !== "object") continue;
    if (o.op === "skip") { if (o.reason === "secret" || o.reason === "identity") skipped.add(o.reason); continue; }
    const text = typeof o.text === "string" ? o.text.trim().slice(0, 500) : "";
    let file = files.find((f) => f.id === o.fileId);
    // A fact for a file made a line earlier often comes with an id the model made up, or
    // with the title where the id belongs — and was lost for it (2026-11-25: of two
    // hobbies in one message only the first was kept). The title is found again: the
    // one this answer gave beside that id, the "id" itself when it reads like a title,
    // or the last file this answer made.
    let newTitle = String(o.newFileTitleEnglish || o.newFileTitle || "").trim();
    if (o.op === "add" && !file) {
      const given = typeof o.fileId === "string" ? o.fileId.trim() : "";
      if (newTitle && given) alias.set(given, newTitle);
      if (!newTitle && given) {
        const byTitle = files.find((f) => norm(f.title) === norm(given));
        if (byTitle) file = byTitle;
        else newTitle = alias.get(given) || (/^f_[0-9a-f]{6,}$/i.test(given) ? "" : given) || lastNew;
      }
      if (!newTitle && !given) newTitle = lastNew;
      if (newTitle) lastNew = newTitle;
    }
    // A fact's words — and a topic's title and description, which go out with every
    // later question — are held to what is never kept.
    const named = [newTitle, o.newFileDescriptionEnglish, o.newFileDescription, o.titleEnglish, o.title, o.descriptionEnglish, o.description].filter((x) => typeof x === "string" && x).join(" \n ");
    const sid = palace && palace.id;
    const why = (text && (o.op === "add" || o.op === "update") ? notKept(text, sid) : "") || (named && (o.op === "add" || o.op === "rename") ? notKept(named, sid) : "");
    if (why) { skipped.add(why); continue; }
    if (o.op === "add" && text && isKnown(text)) continue;
    if (o.op === "add" && text) known.push(words(text));
    if (o.op === "add" && text) {
      if (file) ops.push({ op: "add", fileId: file.id, text });
      else {
        // The English field first; the plain name is still read, from older prompts.
        const title = newTitle;
        const description = String(o.newFileDescriptionEnglish || o.newFileDescription || "");
        if (title) ops.push({ op: "add", newFileTitle: title.slice(0, 80), newFileDescription: description.slice(0, 240), text });
      }
    } else if (o.op === "rename" && file && String(o.titleEnglish || o.title || "").trim()) {
      const title = String(o.titleEnglish || o.title).trim().slice(0, 80);
      const d = String(o.descriptionEnglish || o.description || "").trim();
      const description = d ? d.slice(0, 240) : file.description || "";
      if (title !== file.title || description !== (file.description || "")) ops.push({ op: "file.update", fileId: file.id, title, description });
    } else if ((o.op === "update" || o.op === "delete") && file) {
      const line = findLine(file, o.old || o.text);
      if (!line) continue;
      if (o.op === "update" && text) ops.push({ op: "update", fileId: file.id, lineId: line.id, text });
      if (o.op === "delete") ops.push({ op: "delete", fileId: file.id, lineId: line.id });
    }
  }
  return { ops, skipped: [...skipped] };
}

/** What `palace_apply` reported, grouped by file title for the sheet. */
export function groupDiff(applied) {
  const groups = new Map();
  for (const c of applied || []) {
    if (!["add", "update", "delete"].includes(c.op)) continue;
    const k = c.fileTitle || "—";
    if (!groups.has(k)) groups.set(k, []);
    groups.get(k).push(c);
  }
  return [...groups.entries()].map(([title, changes]) => ({ title, changes }));
}

/** The changes that undo `applied` (in reverse order). An undone add is a deletion, an
 * undone deletion comes back as a new line, an undone edit puts the old words back. */
export function inverseOps(applied) {
  const out = [];
  for (const c of [...(applied || [])].reverse()) {
    if (c.op === "add") out.push({ op: "delete", fileId: c.fileId, lineId: c.lineId });
    else if (c.op === "delete" && c.before) out.push({ op: "restore", fileId: c.fileId, text: c.before, neverSend: !!c.neverSend });
    else if (c.op === "update" && c.before) out.push({ op: "update", fileId: c.fileId, lineId: c.lineId, text: c.before });
  }
  return out;
}

/** "2 min ago" for the palace screen's header. */
export function ago(ms, now = Date.now(), never = "never") {
  if (!ms) return never;
  const s = Math.max(0, Math.round((now - ms) / 1000));
  if (s < 60) return s + " s";
  if (s < 3600) return Math.round(s / 60) + " min";
  if (s < 86400) return Math.round(s / 3600) + " h";
  return Math.round(s / 86400) + " d";
}
