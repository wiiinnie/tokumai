# Architecture

Decided on 2026-09-22. The full reasoning, with diagrams and the variants that were weighed,
is the page "Der Enclave-Kern" (kept privately by the operator). This is the summary the code
follows.

## The promise, and what enforces it

| Who | sees the question | knows who asked |
|---|---|---|
| network, ISP | no | no (mixnet) |
| the operator (us) | no (enclave) | no (enclave) |
| the model provider | yes | no (our key) |
| Stripe / Apple | no | who pays, not what they ask |

## The path of a question

1. The app attests the enclave. It sends a fresh nonce; the enclave answers with its keys
   and a platform proof over `binding(identity, kx, address, nonce)`. The app accepts only a
   published measurement, and only if `address` is the Nym address it sent the question to.
2. The app signs the request with the account key over
   `nonce:ts:<enclave identity>:<sha256 body>` and seals it to the enclave's X25519 key.
3. The enclave opens it, checks the signature, the clock and the nonce, **holds** the worst
   case on the account, asks the provider, and **settles** at what the answer cost.
4. The answer goes back sealed to that request. If it is lost, the app sends the same
   bytes again: same answer, charged once.

## Money

- **No coins, no money on the device.** The balance is on the account, in the enclave, and
  recoverable from the phrase.
- **Two pockets.** The plan's allowance for its current period (set, never added, and
  gone when the period ends) is spent first. Then prepaid lots, soonest-expiring first, each
  valid three years from purchase.
- Plans run in their own months from the day of purchase, on Stripe and the App Store
  alike (`core::subscription`).
- **Plans are checked from inside.** The enclave itself asks Stripe and Apple about each
  plan about every six hours: a renewal extends it, a full refund or chargeback ends it at
  once (and a chargeback also stops the card subscription). Which account a Stripe
  subscription or App Store transaction belongs to is stored only under a keyed hash
  (`enclave::subscriptions`).

## The transport

The enclave runs its own Nym client (`server::mix`); the host relays Sphinx packets to a
gateway and sees nothing else. Its address is part of every attestation, so an operator
who put a client of their own in front, to watch when requests come and go, is caught by
the app. The app uses a fresh, ephemeral Nym client per start.

Timing is protected at the user's end, not at ours. Whoever runs the host sees when the
enclave answers and roughly how much — with or without padding, and in its calls to the
providers as well. To tell who asked they also need the user's end:

- sending: the app's cover traffic (the SDK's Poisson stream) hides when a question goes;
- receiving: an answer reaches the user's entry gateway as a burst, so **the app must use
  an entry gateway not run by us** (a requirement for the app, audit A1 of the first
  server).

So the server sends unpadded, and the calls to the providers are not disguised: neither
would add protection for the user.

Messages travel as frames (`enclave::frames`): up to 64 KB whole, bigger ones in
acknowledged parts, and big replies (pictures) kept in the enclave and fetched chunk by
chunk. Every frame is retryable, and a question still being answered is never answered
twice.

The Nym identity keys lie nowhere in the clear: the enclave's clients make them, and the
host keeps them sealed under the data key (`doors.sealed`), like the ledger. The data key
itself is made by KMS for an attested enclave and is never seen outside one (2026-10-05).

## What the operator can still do

- Run, stop and update the machine. An update only counts once its measurement is
  published, and the app accepts it only then.
- See totals: revenue, cost, per day and per model.
- Answer support for one account, only with that account's own signed permission (to
  come).
- See the provider-bound traffic leave: that a request went out, when, and how large. The
  one signal left, weak, and it fades with every other user.

## The Memory Palace

Memory across chats and devices, end-to-end encrypted under keys from the phrase and
unlinkable to the account: opaque blobs in the enclave's book, read by the model one file at
a time through `read_memory`, the device's copy first. It is made of two Spaces — General
for everything, Confidential for what must stay apart — each a namespace of its own under
keys of its own; a chat is in one of them and reads that one only. `docs/memory-palace.md`.
