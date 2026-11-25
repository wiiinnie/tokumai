// node --test app/tests — the Memory Palace's interface-side logic.
import { test } from "node:test";
import assert from "node:assert/strict";
import { buildIndex, toolResult, pendingTurns, worthExtracting, extractionMessages, parseExtraction, inverseOps, groupDiff, findLine, MAX_RESULT_BYTES, GENERAL, CONFIDENTIAL, batchOf, spaceIdFor, filesFor, switchVerdict, hasSecret, hasContact } from "../public/palace.js";
import { _tables } from "../public/i18n.js";

const palace = {
  files: [
    { id: "f_work", title: "Work", description: "Job, role, team size", neverSend: false,
      lines: [{ id: "l_1", text: "Works at Telekom as head of a VFX studio" }, { id: "l_2", text: "Salary 90k", neverSend: true }] },
    { id: "f_health", title: "Health", description: "Private", neverSend: true, lines: [{ id: "l_3", text: "Allergic to nuts" }] },
    { id: "f_empty", title: "Empty", description: "", lines: [{ id: "l_4", text: "only private", neverSend: true }] },
  ],
};
// The two Spaces.
const spaces = {
  spaces: [
    { id: GENERAL, title: "General", strict: false, files: [{ id: "f_home", title: "Home", description: "Where the user lives", lines: [{ id: "g1", text: "Lives in Berlin" }] }] },
    { id: CONFIDENTIAL, title: "Confidential", strict: true, files: [{ id: "f_all", title: "Health", description: "", lines: [{ id: "a1", text: "Allergic to nuts" }] }] },
  ],
};

test("the index lists titles only, never a file marked never-send", () => {
  const ix = buildIndex(palace.files);
  assert.deepEqual(ix, [{ id: "f_work", title: "Work", description: "Job, role, team size" }]);
  assert.ok(!JSON.stringify(ix).includes("VFX"));
});

test("read_memory answers without never-send lines and within size", () => {
  const r = toolResult(palace.files, "f_work");
  assert.equal(r.content, "- Works at Telekom as head of a VFX studio");
  assert.ok(!r.content.includes("Salary"));
  assert.equal(toolResult(palace.files, "f_health").found, false);
  assert.equal(toolResult(palace.files, "f_nope").found, false);
  const big = [{ id: "f", title: "Big", lines: Array.from({ length: 2000 }, (_, i) => ({ id: "l" + i, text: "fact number " + i + " ".repeat(20) })) }];
  assert.ok(new TextEncoder().encode(toolResult(big, "f").content).length <= MAX_RESULT_BYTES + 40);
});

test("a chat is in General unless it says Confidential, and in none when memory is off for it", () => {
  assert.equal(spaceIdFor({}), GENERAL);
  assert.equal(spaceIdFor(null), GENERAL, "no chat yet: the next one starts in General");
  assert.equal(spaceIdFor({ space: CONFIDENTIAL }), CONFIDENTIAL);
  assert.equal(spaceIdFor({ space: "" }), "", "no memory");
  assert.equal(spaceIdFor({ incognito: true }), "", "a chat paused before there were Spaces");
  assert.equal(spaceIdFor({ space: "s_4f1" }), "", "a Space made by hand on the day there were such: no memory");
  assert.equal(spaceIdFor({ space: CONFIDENTIAL }, { on: false }), "");
});

test("a chat reads its own Space and nothing of the other", () => {
  const ids = (id) => filesFor(spaces, id).map((f) => f.id);
  assert.deepEqual(ids(GENERAL), ["f_home"]);
  assert.deepEqual(ids(CONFIDENTIAL), ["f_all"]);
  assert.deepEqual(ids(""), []);
  // What a chat cannot read, it cannot be handed by a call either.
  assert.equal(toolResult(filesFor(spaces, GENERAL), "f_all").found, false);
  assert.equal(toolResult(filesFor(spaces, CONFIDENTIAL), "f_home").found, false);
  const r = toolResult(filesFor(spaces, CONFIDENTIAL), "f_all");
  assert.deepEqual([r.found, r.space, r.title], [true, "Confidential", "Health"]);
  assert.ok(!JSON.stringify(buildIndex(filesFor(spaces, GENERAL))).includes("Health"));
});

