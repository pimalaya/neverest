---
cairn: tasks
change: the-app-catalogue
---

# Tasks

- [x] Manifest: io-free, io-free-hosts (std, env, fs, net, process; TLS features forwarded), io-socks pin, pimalaya-config `net` and `toml`; pimalaya-stream and io-proxy dropped; library features without their removed `std` client features
- [x] src/app.rs, src/app/net.rs (net module recording the exchange, scripted networks for the tests), src/app/boot.rs
- [x] Configuration through `pimalaya_config::toml::load` on the bootstrap catalogue; secrets through `SecretResolver::resolve` on it (`Secrets` in src/account.rs), the terminal lent, each command logged with its time
- [x] Per-endpoint `NetView` from `pimalaya_config::net::profile_view` (own proxy table, else the account's, else the environment's)
- [x] IMAP host on its own catalogue, the body module lent the storage per streamed command; SMTP host on the shared one
- [x] HTTP host over `App` and the library session; connectors on `WebdavRun`, `MsgraphRun`, `GmailRun`, `GcalRun`, `GpeopleRun`; Graph's `page_get` and `raw`, Gmail's batch and DAV's PROPFIND as coroutines through the session's `run`
- [x] Conflict merger built from `CommandConfig::argv`
- [x] Tests ported (scripted networks as the net module's host, live suites on a token catalogue and `Live` sessions); proxy tests moved where the rule lives
- [x] fmt, clippy over the CI feature sets, tests (all features, and IMAP and SMTP alone)
- [x] CHANGELOG, CONTRIBUTING, src/main.rs header; spec folded, log written
