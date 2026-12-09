---
cairn: change
id: the-app-catalogue
status: landed
created: 2026-12-09
---

# Neverest on the app catalogue

## Why

Phase 6 of io-free's change the-app-catalogue (io-free cairn/changes/the-app-catalogue): every application is rewritten once onto io-free's `app!` catalogue. neverest ran each protocol library on hosts of its own (src/imap/host.rs, src/smtp.rs, src/http.rs) over pimalaya-stream's `NetHost`, with a hand-written pump loop per host, its own proxy glue (src/proxy.rs) and its own TLS types (src/tls.rs, src/config/tls.rs). The libraries dropped their client traits for extension traits over io-free's `Run` (`ImapRun`, `SmtpRun`, `WebdavRun`, `MsgraphRun`, `GmailRun`, `GcalRun`, `GpeopleRun`, `HttpRun`), pimalaya-stream is retired for io-free-hosts, and pimalaya-config became I/O-free (its loader and secret commands are coroutines, its `net` module projects the TLS and proxy tables onto io-free-hosts' view).

## What

- One catalogue for the HTTP and SMTP connections (src/app.rs: io-free-hosts' net module wrapped by neverest's, recording each exchange, and the env module), one for IMAP (src/imap/host.rs: adds io-imap's tag module and a body module lent the sync's storage per command), one bootstrap catalogue (src/app/boot.rs: fs, env, process) for the configuration loader and the secret commands.
- A pool stays N connections, each now an `App`. Each endpoint resolves its `NetView` once a run (its TLS and proxy tables as one profile, its protocol's deadlines), kept for the process, every connection's catalogue borrowing it.
- Controllers call the libraries' extension traits on their connection's `App` and session; the client trait impls, the pump loops, `NetHost` construction, src/net.rs, src/proxy.rs, src/tls.rs and src/config/proxy.rs go; src/config/tls.rs keeps the check row and the cleartext rule over pimalaya-config's `TlsConfig`.
- Manifest: pimalaya-stream and io-proxy dropped; io-free and io-free-hosts pinned on master, io-socks on master, pimalaya-config on its branch.

No behaviour changes but those the libraries impose, named in delta.md and the CHANGELOG.