test("a running chat never changes between General and Confidential", () => {
  assert.equal(switchVerdict(GENERAL, GENERAL), "same");
  assert.equal(switchVerdict(GENERAL, CONFIDENTIAL), "new");
  assert.equal(switchVerdict(CONFIDENTIAL, GENERAL), "new");
  assert.equal(switchVerdict("", CONFIDENTIAL), "ok");
  assert.equal(switchVerdict(CONFIDENTIAL, ""), "ok");
});

test("a secret is never kept, and Confidential does not keep who it is about", () => {
  // Shapes that can be checked: a card (check digit), an IBAN (check digits), a recovery
  // phrase, a key of a known make.
  assert.ok(hasSecret("Card 4111 1111 1111 1111 expires 12/27"));
  assert.ok(!hasSecret("Order number 4111 1111 1111 1112"), "no check digit, no card");
  assert.ok(hasSecret("IBAN DE89 3704 0044 0532 0130 00"));
  assert.ok(!hasSecret("IBAN DE89 3704 0044 0532 0130 01"));
  assert.ok(hasSecret("Seed: abandon ability able about above absent absorb abstract absurd abuse access accident"));
  assert.ok(!hasSecret("Likes to walk about the garden and able to cook"));
  assert.ok(hasSecret("OpenAI key sk-abcdefghijklmnopqrstuvwxyz012345"));
  assert.ok(hasContact("Mail is max@example.org") && hasContact("Reachable at +49 170 1234567"));
  assert.ok(!hasContact("Born in 1973, 182 cm, lives in 20095 Hamburg"));
  const space = (id) => ({ id, files: [{ id: "f", title: "X", lines: [{ id: "l1", text: "Old fact here" }] }] });
  const answer = JSON.stringify([
    { op: "add", fileId: "f", text: "Card number is 4111 1111 1111 1111" },
    { op: "add", fileId: "f", text: "Email is max@example.org" },
    { op: "update", fileId: "f", old: "Old fact here", text: "Phone +49 170 1234567" },
    { op: "add", fileId: "f", text: "Takes blood pressure medication" },
    { op: "skip", reason: "secret" }, { op: "skip", reason: "nonsense" },
  ]);
  const g = parseExtraction(answer, space(GENERAL));
  assert.deepEqual(g.ops.map((o) => o.text), ["Email is max@example.org", "Phone +49 170 1234567", "Takes blood pressure medication"], "General keeps contact details: the person's choice");
  assert.deepEqual(g.skipped, ["secret"]);
  const c = parseExtraction(answer, space(CONFIDENTIAL));
  assert.deepEqual(c.ops.map((o) => o.text), ["Takes blood pressure medication"]);
  assert.deepEqual(c.skipped.sort(), ["identity", "secret"]);
  // What the model itself left out is told too.
  assert.deepEqual(parseExtraction('[{"op":"skip","reason":"identity"}]', space(CONFIDENTIAL)), { ops: [], skipped: ["identity"] });
  // And the model is told the rules of the Space it writes to.
  const turns = [{ role: "you", text: "x" }, { role: "ai", text: "y" }];
  assert.ok(extractionMessages(turns, [], CONFIDENTIAL)[1].content.includes("CONFIDENTIAL space"));
  assert.ok(!extractionMessages(turns, [], GENERAL)[1].content.includes("CONFIDENTIAL"));
  assert.ok(extractionMessages(turns, [], GENERAL)[0].content.includes('"reason":"secret"'));
});

