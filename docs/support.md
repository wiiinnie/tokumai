# Support: reports from the app

Built 2026-11-26. A person writes a report in the app (Settings → Support), it travels
over the mixnet to the enclave, the operator reads and answers it in `tokumai-admin`, and
the person finds the answer in the app.

## What a report is

Nobody's. It is sent over a mixnet client of its own (not the route the questions are
on), in an envelope signed by a key made for that one request, and it is named by a
secret the device makes up and keeps (`app/src-tauri/src/support.rs`, in `support.json`
under the vault's key). The enclave keeps the thread under the hash of that secret
(`crates/enclave/src/support.rs`): whoever holds the secret reads the thread and writes
to it; nobody else can find it. No address, no device id.

An account is in a report only when the person ticked "Send my account ID" — and always
for the category Payment, which cannot be answered without it. The app then sends the
account's public key and its signature over the thread's id, so support never looks an
account up on a stranger's say-so. The operator's page shows it as "signed by it".

One screenshot at most, scaled down by the app until it fits 220 KB, its metadata removed
like every attachment's. Diagnostics (three lines: version, system, last error) when the
box is ticked; the sheet shows exactly what would be sent.

## The way back

Nothing is pushed and nothing is polled. The app asks the enclave about its reports when
the person opens the support sheet, and only then; the sheet says so before a report is
sent and again after. A regular look in the background would be a beat that tells one
device from another.

The reports of one device are asked for one after the other on one connection, so the
enclave could tell that they belong together by their timing. A device that sent one
report with its account and another without should be assumed linkable there.

## The operator

`tokumai-admin` → "Support · reports": the list (waiting ones first by colour), one
report with its messages, diagnostics, screenshot and account, an answer, "answer and
close", "close". Operations `admin.tickets`, `admin.ticket`, `admin.ticket.reply`,
`admin.ticket.close`, signed by the operator's account like every `admin.*`.

A report waiting for an answer is said to the host as a number in the enclave's pulse
line (`tickets N`, once a minute). The host sends it to CloudWatch as
`tokumai/TicketsWaiting`; the alarm `tokumai-ticket-waiting` mails the operator when it
rises above zero and again when it is back at zero (`deploy/aws/probe.sh alarm <email>`
sets both alarms). One mail for the first waiting report: a second one arriving while the
first still waits sends none. The number is all that leaves the enclave.

## Limits (`crates/enclave/src/policy.rs`)

4000 characters a message, 40 messages a thread, 30 new reports an hour and 2000 kept in
all (nobody is behind a report, so these are what keeps one sender from filling the
book), 100 MB of screenshots in all (past that a report is kept without its picture and
the operator's page says so). A closed report goes after 30 days, any report 180 days
after its last message. The app keeps its last 20.

## Not yet

A notice in the app that an answer is waiting (by design: see "The way back"). More than
one screenshot. Attachments in an answer.
