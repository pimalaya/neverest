---
cairn: log
change: sources-register-through-io-pimdir
landed: 2026-12-07
---

# Sources register through io-pimdir

A run records its source as syncing the collections it is about to sync through io-pimdir's `PimdirSourceStore::register` on the source's own store handle, one owner write under the store's lock, where src/sync/storage.rs `register_syncing` opened its own SQLite connection to pimdir.db and ran io-pimdir's SQL text itself, bypassing the lock. A held checkpoint is still never overwritten, and only the listed collections are touched. No behaviour change: the registration tests pass with their calls taking the store `&mut`, and the oracle's eleven scenarios match bin/neverest-master.

## Capabilities moved

- [sync](../spec/sync.md): *A calendar its server keeps from tasks is declared so*, the `sources` row written through `PimdirSourceStore::register`.
