---
cairn: log
change: coroutine-v2
landed: 2026-12-07
---

# Neverest on coroutine-v2

Neverest is an io-free host: every coroutine of io-imap, io-smtp, io-webdav, io-msgraph, io-gmail, io-gcal and io-gpeople runs on a host of its own over pimalaya-stream's `NetHost` and, for HTTP, io-http's `HttpLayer` (src/imap/host.rs, src/smtp.rs, src/http.rs, src/net.rs), each implementing its library's client trait, so the connectors kept their calls. No std client of a family crate is left in src/; the live suites keep io-oauth's and the vendor crates'. The family crates come from their `coroutine-v2` branches by `[patch.crates-io]` git pins, io-proxy among them. io-pimdir stays at 1.0, its coroutines driven as before, the two models never interleaving.

## What landed

- IMAP on `ImapHost` with its lost flag, the body pump io-imap keeps private copied beside it, a SCRAM nonce drawn per connection; SMTP on `SmtpHost`, the unconfirmed send read from `SmtpDataError::Unconfirmed` (`hand_over_smtp` gone).
- DAV, Graph, Gmail, Google Calendar and Google People on `HttpHost`: one connection per origin, the layer's probe before reuse, a read lost on a reused connection sent again once, a write never; Graph's idle rule, its `$batch` resend and its send verdict read from the host's exchange record, reset at each run of the host; Gmail's two sessions folded into one layer, `google_send` pacing and retrying only.
- An unreachable DAV, Graph, Gmail or Google server still fails at connect (`reach`), as 1.0.0 did.
- One minute for the connect, the TLS handshake and each write on every host (question 1, default); reads keep 1.0.0's deadlines.
- Inherited: io-http resends safe methods only, pimalaya-stream refuses an `https://` proxy and an invalid first proxy variable, percent-decodes proxy credentials and refuses ones that could never authenticate; library errors read as their chain, an unconfirmed send's row keeping io-smtp's message.
- MSRV 1.92; the TLS features forward to pimalaya-stream alone.

Verified: `cargo test --all-features --locked` 804 passed, 86 ignored, every name of the 1.0.0 baseline kept; clippy `-D warnings` clean on the 13 CI sets; the 19 container suites (52 tests) green on fresh Stalwart and Radicale as on 46a16d5; the oracle of eleven scenarios against the released binary identical but for the unconfirmed row's message, servers and store included; the request transcripts of the scripted tests equal to 1.0.0's but for the cases the tasks list; each host deadline, the lost flags and the exchange record mutation-checked. Two fresh reviews (B with SMTP, then the HTTP connectors) found no silent loss, duplicate write or wrong verdict; their findings are fixed, each with a test failing on the code before it.

## Capabilities moved

- [sync](../spec/sync.md): added *Neverest is an io-free host*, *Network deadlines*, *A lost connection ends an IMAP or SMTP session*, *The HTTP host follows no redirect*, *The SCRAM nonce is drawn for each connection*, *Minimum Rust version*; modified *Every remote backend is a cargo feature* (TLS features to pimalaya-stream), *A DAV connection survives a server that closes it* (a write lost on a reused connection is not sent again), *A Google stream that failed is reopened*, *A Graph connection is reused only after a whole answer* (the layer's probe, the exchange record), *A send that may have been delivered is never sent again* (`Unconfirmed`, the record reset, the row's message), *A connection goes through the configured proxy*.

## Left open

- C6: the Google connectors onto io-google once it has a repository.
- The live google and microsoft CI jobs, after the owner's git grant and a push of the branch.
- The owner's questions of proposal.md, section 9 (1 and 2 folded as defaults, 8 the Gmail verdict on a reused connection).
- RUSTSEC-2026-0649 and RUSTSEC-2026-0650 on serde_json 1.0.154, which master's lock holds too.
- The proposals a-signal-cancels-a-hung-read and jmap-sources to reread against this change.
