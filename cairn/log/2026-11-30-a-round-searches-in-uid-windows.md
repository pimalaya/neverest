---
cairn: log
change: a-round-searches-in-uid-windows
landed: 2026-11-30
---

# A round searches in UID windows

Issue #41 (2026-11-30): a Gmail INBOX of ~75k messages failed the first enumerate page on every run, `stream stopped responding after 60s`, no partial progress. The 60s is pimalaya-stream's per-read budget, which io-imap 0.12.0 hardcodes (it never passes `retry` through its connect options), and the command that big was neverest's own: `UID SEARCH ALL` in one exchange over the whole mailbox, both in a round's own listing and in the `enumerated` list of a narrowed round's last page — which is why `mail.filter.since` did not help.

## What landed

- src/imap/backend.rs: `search_windows`, the one windowing loop every round search goes through — a window's `UID` range added beside the round's criteria, one `UID SEARCH` per window; `search_round` and the undated search read through it, `search_all` (the `enumerated` list) through `search_uid_windows`. The `UIDNEXT` of the round's `SELECT` bounds the last window; a server leaving it out is walked until a window finds none.
- src/imap/client.rs: `SEARCH_WINDOW` (5,000) and `search_window`, the validated `imap.search-window` (1 to 65,535), riding the client beside its connect arguments.
- src/config/imap.rs, src/account.rs: `imap.search-window`, resolved into `ImapAccount.search_window`.
- src/imap/fake.rs: a `UID SEARCH` answers by the `UID` set a windowed search names.
- Tests: `a_mailbox_over_the_window_size_lists_through_windowed_searches` (three windows, the last bounded by `UIDNEXT`, no whole-mailbox search), `a_narrowed_round_hands_every_uid_on_its_last_page` re-read against the windowed commands, `a_search_window_is_defaulted_and_bounded`.

## Spec

[sync](../spec/sync.md): *A round searches in UID windows* added; the enumeration rule of a narrowed round's last page cites it for IMAP's `UID SEARCH ALL`.