test("only new turns are extracted, in batches worth the call", () => {
  const s = { palaceAt: 2, messages: [
    { role: "you", text: "old" }, { role: "ai", text: "old answer" },
    { role: "you", text: "I moved to Hamburg", sent: "I moved to Hamburg" }, { role: "ai", text: "Nice!" },
  ] };
  const turns = pendingTurns(s);
  assert.equal(turns.length, 2);
  assert.ok(worthExtracting(turns));
  assert.ok(!worthExtracting(turns.slice(1)), "one turn is not enough");
  assert.ok(!worthExtracting([{ role: "ai", text: "a" }, { role: "ai", text: "b" }]), "no user content");
  const msgs = extractionMessages(turns, buildIndex(palace.files));
  assert.equal(msgs[0].role, "system");
  assert.ok(msgs[1].content.includes("- f_work: Work — Job, role, team size"));
  assert.ok(msgs[1].content.includes("User: I moved to Hamburg"));
});

test("the model's JSON becomes changes, and nonsense is dropped", () => {
  const { ops: out, skipped } = parseExtraction('```json\n[{"op":"add","fileId":"f_work","text":"Leads a team of 12"},' +
    '{"op":"add","newFileTitle":"Home","newFileDescription":"Where the user lives","text":"Lives in Hamburg"},' +
    '{"op":"update","fileId":"f_work","old":"works at telekom as head of a vfx studio","text":"Works at Telekom as CTO"},' +
    '{"op":"delete","fileId":"f_nope","old":"x"},{"op":"add","fileId":"f_work"},"junk"]\n```', palace);
  assert.deepEqual(out, [
    { op: "add", fileId: "f_work", text: "Leads a team of 12" },
    { op: "add", newFileTitle: "Home", newFileDescription: "Where the user lives", text: "Lives in Hamburg" },
    { op: "update", fileId: "f_work", lineId: "l_1", text: "Works at Telekom as CTO" },
  ]);
  assert.deepEqual(skipped, []);
  assert.deepEqual(parseExtraction("Nothing to remember.", palace).ops, []);
  assert.deepEqual(parseExtraction("[]", palace), { ops: [], skipped: [] });
  assert.equal(findLine(palace.files[0], "Works at Telekom as the head of a VFX studio").id, "l_1");
  assert.equal(findLine(palace.files[0], "Plays tennis"), null);
});

test("undo reverses each change", () => {
  const applied = [
    { op: "add", fileId: "f", fileTitle: "Work", lineId: "l_9", text: "x" },
    { op: "delete", fileId: "f", fileTitle: "Work", lineId: "l_1", before: "old fact" },
    { op: "update", fileId: "f", fileTitle: "Home", lineId: "l_2", text: "new", before: "old" },
  ];
  assert.deepEqual(inverseOps(applied), [
    { op: "update", fileId: "f", lineId: "l_2", text: "old" },
    { op: "restore", fileId: "f", text: "old fact", neverSend: false },
    { op: "delete", fileId: "f", lineId: "l_9" },
  ]);
  assert.deepEqual(groupDiff(applied).map((g) => [g.title, g.changes.length]), [["Work", 2], ["Home", 1]]);
});

test("German and English have the same palace strings", () => {
  assert.deepEqual(Object.keys(_tables.de).sort(), Object.keys(_tables.en).sort());
});

test("a fact already kept, in any file and in other words around it, is not added again", () => {
  const p = { files: [
    { id: "f_p", title: "Persönliches", lines: [{ id: "l1", text: "Der Nutzer fährt einen Porsche 911." }, { id: "l2", text: "Ist 53 Jahre alt." }] },
    { id: "f_i", title: "Interessen", lines: [] },
  ] };
  const ops = parseExtraction(JSON.stringify([
    { op: "add", fileId: "f_i", text: "Fährt einen Porsche 911." },
    { op: "add", fileId: "f_p", text: "Ist 54 Jahre alt." },
    { op: "add", fileId: "f_i", text: "Segelt gern." },
    { op: "add", fileId: "f_p", text: "Der Nutzer segelt gern." },
  ]), p).ops;
  assert.deepEqual(ops.map((o) => o.text), ["Ist 54 Jahre alt.", "Segelt gern."]);
});

