---
cairn: change
id: a-round-searches-in-uid-windows
status: landed
created: 2026-11-30
---

# A round searches in UID windows

## Why

Issue #41 (2026-11-30): a Gmail INBOX of ~75k messages fails the first
enumerate page on every run, `stream stopped responding after 60s`, no
partial progress. Three IMAP commands each read the whole mailbox in one
exchange:

- `search_round` (src/imap/backend.rs) sends `UID SEARCH ALL` when no scope
  narrows it: one command, one answer holding every UID of the mailbox.
- `search_all`, the `enumerated` list a narrowed round's last page hands
  (pimdir SYNC §4), sends `UID SEARCH ALL` over the whole mailbox even
  though the round's scope narrowed it: `mail.filter.since` shrinks the
  pages, not this search, which is why the filter did not help.
- The undated search (`UID SEARCH NOT HEADER Date ""`) carries the scope's
  UID bounds when a cursor narrowed them, none on a round's first page.

The 60s is pimalaya-stream's per-read budget (`Retry::Until(60s)`, the
default `io-imap` arms and neverest cannot configure): a server that takes
longer than that to answer one command in full fails the exchange. Gmail
answers `LIST` in 0.1s and `SELECT` at once, so it is the size of the one
answer, not the server, that fails the run. An upstream fix (io-imap
passing `retry` through) would raise the ceiling but keep the single
exchange; the search is neverest's own, so the round can read the same
UIDs in bounded windows instead, and the run stop failing on mailbox size
alone.

## What

A round's searches — the round's own, the `enumerated` list of a narrowed
round's last page, and the undated search — read the UID space in windows
of 5,000 UIDs (`UID SEARCH UID <from>:<to> ...`, the round's other criteria
beside it), each window one command whose answer the 60s budget holds:
75k messages cost ~16 commands of ~5k UIDs, not one of ~75k. The
`UIDNEXT` the round's `SELECT` already read bounds the last window; a
`UIDNEXT` the server left out bounds it by the highest UID the windows
have found so far, walking until a window finds none. Windows a search
finds empty cost one command each, once: a mailbox of dense UIDs costs
its count of windows, a sparse one walks its UID space, which the
`UIDNEXT` bound keeps finite. The undated search carries each window's
bounds beside the scope's, and `search_all` the scope's bounds beside the
windows', so a narrowed round's last page no longer reads the whole
mailbox.

The window size is the source's `imap.search-window`, 5,000 by default,
from 1 to 65,535: a server answering slowly per command takes a smaller
one, a fast one with a high per-command cost a larger. It rides the
resolved `ImapAccount` beside the other connect arguments, so the backend
reads it where it reads the `UIDVALIDITY` it searches under.

`search_all` keeps its meaning — every UID of the scope — and gains the
windowing; a whole-mailbox round's `enumerated` stays the whole mailbox.

## What stays out

The 60s budget itself stays as it is: raising or configuring it is an
upstream change (io-imap passing pimalaya-stream's `retry` through its
connect options), named in the issue, not made here. A server that cannot
answer 5,000 UIDs inside one budget fails as before, a smaller mailbox
never paying for a bigger one.

## Evidence

- pimalaya-stream 0.4.1 `retry.rs`: `DEFAULT_TIMEOUT = 60s`, the budget
  spent per read, each byte read resetting it.
- io-imap 0.12.0 `connect.rs`: `TcpConnectOptions { proxy, ..Default::default() }`
  — `retry` never passed, always the 60s default.
- neverest `ImapClientStdConnectOptions` use (src/imap/client.rs): no
  `retry` field to set.
- `SELECT` answers `UIDNEXT` (io-imap `ImapMailboxSelectData.uid_next`),
  which `round_page` already reads the `exists` of the same data from.
