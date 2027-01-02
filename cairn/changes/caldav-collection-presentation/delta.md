---
cairn: delta
change: caldav-collection-presentation
---

## ADDED Requirements

### Requirement: A CalDAV calendar retains its presentation

A CalDAV listing SHALL carry a calendar's color and description to the matching pimdir collection. A later CalDAV listing that no longer states either value SHALL clear that value. A backend that does not report collection presentation SHALL leave stored presentation unchanged, and its listing SHALL be distinguishable from a CalDAV listing with absent values. For a paired collection, the source endpoint SHALL take precedence over its targets, which SHALL be considered in configured order. The first endpoint reporting presentation SHALL be selected once per run for that collection, and later pairs SHALL NOT overwrite it. Updating CalDAV presentation SHALL preserve the collection sort order because CalDAV reports none.
