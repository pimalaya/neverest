---
cairn: log
change: the-app-catalogue
landed: 2026-12-09
---

# Neverest on the app catalogue

Phase 6 of io-free's change the-app-catalogue (io-free cairn/changes/the-app-catalogue), the change in cairn/changes/archive/the-app-catalogue. Neverest runs every protocol library on io-free catalogues (`app!`) through the libraries' extension traits; pimalaya-stream, the client trait impls, the pump loops and the proxy and TLS glue are gone.

## What landed

- Three catalogues: src/app.rs for the HTTP and SMTP connections (neverest's net module over io-free-hosts' `net::std`, recording each exchange for Graph's and Gmail's verdicts, and the env module), src/imap/host.rs for IMAP (adding io-imap's tag module and a body module lent the sync's storage per streamed command, the catalogue built around each command from the parts the host keeps), src/app/boot.rs for the configuration loader (`pimalaya_config::toml::load`) and the secret commands (fs, env, process; the terminal lent).
- A pool is N connections, each an `App`; each endpoint resolves one `NetView` a run (`pimalaya_config::net::profile_view` over its TLS table and its proxy table, else the account's, else the environment's; its protocol's deadlines), kept for the process and borrowed by every connection's catalogue. Secrets resolve once, before any session, through `Secrets` (src/account.rs), each command logged with its time.
- Removed: src/net.rs, src/proxy.rs, src/tls.rs, src/config/proxy.rs, the `TlsConfig` and `ProxyConfig` copies (pimalaya-config's are used), the `ImapHost`, `SmtpHost` and `HttpHost` pump loops and client trait impls, the `Recorded` read buffers (the net module records the exchange itself); the conflict merger builds its command from `CommandConfig::argv`.
- Visible, imposed by the libraries: an HTTPS connection reads `https_proxy` and `HTTPS_PROXY` before `all_proxy` and `ALL_PROXY`, any other only `all_proxy` and `ALL_PROXY` (io-free-hosts' net module); a DAV Basic username holding a colon fails the source's resolution (io-http's `HttpAuthBasic`).

Verified on 2026-12-09 against local checkouts of the libraries: `cargo test --all-features` 806 passed, 86 ignored (807 and 86 before: proxy.rs's two tests and config/proxy.rs's one went, the closest-proxy rule gained a test in src/account.rs, the proxy typo test moved to src/config.rs); `--no-default-features --features rustls-ring,imap,smtp` 451 passed, 55 ignored; clippy `-D warnings` clean on the 13 CI feature sets.

## Capabilities moved

- [sync](../spec/sync.md): modified *Every remote backend is a cargo feature* (TLS features to io-free-hosts), *Credentials are resolved once per run* (the bootstrap catalogue), *A path key expands at deserialize, never at a call site* (the loader), *A Graph connection is reused only after a whole answer* (the net module's record), *A connection goes through the configured proxy* (the environment's variables per target), *An account's TLS reaches every endpoint field by field* (pimalaya-config's type), *Neverest is an io-free host* (catalogues), *A lost connection ends an IMAP or SMTP session* (the library's session).

## Left open

- The lock relocks on the pushed revisions of io-free, io-free-hosts, io-socks, the io-* crates and pimalaya-config.
- `cargo doc --document-private-items` fails on a link in src/sync/driver/reconcile.rs (`sync_verb`), untouched by this change.
