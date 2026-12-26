---
cairn: log
change: no-user-visible-change
landed: 2026-12-09
---

# No user-visible change from the app catalogue

Follows the core's follow-ups (io-free 84df986, io-free-hosts fe5300a, pimalaya-config 1db01d3) and the owner's ruling of 2026-12-09 that the app catalogue (cairn/log/2026-12-09-the-app-catalogue.md) is internal machinery: what that log listed as visible is restored, but for the one difference ruled as kept.

## Restored

- The environment's proxy: every connection reads the first set of `all_proxy`, `ALL_PROXY`, `https_proxy` and `HTTPS_PROXY` again, IMAP and SMTP included, an HTTPS connection reading `all_proxy` first (io-free-hosts' net module). The CHANGELOG entry announcing the per-protocol order is gone and the Security entry names `all_proxy` before `https_proxy` again. Tests: tests/proxy.rs runs the binary's `check` with malformed variables, an IMAP source failing on `https_proxy` alone, a CardDAV one on `all_proxy` when both are set.
- A `-c` path is read at its exact bytes again, a path that is not UTF-8 included (`toml::load` with `fs_path_from_std`, no lossy text). Test: src/config.rs `a_path_that_is_not_utf8_is_read_exactly`.

## Kept

- A CardDAV or CalDAV `auth.basic.username` holding a colon fails the source's resolution (RFC 7617 §2), ruled a fix by the owner; its CHANGELOG entry stays.

## Internal

- Each endpoint's `NetView` is an `Arc` held by its account's structs and shared by its connections' catalogues (`NetConfig`, src/app/net.rs), freed with them: the `Box::leak` of one view per endpoint per run is gone, and so is the one of the live suites' helper (tests/common).
- The HTTP and SMTP catalogue (src/app.rs) and the IMAP one (src/imap/host.rs) gain io-free-hosts' random module, which io-imap's and io-smtp's sessions ask for a SCRAM client nonce left empty. Neverest's own `with_client_nonce` and the `rand` dependency are dropped: each connection still draws its own nonce, now 24 base64 characters of 18 bytes from the operating system's source instead of 24 alphanumerics from rand's thread generator, both printable and comma-free (the IMAP and SMTP host tests `each_connection_authenticates_with_a_nonce_of_its_own` still hold).
- The SMTP variant of the send channel's link is boxed (clippy's `large_enum_variant`, the host grew past the threshold).

Verified on 2026-12-09 against local checkouts of the libraries: `cargo test --all-features` 807 passed, 86 ignored (806 before: rand's two nonce unit tests went, three tests came); `--no-default-features --features rustls-ring,imap,smtp` 451 passed, 55 ignored; clippy `-D warnings` clean on the 13 CI feature sets; fmt clean. `cargo doc` still warns on the `sync_verb` link in src/sync/driver/reconcile.rs, untouched.

## Capabilities moved

- [sync](../spec/sync.md): modified *The command line is the family's* (an exact `-c` path, its scenario), *A connection goes through the configured proxy* (the environment's order restored, the `https_proxy` alone scenario), *Neverest is an io-free host* (the random module, the shared view), *The SCRAM nonce is drawn for each connection* (the catalogue's random module).
