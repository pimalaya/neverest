---
cairn: change
change: a-round-searches-in-uid-windows
---

# Delta

## ADDED Requirements

### Requirement: A round searches in UID windows

A round's searches — its own listing, the undated search, and the `enumerated` list of a narrowed round's last page — SHALL read the UID space in windows of at most the source's `imap.search-window` UIDs (5,000 by default, from 1 to 65,535), one `UID SEARCH` per window carrying the window's `UID` bounds beside the round's other criteria, so no single search answer holds a whole mailbox's UIDs. The `UIDNEXT` of the round's `SELECT` SHALL bound the last window; a server leaving it out SHALL bound it by the highest UID the windows have found, walking until a window finds none. The undated search SHALL carry the window's bounds beside the scope's, and the `enumerated` list the scope's bounds, so a narrowed round's last page reads no UIDs outside its scope.

## MODIFIED Requirements

None.

## REMOVED Requirements

None.
