---
cairn: log
change: a-gmail-send-reads-its-exchange
landed: 2026-12-07
---

# A Gmail send reads its exchange

A Gmail `messages.send` is judged as a Graph `sendMail` is: `GmailClient::send_raw` answers a `SendRawFailure` whose `unanswered` is read off the HTTP host's exchange record (the request went whole, no answer read whole), and `gmail_verdict` takes it. A send whose write failed on a reused connection, which never went out whole, now stays pending and goes again at the next run, where 1.0.0 and coroutine-v2 parked it unconfirmed. A send that went whole and lost its answer stays unconfirmed, never sent again.

Owner rulings of 2026-12-07 on coroutine-v2's open questions, recorded in the change's proposal: deadlines kept, no resend of a lost DAV write, 1.1.0, no binary oracle for the REST connectors, Google on io-google later, sources-register-through-io-pimdir landed on `coroutine-v2`, no Fastmail live job.

Verified: the new client tests fail under the two mutations of the exchange reading (lane q8-mut); clippy over the 13 CI sets, `cargo test --all-features`, `cargo deny`, the oracle's eleven scenarios against bin/neverest-master.

## Capabilities moved

- [sync](../spec/sync.md): *A send that may have been delivered is never sent again*, the Gmail clause read as Graph's.