test("a category named in another language is renamed, in English", () => {
  const p = { files: [{ id: "f_p", title: "Persönliches", description: "Persönliche Informationen", lines: [] }] };
  const ops = parseExtraction(JSON.stringify([
    { op: "rename", fileId: "f_p", titleEnglish: "About me", descriptionEnglish: "Name, age, family, home" },
    { op: "rename", fileId: "f_nope", title: "X" },
    { op: "rename", fileId: "f_p", title: "" },
  ]), p).ops;
  assert.deepEqual(ops, [{ op: "file.update", fileId: "f_p", title: "About me", description: "Name, age, family, home" }]);
});

test("a new file's English title is read from its English field", () => {
  const ops = parseExtraction(JSON.stringify([{ op: "add", newFileTitleEnglish: "Gardening", newFileDescriptionEnglish: "Plants and the garden", text: "Züchtet Tomaten." }]), { files: [] }).ops;
  assert.deepEqual(ops, [{ op: "add", newFileTitle: "Gardening", newFileDescription: "Plants and the garden", text: "Züchtet Tomaten." }]);
});

test("the second fact for a file made a line earlier is not lost", () => {
  const g = { id: GENERAL, files: [{ id: "f_0a1b2c3d", title: "Home", lines: [] }] };
  const texts = (answer) => parseExtraction(JSON.stringify(answer), g).ops.map((o) => [o.newFileTitle || o.fileId, o.text]);
  // The title where the id belongs.
  assert.deepEqual(texts([
    { op: "add", newFileTitleEnglish: "Hobbies", newFileDescriptionEnglish: "What the user does for fun", text: "Züchtet Tomaten" },
    { op: "add", fileId: "Hobbies", text: "Spielt Fußball im Verein" },
  ]), [["Hobbies", "Züchtet Tomaten"], ["Hobbies", "Spielt Fußball im Verein"]]);
  // An id the model made up, given beside the title first; and no file named at all.
  assert.deepEqual(texts([
    { op: "add", fileId: "f_new", newFileTitleEnglish: "Football", text: "Spielt im Verein" },
    { op: "add", fileId: "f_new", text: "Trainiert dienstags" },
    { op: "add", text: "Ist Torwart" },
  ]), [["Football", "Spielt im Verein"], ["Football", "Trainiert dienstags"], ["Football", "Ist Torwart"]]);
  // An existing file named by its title; a made-up id with nothing to go by is dropped.
  assert.deepEqual(texts([{ op: "add", fileId: "home", text: "Wohnt in Hamburg" }, ]), [["f_0a1b2c3d", "Wohnt in Hamburg"]]);
  assert.deepEqual(texts([{ op: "add", fileId: "f_deadbeef", text: "Hat einen Hund" }]), []);
});

test("chats left behind go into one request, and a very long chat in parts", () => {
  const a = [{ role: "you", text: "I moved to Hamburg" }, { role: "ai", text: "Nice" }];
  const b = [{ role: "you", text: "I play chess" }, { role: "ai", text: "Good game" }];
  const one = extractionMessages(a, [])[1].content;
  assert.ok(one.includes("Conversation:\nUser: I moved to Hamburg") && !one.includes("Conversation 1"));
  const two = extractionMessages([a, b], [])[1].content;
  assert.ok(two.includes("Conversation 1:\nUser: I moved to Hamburg") && two.includes("Conversation 2:\nUser: I play chess"));
  // All of a chat when it fits; of a very long one, whole exchanges up to the size.
  const long = { palaceAt: 1, messages: [{ role: "ai", text: "old" }, ...Array.from({ length: 6 }, (_, i) => ({ role: i % 2 ? "ai" : "you", text: "x".repeat(100) }))] };
  assert.deepEqual([batchOf(long).turns.length, batchOf(long).upto], [6, 7]);
  const part = batchOf(long, 350);
  assert.deepEqual([part.turns.length, part.upto], [2, 3], "ends on an answer, and says where it stopped");
  long.palaceAt = part.upto;
  assert.equal(batchOf(long, 350).turns[0], long.messages[3]);
  assert.equal(batchOf({ messages: [] }).turns.length, 0);
});
