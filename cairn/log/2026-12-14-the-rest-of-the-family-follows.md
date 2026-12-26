---
cairn: log
change: the-rest-of-the-family-follows
landed: 2026-12-14
---

# On the split core

Neverest's part of io-free's change the-rest-of-the-family-follows (io-free cairn/changes/the-rest-of-the-family-follows), after Himalaya's on the-core-knows-no-request: io-free names no request any more, the requests live in one crate per domain (io-net, io-fs, io-env, io-process, io-random, io-time) and the hosts in one crate per domain and runtime (io-net-std, io-fs-std, io-env-std, io-process-std, io-random-std, io-time-std). io-free-hosts leaves the manifest. Nothing a user sees changes.

## What landed

- Cargo.toml: io-free-hosts out; io-env, io-fs, io-net and the std hosts of the five domains the catalogues name in (io-net-std, io-env-std, io-fs-std, io-process-std, io-random-std), io-time-std as a dev-dependency for the live suites' catalogue (tests/common). The `rustls-ring`, `rustls-aws`, `native-tls` and `vendored` features forward to io-net-std where they forwarded to io-free-hosts. Every family crate of the graph is pinned by git in `[patch.crates-io]`: io-free, the domains (io-env, io-fs, io-net, io-notify, io-process, io-random, io-time), the std hosts and io-socks on master, the protocol libraries and pimalaya-config on coroutine-v2.
- Catalogues: src/app.rs names `io_env_std` and `io_random_std`, src/imap/host.rs the same beside its body module, src/app/boot.rs `io_fs_std`, `io_env_std` and `io_process_std`, tests/common `io_net_std`, `io_env_std` and `io_time_std`.
- src/imap/host.rs: io-imap's `tag` module is gone (io-imap a1ae38f, as Himalaya's d2631aa6): each command draws its own tag from the catalogue's random module, `A` and the decimal of 8 random octets where it was `A1`, `A2` and so on per connection. Only the server sees a tag; the tests read it from the line they answer.
- Imports: `io_free::net::*` became `io_net::*` (`NetSlot` for `slot::Net`, `NetAnswer` for a read's `filled`), `io_free::env::EnvGet` `io_env::EnvGet`, `io_free::fs::path::FsPath` `io_fs::path::FsPath`, `Handle` comes from `io_free::buffer`; `io_free_hosts::net::std`, `view` and `proxy` became `io_net_std`, `view` and `proxy`, `fs_path_from_std` comes from io-fs-std.
- src/http.rs: the reach probe closes its stream through `io_net::NetAsk` on `Run::run`, io-free's `App::close` being gone: the pump forgets the closed stream's buffer as it hands the close out. The scripted servers of the tests (src/scripted.rs, the streams of src/app/net.rs) no longer forget it by hand.
- Docs naming io-free-hosts (src/app.rs, src/app/net.rs, CONTRIBUTING.md, cairn/spec/sync.md, the CHANGELOG's TLS feature entry) name the new crates.

## Checks

- Tests against the reference tree (b39bd71, built on the pre-split sources of io-free 6888fc1, io-free-hosts 94a82b2, io-http 8cb932f, io-oauth 1579703, io-socks 2b07101, io-smtp 52c2269, io-msgraph e20068a, io-gmail c8310a5, io-webdav, io-gcal, io-gpeople and pimalaya-config d8a1701, and io-imap 9707a37, the last revision with the tag module): 807 passed and 86 ignored by default and with all features, 451 passed and 55 ignored with `--no-default-features --features rustls-ring,imap,smtp`, the same names and outcomes on both sides. Clippy with `-D warnings` clean on the 13 feature sets of the CI matrix, fmt and cargo-deny clean. `cargo doc` still fails under `-D warnings` on the `sync_verb` link in src/sync/driver/reconcile.rs, as the reference does, untouched.
- Outputs against the reference binary (both built in debug with the default features): 168 offline runs, every `--help`, `-h` and `help` of the command tree (aliases and the hidden `check` included), `--version`, the missing, empty, broken and refused configurations, usage errors, `account list` and `check`, `init`, `sync` and `conflict list` over IMAP, CardDAV and CalDAV accounts on a closed loopback port, a failing secret command, a refused `https://` proxy, and the completion, manual and JSON Schema generators, each in text and `--json`. Every stdout, stderr, exit code and generated file is identical but for the build's git line in `--version` and the manual pages (the reference was built from an archive). Two runs of the reference are identical.
- The oracle (tests/oracle.rs) against the reference binary: its 11 scenarios pass, the IMAP ones over a loopback maddy, the CardDAV and CalDAV ones over the fake DAV server, the queued sends over a loopback SMTP sink, the stalled server at the deadline; the two transcripts of each are identical.
- Nothing ran against a real account, a provider or the user's configuration.

## Capabilities moved

- [sync](../spec/sync.md): modified *Every remote backend is a cargo feature* (TLS and `vendored` to io-net-std), *A connection goes through the configured proxy* (io-net-std's decision), *Neverest is an io-free host* (the std hosts, io-imap drawing its tags from the random module).
