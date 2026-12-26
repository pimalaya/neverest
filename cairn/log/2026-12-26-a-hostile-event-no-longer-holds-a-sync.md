---
cairn: log
change: a-hostile-event-no-longer-holds-a-sync
landed: 2026-12-26
---

# A hostile event no longer holds a sync

One event of `RRULE:FREQ=MINUTELY` beside `EXRULE:FREQ=MINUTELY` in a synced calendar held `neverest sync` for ever, in 1.0.0 as well: the refresh of the search index, the last thing a run does, followed it to the year 9999 inside one item, where `store.index-timeout` is not read. The store itself was up to date by then.

The repair is ical-rs's and io-pimdir's (its log a-hostile-item-is-given-up); Neverest reads both from their `master` until their next release. Replayed over CalDAV on a local server holding that event beside an ordinary one: the run ends, and both are in the store.

Capabilities touched: sync.
