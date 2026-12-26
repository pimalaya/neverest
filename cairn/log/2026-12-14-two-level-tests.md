---
cairn: log
change: two-level-tests
landed: 2026-12-14
---

# Two-level tests, first pass

The rows of cairn/changes/two-level-tests not bound to an owner question landed: decisions pulled out as pure functions, two IMAP writes and the Gmail label change as app-owned io-free coroutines, library coroutines driven by hand where neverest judges what they give, duplicates of library tests deleted. Nothing a user sees changes; the change stays active for the owner rows (questions 1, 2, 4 to 12) and the integration gaps.

## What landed

- src/imap/write.rs (new): `imap_move_fallback` (UID MOVE, else UID COPY then the expunge of its UIDs alone, else refused unwritten) and `imap_delete_message`, coroutines `ImapClient` runs, each scenario driven by hand. src/imap/backend.rs gained `delta_moved`, `round_start`, `states_empty`, `enumerates`, `undated_criteria`, `refuses_undated`, `store_ops`, `message_id_search`, `keeps_session`, `append_named` and `highest_uid`; src/imap/client.rs `qresync_enabled` and `move_plan`. The 12 FakeImap tests of the backend are pure tests now; `a_body_crosses_the_host_in_pieces` drives io-imap's fetch stream by hand over neverest's catalogue. A delete parses its UID before checking the server can expunge it alone: a bad id now fails before the refusal, the same error class.
- src/sync/submit.rs: `channel_after` and `smtp_failure` out of `deliver`; the SMTP refusal tests build their errors by driving io-smtp's `smtp_message_send` and `smtp_session_start` by hand, the loopback sinks gone.
- src/sync/remote.rs: `remove_plan`, `asked_hint`, `copy_binding`, `push_outcome`, `after_move`, `unanswered` and `carries`. src/sync/driver: `Settled` reads through a closure (`owes_nothing`), `pair_quiet`, `quiet_writes`, `Download`; the `SETTLED_READS` hook and the `dir` parameter went, `sync_verb` moved into its test modules.
- src/app/net.rs `record` and `Asked`; src/http.rs `endpoint`; src/msgraph `drafts_only`, `FolderWalk`, `ContactFolderWalk`, `known_sizes`, `gone`, `deleted_or_gone`, `reschedule`, `idle`, `resend`, `unanswered`, the mail params builders, `drops_expand`, `written_revision`, `series_floor`; src/gmail `gmail_modify` (a coroutine; its units are charged once a chunk now, not once a fallback request), `modify_fallback`, `sort_page`, `enumerates_all`, `head_start`, `plan_sizes`, `delete_action`, `label_move`, `pause_verdict`, `quiet_of` and others; src/dav `configured_home`, `stated_path`, `moves_server_side`, `multiget_gone`, `SyncRounds`, `listed`; src/gcal `write_plan`, `override_target`, `anchor_zone`, the params builders, `group_listing`, `delete_needed`; src/gpeople `batch_entry`.
- `DavMoveFallback`, `DavSupersede`, `GcalSeriesWrite` and `GraphSeriesWrite` stay sequences of throttled requests: each request resends on 429 or 503, and one coroutine would resend the whole sequence. Their decisions are unit tested, their order left to the integration gaps.
- Seams out: `NetHost::Streams`, `Duplex`, `Streams`, `HttpHost::streamed`, `SizeHints::noted`, `GraphClient::scripted`, `ImapClient::connect`, `SmtpAccount::resolve`, `SETTLED_READS`, and the dead parts of src/scripted.rs and src/imap/fake.rs. src/sync/driver/graph_heads.rs, graph_one_table.rs, gmail_heads.rs, gmail_quiet.rs and graph_clips.rs are gone. Every `super::` path became a `crate::` one, every inline-qualified macro a `use`.
- tests/submit.rs: `a_refused_recipient_parks_its_intent` and `check_fails_a_source_whose_password_is_refused` on Stalwart, compiled, not run (no image was local).
- The deleted tests and their covers, and the tests that moved or merged, are listed in cairn/changes/two-level-tests/tasks.md.
- cairn/spec/testing/README.md describes the two levels.

## Checks

- Tests before (the tree as found) and after: all features and default, 807 passed and 86 ignored before, 765 passed and 88 ignored after; the unit binary went from 723 to 681, tests/submit.rs from 4 to 6 ignored, every other binary unchanged. `rustls-ring,imap,smtp`: 451 passed, 57 ignored.
- Clippy with `-D warnings` and `--all-targets` on the thirteen sets of the `features` job, `cargo fmt --check`, `cargo deny check` and cairn/verify.sh clean.
- Nothing ran against a real account, a container or the user's configuration.

Capabilities moved: testing.
