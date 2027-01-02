---
cairn: tasks
change: caldav-collection-presentation
---

- [x] Complete independent proposal audits and finalize behavior before code changes.
- [x] Add single-source and paired Radicale regressions, and confirm both fail on the clean baseline because the stored color is absent.
- [x] Cover independent removal of color and description and confirm pimdir clears each field without losing sort order.
- [x] Carry CalDAV presentation through collection listing into pimdir while preserving sort order and leaving unsupported backends untouched.
- [x] Cover source-first selection, first reporting target precedence, one claim per collection, and unsupported backends with focused logic tests. The Radicale pair integration uses one target.
- [ ] After the change lands, fold the behavior into the sync specification and write the dated Cairn log.
- [x] Run focused tests, formatting, lint, and the repository Cairn verifier. Record the unrelated full-suite Windows failures in the worklog.
- [x] Complete independent final diff audits.
- [ ] Commit the change, create the PR, and verify its remote state.