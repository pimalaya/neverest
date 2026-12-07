---
cairn: tasks
change: a-gmail-send-reads-its-exchange
---

- [x] `send_raw` answers `SendRawFailure`, `unanswered` read off the host's exchange; `gmail_verdict` reads it. Check: `gmail::client::tests::a_send_not_written_whole_is_answered_as_never_sent` and `a_send_refused_before_any_request_is_answered_as_never_sent` fail with `unanswered` set to `!verdict` (09f795d's reading, any failure with no status taken); `a_send_written_whole_and_not_answered_whole_is_unanswered` (end, reset, timeout, a cut answer; the send never sent again) fails with `unanswered` set to `false`; both mutations run on a lane copy (.lanes/wave4-2026-12-07/neverest/q8-mut).
- [x] `sync::submit::dispositions::a_gmail_send_lost_before_its_connection_was_not_taken` reads the failure: a connection never opened is not taken, a whole send unanswered is, a status settles it.
- [x] Gate: fmt, clippy over the 13 CI sets, `cargo test --all-features`, `cargo deny`, the oracle against bin/neverest-master.
- [x] Fold into cairn/spec/sync.md, log, CHANGELOG `[Unreleased]`.
