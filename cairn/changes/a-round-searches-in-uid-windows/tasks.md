---
cairn: tasks
change: a-round-searches-in-uid-windows
---

# Tasks

- [x] `fake`: the fake server answers `UID SEARCH` by the UID set it names (windows included), so a windowed search is scriptable.
- [x] `backend`: `search_round` searches in windows of the source's `imap.search-window` UIDs, bounded by the `UIDNEXT` of the round's `SELECT` (the highest UID found so far when the server left it out); `a_mailbox_over_the_window_size_lists_through_windowed_searches` failing first.
- [x] `backend`: the undated search carries the window's UID bounds; `a_narrowed_round_hands_every_uid_on_its_last_page` re-read against the windowed commands.
- [x] `backend`: `search_all` reads the windows, not the whole mailbox; covered by the same test's `enumerated` assertions.
- [x] `config`: `imap.search-window`, 5,000 by default, from 1 to 65,535, riding the resolved `ImapAccount`; `a_search_window_is_defaulted_and_bounded`.
- [x] Spec folded, log written, CHANGELOG.
