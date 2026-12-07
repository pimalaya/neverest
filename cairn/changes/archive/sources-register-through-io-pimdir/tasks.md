---
cairn: tasks
change: sources-register-through-io-pimdir
---

# Tasks

- [x] Read the lane's version (.lanes/night3/neverest `git diff -- src/sync/storage.rs src/sync/driver/local.rs src/sync/driver/pair.rs`) and port it by hand onto HEAD. Done 2026-12-07 on `coroutine-v2` (09f795d): `register_listed` in src/sync/driver/local.rs calls `PimdirSourceStore::register` on the source's own handle (`record_listing` and `record_pair_listing` take it `&mut`, the pair through its left store, whose source is the namespace); `register_syncing`, its raw connection and the `rusqlite` and `sql` imports gone from src/sync/storage.rs. `register` also runs io-pimdir's `ENSURE_COLLECTION` (`INSERT ... ON CONFLICT(id) DO NOTHING`) on the listed collections only, each ensured with its kind just before, so nothing changes for a collection the run did not list.
- [x] The existing registration tests pass unchanged (a declared calendar carries its `calendar.component.vtodo` row from the listing on; a checkpoint already there is never overwritten): their calls take the store `&mut`, no assertion moved; `cargo test --all-features` green, the oracle's eleven scenarios against bin/neverest-master unchanged.
- [x] Spec folded, log, no CHANGELOG line (no behaviour change).
