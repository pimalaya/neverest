---
cairn: spec
capability: testing
status: current
---

# Testing

neverest tests on two levels (GUIDELINES tests-002, the family rulings of 2026-12-14 in io-free cairn/changes/family-two-level-tests).

## Unit tests

Unit tests live in src/, beside the code, and touch no network. A decision is a pure function tested over values and errors built the way the real code path builds them; an orchestration whose command order matters is an app-owned io-free coroutine (src/imap/write.rs) whose tests drive it by hand, answering each request and reading each write. A library's own coroutine is driven the same way when neverest judges what it gives (the SMTP refusals of src/sync/submit.rs, the IMAP body stream of src/imap/host.rs). A helper several test modules need is copied into each of them, never shared through a test-only module.

Production holds no test code: no scripted host, no test-only constructor, no hook a test reads. A behaviour a library owns is tested there, not again here.

## Integration tests

Integration tests live in tests/ and run the binary against real implementations only:

- local containers: Stalwart (tests/stalwart.sh, tests/stalwart2.sh), Radicale (tests/radicale.sh), maddy (tests/without_uidplus.rs); their suites are ignored by default and run with `--ignored` once the container is up;
- the test accounts, never Posteo: tests/google.rs (Google pimalaya.org Workspace) and tests/msgraph.rs (Microsoft) make their own throwaway collections, and run in CI only;
- the operating system: temporary directories, closed ports, the environment.

A hand-written peer standing in for a server is a fake and has no place on either level. The fakes and scripted hosts the change two-level-tests did not retire yet are listed in cairn/changes/two-level-tests, each with the owner question it waits on.

## Live reports

Live test reports for neverest, one per account, each a run of the steps of the live testing campaign (.github/cairn/changes/live-testing-2026-11-15, part 1, N1 to N16) against a real provider, into the one store the apps then read (~/.local/state/neverest).

| Account | Sources | Mode | Report |
| --- | --- | --- | --- |
| fastmail | IMAP, CardDAV, CalDAV | one-way, pull-only | [fastmail.md](fastmail.md) (2026-11-15) |
| icloud | IMAP + SMTP, CardDAV, CalDAV | two-way | [icloud.md](icloud.md) (2026-11-15) |
| microsoft | Graph mail, contacts, calendars | two-way | [microsoft.md](microsoft.md) (2026-11-15) |
| google | Gmail + SMTP, Google People, Google Calendar | two-way | [google.md](google.md) (2026-11-15) |

N9 (deletes) has not run on any account: enabling `item.delete` is the owner's step.

The corpus the Google and Microsoft accounts hold before any sync, which every run on them is checked against: [corpus.md](corpus.md).
