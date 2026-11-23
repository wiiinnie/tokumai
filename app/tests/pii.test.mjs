// node --test app/tests — the on-device personal-information check.
import { test } from "node:test";
import assert from "node:assert/strict";
import { detectPII, redact, deanonymize, anonymizeKnown, placeholderFor, anonymizeAll } from "../public/pii.js";

const kinds = (t, o) => detectPII(t, o).map((f) => [f.kind, f.value]);

test("an employer, a company or a brand is not personal by itself", () => {
  assert.deepEqual(kinds("Ich arbeite bei der Telekom als Entwickler."), []);
  assert.deepEqual(kinds("We met at Google last year"), []);
  assert.deepEqual(kinds("Ich fahre einen BMW 3er und lebe in Barcelona"), []);
});

test("names after a phrase that introduces them, in six languages", () => {
  assert.deepEqual(kinds("Mein Name ist Max Müller"), [["person", "Max Müller"]]);
  assert.deepEqual(kinds("Me llamo Carlos García"), [["person", "Carlos García"]]);
  assert.deepEqual(kinds("je m'appelle Claire Martin"), [["person", "Claire Martin"]]);
  assert.deepEqual(kinds("Mi chiamo Luca Rossi"), [["person", "Luca Rossi"]]);
  assert.deepEqual(kinds("ik heet Sanne Jansen"), [["person", "Sanne Jansen"]]);
});

test("national identity numbers, only where shape and check digit fit", () => {
  assert.deepEqual(kinds("SSN 123-45-6789"), [["id", "123-45-6789"]]);
  assert.ok(!kinds("SSN 000-45-6789").some(([k]) => k === "id"), "never issued");
  assert.deepEqual(kinds("NI number AB 12 34 56 C"), [["id", "AB 12 34 56 C"]]);
  assert.deepEqual(kinds("Sozialversicherungsnummer 65170839J003"), [["id", "65170839J003"]]);
  assert.deepEqual(kinds("Sozialversicherungsnummer 65170839J004"), [], "wrong check digit");
  assert.deepEqual(kinds("Meine Steuer-ID ist 86095742719"), [["id", "86095742719"]]);
  assert.deepEqual(kinds("Bestellnummer 86095742719"), [], "eleven digits without the word are an order number");
  assert.deepEqual(kinds("DNI 12345678Z"), [["id", "12345678Z"]]);
  assert.deepEqual(kinds("DNI 12345678A"), [], "wrong letter");
  assert.deepEqual(kinds("NIR 1 85 05 78 006 084 91"), [["id", "1 85 05 78 006 084 91"]]);
  assert.deepEqual(kinds("codice fiscale RSSMRA85T10A562S"), [["id", "RSSMRA85T10A562S"]]);
});

test("a recovery phrase of twelve or more BIP39 words", () => {
  const words = "abandon ability able about above absent absorb abstract absurd abuse access accident";
  assert.deepEqual(kinds("my words: " + words), [["phrase", words]]);
  assert.deepEqual(kinds("I think we should talk about this idea again and maybe also ask them what they want"), [], "ordinary English");
});

test("people, email, phone, IBAN, card, address and birth date", () => {
  assert.deepEqual(kinds("Meine Frau Anna hat Geburtstag"), [["person", "Anna"]]);
  assert.deepEqual(kinds("my boss is called Peter Smith"), [["person", "Peter Smith"]]);
  assert.deepEqual(kinds("write to max.muster@example.org please"), [["email", "max.muster@example.org"]]);
  assert.deepEqual(kinds("ruf an: +49 170 1234567"), [["phone", "+49 170 1234567"]]);
  assert.deepEqual(kinds("IBAN DE89 3704 0044 0532 0130 00"), [["iban", "DE89 3704 0044 0532 0130 00"]]);
  assert.deepEqual(kinds("card 4111 1111 1111 1111"), [["card", "4111 1111 1111 1111"]]);
  assert.deepEqual(kinds("Ich wohne in der Hauptstraße 5, 10115 Berlin"), [["address", "Hauptstraße 5, 10115"]]);
  assert.deepEqual(kinds("ich bin geboren am 12.03.1985"), [["birthdate", "12.03.1985"]]);
  assert.deepEqual(kinds("born on March 12, 1985"), [["birthdate", "March 12, 1985"]]);
});

test("ordinary text is left alone", () => {
  for (const t of [
    "Ich arbeite bei schönem Wetter lieber draußen",
    "I work at home on Fridays",
    "Meeting am 12.03.2026 um 14:00",
    "The answer is 4111 and 1111",
    "Order 1234567890 shipped",
    "Was ist die Hauptstadt von Frankreich?",
    "my friend is happy",
    "apple pie recipe",
  ]) assert.deepEqual(kinds(t), [], t);
});

test("a value the person never wants to be asked about again is not reported", () => {
  assert.deepEqual(kinds("Meine Frau Anna", { ignore: ["anna"] }), []);
});

test("placeholders are stable and the round trip puts the values back", () => {
  const mapping = [];
  const text = "Meine Frau Anna kommt mit, schreib Anna eine Mail an anna@example.org.";
  const r = anonymizeAll(text, mapping);
  assert.equal(r.text, "Meine Frau [PERSON_1] kommt mit, schreib [PERSON_1] eine Mail an [EMAIL_1].");
  assert.equal(r.added.length, 2);
  mapping.push(...r.added);
  // The model answers with the placeholders; the display puts the real words back.
  assert.equal(deanonymize("Grüße an [PERSON_1] ([EMAIL_1])", mapping), "Grüße an Anna (anna@example.org)");
  // Known values are replaced without asking again; new ones get the next number.
  assert.equal(anonymizeKnown("Anna zahlt", mapping), "[PERSON_1] zahlt");
  assert.equal(placeholderFor("Tom", "person", mapping).ph, "[PERSON_2]");
  // Placeholders made before (an employer, in an older palace) still read back.
  assert.equal(deanonymize("[EMPLOYER_1]", [{ ph: "[EMPLOYER_1]", value: "Telekom", kind: "employer" }]), "Telekom");
});

test("an address loses street, number and postcode, and keeps its city", () => {
  const out = (t) => redact(t, detectPII(t), []).text;
  assert.equal(out("Ich wohne in der Hauptstraße 5, 10115 Berlin"), "Ich wohne in der [ADDRESS_1] Berlin");
  assert.equal(out("I live at 221 Baker Street, London"), "I live at [ADDRESS_1], London");
  assert.equal(out("Vivo en Carrer de Mallorca 123, 08013 Barcelona"), "Vivo en [ADDRESS_1] Barcelona");
  assert.equal(out("J'habite 12 rue de la Paix, 75002 Paris"), "J'habite [ADDRESS_1] Paris");
  assert.equal(out("Abito in Via Roma 5, Milano"), "Abito in [ADDRESS_1], Milano");
  assert.equal(out("Woon op Keizersgracht 123, 1015 Amsterdam"), "Woon op [ADDRESS_1] Amsterdam");
  assert.deepEqual(kinds("Ich lebe in Barcelona"), [], "a city alone is not an address");
});
