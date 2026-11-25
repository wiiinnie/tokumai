# What we can see, and what we cannot

Notes for the privacy policy and terms, written before a lawyer sees them. Everything here
is meant to be said out loud in the published text: a promise that turns out to have had an
exception is worse than a narrower promise kept.

The rule we hold ourselves to: **say what we can see, not what we intend to do with it.**
"We do not log" is a statement about our conduct. "We cannot read it" is a statement about
the system, and only the second is worth anything to somebody who does not know us.

## Who sees what

| Who | What they see |
| --- | --- |
| The person's ISP | A connection to one Nym gateway, in constant cover traffic. Not that tokumai exists. |
| Their entry gateway | A client sending Sphinx packets. Never one of ours, by rule (`client::gateways`). |
| Mix nodes | Packets, one hop's worth of routing. |
| Our own gateways (the enclave's front doors) | Timing and volume of what arrives. No sender, no content. |
| Our host, and whoever holds it (including AWS) | Ciphertext in and out, and the fact that a model provider was called — with the size of the answer, which says whether it was a picture. Not the question, not the account, not the balance. |
| The enclave | Everything, for as long as it takes to answer: the question, the account, the balance. It keeps the question nowhere. |
| The model provider | The question and the answer, from our egress, with a per-account-per-day safety identifier and no user identity. |
| Stripe / Apple | Who paid, when, and how much. Never what was asked. |
| The Memory Palace's store (in the enclave) | A namespace no account names, blobs under HMAC names, ciphertext, sizes, and when they were written. Not who, not what. Its requests come under throwaway keys over a mixnet client of their own (`docs/memory-palace.md`). |
| Apple's / Google's speech recogniser | Nothing. A spoken question is transcribed on the phone (iOS: `requiresOnDeviceRecognition`; Android 12+: the on-device recogniser), and only the text goes on, as if typed. Where the phone has no on-device model, the microphone is not offered. The audio is never stored. |

## What we must disclose, because it is true

1. **The model provider reads the questions.** Frontier models are not ours to run. Google
   and OpenAI see what is asked, without a name attached, and OpenAI also sees everything
   through the moderation check that runs before each answer.
2. **The first question after a first purchase can be linked to the payer.** We hold the
   merchant records — who paid, and when — and our host sees when a call to a provider goes
   out. While the service is small, those two facts join up: we would learn that a named
   person asked *something* at a given moment, and whether it was a picture. Not what they
   asked. This is the sharpest edge in the system and it dulls as more people use it; the
   mitigation (cover from other users' traffic, and a decoy when there is none) is described
   in the pitch notes.
3. **A payment is linked to an account inside the enclave.** It has to be, to grant the
   allowance. We cannot read it; a compelled or subverted enclave could. The first version
   of this product used blind ecash so the link could not exist at all — that was given up
   for a balance that does not expire, and it is a real trade.
4. **The root of trust is Amazon.** The proof that the published code is what runs ends at
   an AWS certificate, and the secrets are released by AWS KMS. A compelled or compromised
   AWS breaks the guarantee, and no check in the app would notice.

   Said plainly, because it is the question a careful reader asks (and we asked ourselves
   on 2026-10-06): did the enclave only move the trust from us to Amazon? Not quite, and
   the difference is worth stating. The first server had every question in the clear, by
   default, with no effort and no trace — as did its hoster and anyone who broke in.
   Amazon holds ciphertext and encrypted memory; to read a question it would have to
   subvert KMS or the attestation for one customer, deliberately, which is a different
   kind of act from "it was there anyway". There is no architecture without a root of
   trust while the model providers see the question regardless: every enclave has a
   maker behind it. What would take Amazon out of the position alone is a second,
   independent key holder, so that compulsion needs two parties — on the list, not built.
   The wording that holds: not "nobody can", but "we cannot, and whoever could would
   have to force Amazon".
5. **A seized book says when each account spent, and how much.** Not what was asked — the
   enclave keeps no question anywhere. But the book is a snapshot plus an append-only
   journal of single changes, the host may keep every record it was handed, and the same key
   opens an old one. An amount says whether it was a picture, and a timestamp lines up with
   a model provider's own logs. Who can have that key released: one named identity of ours
   can, by naming an image in the KMS key policy, with a second factor and a mail to us
   for every such change — which is the honest answer to "who could compel this", because
   it makes us the short path, not AWS. The key itself exists only inside KMS and attested
   enclaves: it is made there, and nobody at tokumai has ever seen it (since 2026-10-05;
   before that the operator typed it in, which would have made this paragraph untrue).
   (A journal that old keys cannot open is on the list to close before launch.)
6. **The book can be rewound by whoever holds the machine.** Balances live in a sealed file
   on the host; an older copy could be put back. Spent credit would return. Nothing inside
   the enclave survives a restart to notice. (On the list to close before launch.)
7. **Recovery phrase, not account.** There is no email, no password and no way for us to
   help: a lost phrase is a lost balance, and we must say so in plain words rather than in a
   clause.

4. **With the Memory Palace on, pseudonyms live on our side, and the provider can
   recognise a person by what they told it.** Each of the palace's two Spaces (General,
   Confidential) is a long-lived namespace: its sync times and sizes form a pattern,
   even though nothing ties it to an account, a payment or another Space, and its content
   is unreadable to us. When the model reads a memory file, the provider sees facts about
   the person, as the person said them, and can recognise them across the chats of that
   Space by that content; General and Confidential never read each other. Opt-in, with this said at the moment of choice; "this device only" and chats
   without memory avoid it. Threat model in
   `docs/memory-palace.md`.

## What the published text must not claim

- Not "anonymous" without saying to whom. Anonymous to us and to the network; not to the
  model provider, and not to the payment provider.
- Not "we don't log" as the main promise. The main promise is that the interesting parts
  are in a machine we cannot look inside, and that the app checks which code it runs before
  sending anything.
- Not "zero knowledge" or "end-to-end encrypted" for the chat itself. The enclave decrypts
  the question — that is the whole point of attesting it.
- No claim about traffic analysis. The mixnet raises its cost; the enclave does nothing for
  it at all.
- Not "nobody can read it". We cannot; Amazon could, by a deliberate act against one
  customer (item 4). The honest sentence names both.

## Questions for the lawyer

The first one decides a design, not only a sentence.

1. **May we keep no connection logs at all?** Our host carries every call the enclave makes
   to a model provider. A log of when each one went out is the other half of a join between
   a named customer (whose payment we must record) and a question. We would rather keep
   **nothing per call**: counts per destination per hour, no timestamps, no order. Built
   that way already — the proxy counts by the hour, and a line per tunnel needs an explicit
   switch that only the development machine sets.
   - Is there any retention duty that touches this for us? We are not a telecommunications
     provider and we carry no third-party traffic; our reading is that §176 TKG and the
     data-retention rules do not apply, and that GDPR's minimisation principle points the
     same way we want to go.
   - Does keeping nothing weaken us anywhere else — abuse complaints, a provider's terms, a
     payment dispute, an investigation where we would be expected to help?
   - If a duty does exist, what is the shortest lawful window, and may it be counts rather
     than lines?
2. **What must we keep, and for how long?** Payment records for tax (§147 AO), the consent
   version a plan was taken out under, the cancellation trail (§312k BGB). None of those
   touch usage — we want that separation stated in the published text.
3. **May the privacy policy say what we cannot do, rather than what we will not do?** The
   claims are about the system ("the operator cannot read the questions; the app verifies
   which code is running"), and we want to be sure that promising a property is safe when
   the property has the limits listed above.
4. **The residual in item 2 of the disclosure list** — while the service is small, a
   payment and a first question can be joined by timing. Must that be disclosed explicitly,
   and in what words?
5. **Anonymous payment rails are out** on your earlier advice. Does that also rule out
   prepaid codes sold through a third party, where we never see the buyer?

## Housekeeping that the text has to match

- Every model provider has to appear in the published text **before** it serves a single
  request. (Rule carried over from the first version, where it was broken once.)
- Egress logs: the production host keeps **no per-call record** — counts per destination per
  hour, nothing that pairs a call with a moment. A line per tunnel exists for chasing a
  fault and is switched on explicitly (`LINES=1 probe.sh deploy`), which the script allows
  only for a sandbox image. (Until 2026-10-06 the unit set it always — audit H5; the
  rotated logs on the host from before are to be deleted with the next deploy.) Pending
  question 1 to the lawyer.
- The pricing table is compiled into the enclave image and therefore attested: we cannot
  reprice a question after the fact, and the text may say so.
- A plan runs in months counted from the day it was bought, on both rails, and the text
  should say that rather than name a billing date. **One shared billing boundary was
  considered as a privacy measure on 2026-09-24 and rejected**: it moves only the
  renewals, and a renewal is not what a payment record points at — the first purchase is,
  and that happens whenever it happens. The reasoning is in docs/enclave-phase0.md, under
  "Before launch".
