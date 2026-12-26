---
cairn: log
change: report-out-of-scope-members
date: 2026-12-26
---

# Out-of-scope mail drops are reported and documented

Members dropped by the `Date` scope check are logged at debug level per handle and reported per collection under `outOfScope` (`Out of scope` in text output, no warning, no exit-code change). Rounds narrowed by `Date` on the server (IMAP `SENTSINCE`, Graph `sentDateTime` band rounds) report `count: null` (not countable), while listings that return a superset (Gmail rounds and deltas, Graph deltas and arrival heads) report the exact count dropped. `sync --help`, `config.sample.toml` and `README.md` document that `mail.filter.since` / `sync --since` key on the `Date:` header rather than arrival. Capabilities moved: sync.
