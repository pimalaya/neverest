---
cairn: log
change: imap-and-dav-on-io-pim
landed: 2026-12-25
---

# IMAP and DAV on io-pim's bindings

## What landed

- src/imap and src/dav run on io-pim endpoints: opening, enumeration and bodies by io-imap's and io-webdav's bindings, writes by the libraries' commands on the same session. src/pim.rs hands the bodies to the sync's sinks. The merge, the store, `Client` and the pools did not move.
- tests/submit.rs expected `failed (` where `account check` prints `FAIL (` since 3982350: the test was stale.

## Checks

- 666 unit tests, clippy with `-D warnings` on the 13 feature sets of the CI, and every ignored suite but google, msgraph and the `without_uidplus` test, on local Stalwart and Radicale servers.
- Against v1.0.0, IMAP: 14 runs over 120 and 1,100 messages (first sync, idle, edits on both sides, no QRESYNC, `--since`, a deletion, a renumbered mailbox). Same commands, reports, stores and servers, same time (52 s for the first sync of 1,100).
- Against v1.0.0, CardDAV and CalDAV: 16 runs each over a Radicale and a Stalwart (first sync, idle, edits, deletions, a conflict, a collection recreated, names with spaces, accents, `%`, `'` and `:`). Same reports, stores and servers. Same requests, but one v1.0.0 sends twice now and then when Radicale closed the connection, against itself too.
- Nothing ran on a provider.

## Differences with v1.0.0

- IMAP: after a reconnection the UIDs of an open round are searched again; `reopen` ends a live session with LOGOUT; over a `unix://` socket no authentication is attempted.
- DAV: a member served with a raw space or a non-ASCII byte in its href, never held before, is keyed escaped; a failed fallback listing reads `Cannot enumerate` where it read `Cannot list`.

Capability moved: sync.
