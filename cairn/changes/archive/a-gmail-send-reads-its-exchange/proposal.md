---
cairn: change
id: a-gmail-send-reads-its-exchange
status: landed
created: 2026-12-07
---

# A Gmail send reads its exchange

## Why

Question 8 of coroutine-v2: `gmail_verdict` (src/sync/submit.rs) read no exchange record, so a Gmail send whose write failed on a reused connection, which never went out whole, was parked unconfirmed (no duplicate, but a manual unpark), where a Graph send in the same case stays pending. The owner ruled on 2026-12-07 to align Gmail on Graph.

## What

- `GmailClient::send_raw` answers a `SendRawFailure` (the client error and `unanswered`), read off the HTTP host's exchange record as `GraphClient::send_mime` does: a request that went whole and read no answer whole may have been taken; any other failure with no status was not.
- `gmail_verdict` takes the failure: a status is the verdict, else `unanswered` decides.
- Spec: *A send that may have been delivered is never sent again*, its Gmail clause read as Graph's.

## Owner rulings of 2026-12-07 on coroutine-v2's open questions

"Oui à tout" to the recommendations: (1) connect and write deadlines of one minute kept; (2) a DAV write lost on a reused connection is not sent again, as io-http; (3) the next release is 1.1.0, the proxy refusals as security fixes; (4) no binary oracle for the four REST connectors; (5) the Google connectors follow io-google later; (6) sources-register-through-io-pimdir lands on coroutine-v2 (its own change); (7) no Fastmail live job, the containers covering IMAP, CardDAV and CalDAV; (8) this change.
