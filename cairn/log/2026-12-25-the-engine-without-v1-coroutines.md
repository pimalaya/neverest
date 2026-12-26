---
cairn: log
change: the-engine-without-v1-coroutines
landed: 2026-12-25
---

# io-pimdir's engine pumped as async functions

Neverest's part of io-pimdir's change the-engine-on-io-free. Nothing a user sees changes, and the store keeps its format.

## What landed

- src/sync/mod.rs: `run_sync`, `run_upgrade` and `run_rekey` replace the loop over `PimdirCoroutine`. The private `run_verb` pumps one of io-pimdir's async verbs over `PimdirEngine`, answers the store's requests by `PimdirSourceStore::serve` and the remote's by the source's `PimdirRemote`, and tells the pager each page. A pause drops the verb between two pages, as it did.
- The options of a sync are a `PimdirSyncParams` value, its report one `run_sync` lends the engine, so a failed run still tells what landed.
- io-pimdir and io-sasl are pinned to their `coroutine-v2` branches, and the family is relocked.

## Checks

- 750 unit and integration tests, clippy with `-D warnings`, and every ignored suite but google, msgraph and `without_uidplus`, on local Stalwart and Radicale servers.
- Against v1.0.0 on the same servers: IMAP over 120 messages, seven runs, and CardDAV and CalDAV, one run each. Same commands or requests, reports, stores and servers. On a server just created, the first IMAP run after its start lists the empty mailbox once more: v1.0.0 against itself shows it too.
- Live suites: left to the CI, after the push.

Capability moved: sync.
