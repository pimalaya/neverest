---
cairn: change
id: caldav-collection-presentation
status: active
created: 2027-01-02
---

# Keep CalDAV collection presentation in pimdir

## Why

Neverest lists CalDAV calendars without carrying their color and description into the pimdir collection. Issue #47 reproduces the lost color with a Radicale calendar whose Apple calendar-color property is available to the CalDAV client.

## What

Carry presentation values from a CalDAV collection listing through Neverest's collection model into the matching pimdir collection. The model must distinguish a backend that does not report presentation from CalDAV reporting presentation with a missing value. A later CalDAV listing that no longer states a color or description clears that value. Backends that do not report presentation leave stored presentation untouched.

For a paired collection, select presentation once per run in endpoint order: the source first, then its targets in configured order. A later pair for the same collection must not overwrite the selected presentation. This follows the existing collection-name precedence while preventing a later target from replacing the shared pimdir metadata. Since CalDAV does not report collection sort order, preserve the sort order already in pimdir.

This change does not alter WebDAV parsing, add a dependency, or add presentation behavior to other backends.
