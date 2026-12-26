---
cairn: change
id: coroutine-v2
status: landed
created: 2026-12-07
---

# neverest as an io-free host

## Why

The owner ruled on 2026-12-05 that applications are io-free hosts and use no std client of a family crate (io-free cairn/changes/family-migration, wave 4). neverest 1.0.0 drives every protocol library through its std client. This is the plan of the move, from a read-only survey of 2026-12-07: nothing is migrated, no build was run. [M] is measured or read that day at the path given, [E] is estimated.

Heads read [M]: io-free 840cad1, pimalaya-stream 89f7870, io-proxy 1bd85bb, io-http 08724f7, io-imap 8e3843e, io-smtp c541fc1, io-webdav dd0e795, io-msgraph 679362f, io-gmail 5884502, io-gcal db1a4b9, io-gpeople 0eec57c, io-oauth 8c407f4 (all `coroutine-v2`); io-sasl 0d464de, io-pimdir 545a1cc, io-pim 93f65f1, io-google ceeadb4, pimalaya-cli 3c51141 (master); pimalaya-config 14803a0 (`coroutine-v2`); Himalaya 9ac4c871 (`coroutine-v2`); neverest 46a16d5 (master, v1.0.0 plus the license text).

## 1. Where it stands

src/ holds 68,275 lines [M]: 39,625 of production code, 16,765 of inline test modules, 11,885 in eleven test-only files. The count of 2026-11-29 gave 39,300; src/imap/backend.rs is 2,428 lines whole and 1,551 without its tests.

| Area | Production lines [M] |
|---|---|
| Connectors: src/imap, src/dav, src/gmail, src/gcal, src/gpeople, src/msgraph | 11,888 |
| Connector seam and shared policy: src/client.rs 1,421, src/throttle.rs 752, src/calendar.rs 569, src/http.rs 34 | 2,776 |
| Engine driving, src/sync (src/sync/remote.rs 1,911, the send channel src/sync/submit.rs 839) | 15,344 |
| CLI, configuration, conflicts, kinds, errors | 9,617 |

Every library is driven through its std client [M]. The dependency lines say `default-features = false`, but neverest's own features turn `std` on (Cargo.toml lines 23 to 30) and each TLS feature of a library on master implies it. The only pump neverest writes is io-pimdir's (src/sync/mod.rs:156-245), plus two hand pumps of protocol coroutines: `hand_over_smtp` (src/sync/submit.rs:738-773) and a test helper (src/gmail/batch.rs:453).

| Connector, crate | Prod, tests [M] | Network in 1.0.0 | After |
|---|---|---|---|
| IMAP, io-imap 0.12.0 (`std`, `scram`) | 1,842; 907 and src/imap/fake.rs 598 | `ImapClientStd::connect` (src/imap/client.rs:111), one per pooled connection, commands through `Deref`, three std-only streamed methods | `ImapHost` implementing `ImapClient`, with a body pump of its own |
| SMTP, io-smtp 0.10 (`std`, `scram`): the send channel of queued `submit` intents and of `account check`, never a sync source | 839 shared with the Graph and Gmail send links; 728 | `SmtpClientStd::connect` (src/sync/submit.rs:593), one session per run; `SmtpMessageSend` resumed by hand over the client's public `stream` field (:664) | `SmtpHost` implementing `SmtpClient` |
| CardDAV and CalDAV, io-webdav 0.14.0 | 1,403; 901 | `WebdavClientStd::connect`, any exchange run again with a new client on an end of stream (src/dav/client.rs:206-246) | `WebdavClient` over the HTTP host |
| Graph, io-msgraph 0.11.1 (`std`, `ical`, `vcard`) | 4,231; 3,536 and driver modules 1,306 | `MsgraphClientStd::new(stream)` on a stream neverest opens and wraps (`Watched`, src/msgraph/client/wire.rs, 189 lines); reopen, idle and resend rules in src/msgraph/client.rs:235-372 | `MsgraphClient` over the HTTP host |
| Gmail, io-gmail 0.10 (`std`) | 2,742; 2,203 and driver modules 921 | two `GoogleSession`, one per host, API and batch (src/gmail/client.rs:172-256), `set_stream` | `GmailClient` over the HTTP host, two origins of one layer |
| Google Calendar, io-gcal 0.6.0 (`std`, `ical`) | 1,120; 699 | `GcalClientStd::new(stream)` in a `GoogleSession` (src/gcal/client.rs:126-130) | `GcalClient` over the HTTP host |
| Google People, io-gpeople 0.9.1 (`std`, `vcard`) | 550; 282 | `GpeopleClientStd::connect` in a `GoogleSession` (src/gpeople/client.rs:79-84) | `GpeopleClient` over the HTTP host |

The other family crates drive nothing: io-http 0.9 gives types (`Http11SendError`, `HttpAuthBasic`, `HttpAuthBearer`); io-sasl 0.3 the credentials; io-oauth 0.8 is a dev dependency of the live suites (tests/common/mod.rs:671, :719), neverest running no OAuth flow; pimalaya-stream 0.4.1 opens the REST streams (src/http.rs:21-34) and gives `Tls` and `Proxy`; io-pimdir 1.0.0 (`client`) gives `PimdirSync`, `PimdirUpgrade` and `PimdirRekey`; pimalaya-cli 0.8.1 and pimalaya-config 0.6.0 have no coroutine.

Where the cross-cutting rules live in 1.0.0 [M]: throttling, pacing and status retries in the application (src/throttle.rs `Throttle::call`, `google_send`; the Graph batch loop at src/msgraph/client.rs:800-860); connection reuse and resend in the application too, each connector its own; the read deadline in pimalaya-stream 0.4.1's `Retry::Until`, 60 s by default, and 30 s on the REST streams (src/http.rs:18); no bound on a connect, a TLS handshake or a write; cancellation by `sync::stopping()`, polled between accounts, collections and batches and every 200 ms of a throttle wait (src/throttle.rs:225-240), never inside a read.

The sync runs connectors on scoped OS threads at five sites [M]: src/sync/driver/local.rs:684 (pools opened in parallel), src/sync/driver/spine.rs:96, src/sync/driver/hydrate.rs:478, src/sync/remote.rs:1166 (up to `connections` clients of one source, 4 by default) and src/sync/driver/relay.rs:255 (two sources piped). Each thread owns one `Client`; they share `Arc<Throttle>`, the Gmail run and the Graph size hints.

Tests [M]: 688 unit tests in src; 156 integration tests in 30 files of tests/, 81 offline and 75 ignored (52 on local Stalwart or Radicale containers, 8 live on Google, 15 on Microsoft). Doubles: src/scripted.rs (a scripted HTTP stream handed to the std clients; 176 unit tests sit in files built on it), src/imap/fake.rs (a loopback IMAP server), tests/fakedav/mod.rs (a loopback CardDAV server, 427 lines), a scripted SMTP server in tests/intents.rs, maddy from the dev shell. CI (.github/workflows/tests.yml): `cargo test --all-features` with no container, so the 52 container tests never run there; clippy over 13 feature sets (default, all, `rustls-ring` alone, `native-tls,imap,smtp`, and `rustls-ring` with each of `imap`, `smtp`, `carddav`, `caldav`, `msgraph`, `gpeople`, `gcal`, `gmail`, `search`); `cargo test --no-default-features --features rustls-ring,imap,smtp`; the live jobs google and microsoft, weekly and by hand; cargo deny. No MSRV job, no Fastmail job. No oracle asset exists: nothing compares two binaries.

## 2. What the libraries offer now

| Library | Client trait pair [M] | Gone or renamed among what neverest names | To follow |
|---|---|---|---|
| io-imap | `ImapClient`, `ImapClientAsync` (`run`, `handle`) | `ImapClientStd::new`, `set_stream`; `send::ImapOutput` is `ImapCommandOutput`; TLS features | the streamed APPEND and FETCHes are not trait defaults and the std client's `pump_bodies` is private; a host refuses every command after a lost connection; the SCRAM nonce is the caller's (master drew it at connect) |
| io-smtp | `SmtpClient`, `SmtpClientAsync` | `SmtpCoroutine`, the public `stream` field, `send` (now `message_send`) | `SmtpDataError::Unconfirmed`, added for neverest's rule (io-smtp CHANGELOG) |
| io-http | `HttpClient`, `HttpClientAsync`; `layer::HttpLayer` | `Http11SendError` sits inside `HttpSendError` (`Connect`, `Net`, `Send`) | one connection per origin, checked before reuse; a safe method lost on a reused connection is sent again once, a write never; only a 301, 302, 303, 307 or 308 redirects |
| io-webdav | `WebdavClient`, `WebdavClientAsync` (`run`, `context`, `context_mut`) | `WebdavAuth` (now an `Authorization` value), the client's public fields (now `WebdavContext`), `WebdavClientStdError` (now `WebdavClientError`, no `Io` nor `Tls`), `list_calendars` (now `calendar_list`) and its siblings | a discovery proposes to stop on a redirect, as master failed on one |
| io-msgraph | `MsgraphClient`, `MsgraphClientAsync` (`run`, `http_auth`, `user_id`) | `MsgraphStream`, `set_stream`, `MsgraphSend` (now `MsgraphRequest` and `msgraph_send`), `keep_alive`, plural names (`messages_list` is `message_list`) | `is_retryable` reads a 5xx as retryable for a safe method only |
| io-gmail, io-gcal, io-gpeople | `GmailClient`, `GcalClient`, `GpeopleClient` and their async twins | `GmailSendOutput` and its twins, `GmailCoroutine`, `GmailBatch::new` (now `gmail_batch`), `events_list` (now `event_list`), `GpeoplePersonsBatchGet` (now `person_batch_get`) | the same `is_retryable` change |
| pimalaya-stream | hosts `NetHost`, `FsHost`, `TimeHost`, `ProcessHost`, `RandomHost` | none, `Stream` is kept | an `https://` proxy URL is refused, an invalid first proxy variable fails the connection, proxy credentials are percent-decoded; connect, read and write deadlines are the host's, off by default; a read has no interruption hook |

Every method neverest calls has a twin on the trait pairs [M, by name against each client.rs], with four exceptions that are glue to write, not gaps to wait for: the streamed IMAP bodies; `set_stream` and `new(stream)` (connections are the layer's); `keep_alive` on the outputs; the SMTP hand pump. All these crates are on `coroutine-v2`; io-sasl stays on master by ruling. They were still moving on 2026-12-07 (breaking commits between 08:37 and 08:41 in pimalaya-stream, io-imap, io-smtp, io-msgraph and io-gmail), and io-google 0.1.0 exists while io-gmail, io-gcal and io-gpeople do not depend on it yet.

pimalaya-cli and pimalaya-config depend on no family crate and not on each other [M, their Cargo.toml]; Himalaya's Cargo.lock holds pimalaya-cli 0.8.1 from crates.io beside pimalaya-config from `coroutine-v2`. neverest needs neither branch: pimalaya-config's only adds `CommandConfig::argv`, `SecretResolver::get` and `insert` for io-pim, so neverest stays on the released 0.6.0.

## 3. The target

Blocking hosts, the `XClient` half of each pair: neverest is a one-shot CLI with no runtime, its engine loop is blocking and its parallelism is one OS thread per connection. One host per connection, owned by its `Client`, never shared, so a host must be `Send` and nothing more; each holds its account's TLS and proxy as profile 0.

| File | Host | Lines [E] |
|---|---|---|
| src/net.rs (new) | the deadlines and the `NetHost` builder | 40 |
| src/imap/host.rs (new) | `ImapHost` on `NetHost`: tags, the lost flag, a vocabulary of its own holding the five body requests, the three streamed methods | 450 |
| src/smtp.rs (new) | `SmtpHost` on `NetHost`, with the lost flag | 150 |
| src/http.rs (rewritten) | `HttpHost`: io-http's `HttpLayer` over `NetHost`, the exchange record, `fresh` closing the layer's connections | 170 |
| src/dav, src/msgraph, src/gmail, src/gcal, src/gpeople | the context each client trait reads and its `impl` over `HttpHost` | 40 each |
| src/scripted.rs (test only) | the same `Server` API, answering io-free's network requests instead of handing out a `Read + Write` stream | 305 in 1.0.0 |

Where each thing is answered: TLS and proxy in `NetHost`, from the values src/tls.rs and src/proxy.rs already build; the read deadline by `NetHost::set_read_timeout`, 60 s for IMAP, SMTP and DAV and 30 s for the four REST connectors, as in 1.0.0; secrets by pimalaya-config's `SecretResolver` before any host exists, so no `ProcessHost`; OAuth tokens are resolved secrets, never refreshed in a run; the clock stays the application's (`Instant` in the throttle and the Graph idle rule), no coroutine neverest runs asking for time, so no `TimeHost`. Randomness is one site, the SCRAM nonce, which src/sasl.rs:52 leaves empty: it is drawn where each connection opens, not once in src/sasl.rs, the resolved account being cloned for every pooled connection.

Throttling, pacing and status retries stay in the application, around the call that runs a coroutine. The connection lifecycle moves into the layer: the reopen logic of `GoogleSession`, the two Gmail sessions, the DAV reconnect and the Graph `Watched` stream go. What the layer cannot know stays in the connector: Graph's 60 s idle rule (the host closes the layer's connections), the single resend of a `$batch` of gets (a POST the layer never resends), a send on a fresh connection, and the "written whole, no answer read whole" verdict of a send, which the host records from the network requests it answers. `hand_over_smtp` goes for `SmtpDataError::Unconfirmed`. About 400 lines deleted and 950 added [E]; the connectors' calls keep their shape, as Himalaya's adapters did.

The seam with io-pimdir. io-pimdir 1.x keeps its own model (`PimdirCoroutine::resume`, `PimdirYield`, `PimdirArg`) and pulls no family crate [M, its Cargo.toml], so two models coexist in the binary and never interleave. neverest's pump (src/sync/mod.rs `run_verb_paged`) hands a storage yield to `PimdirSourceStore::service` and answers the three remote yields, `WantsEnumerate`, `WantsFetch` and `WantsPush`, by calling `PimdirRemote` on `PimRemote` (src/sync/remote.rs:559), which calls `Client` (src/client.rs), which calls the connector. Each such call is a whole trade (a page listed, a batch fetched, a set of changes pushed): inside it the connector runs as many io-free coroutines as it needs to completion on its host, then returns. An io-free host changes one field per connector (`inner`) and nothing at or above `Client`: `PimRemote`, `run_verb_paged`, the pager, the in-flight guard and io-pimdir's API are untouched. The spike of 2026-11-29 showed the same seam on the old model: src/imap/backend.rs unchanged, about fifteen lines of src/imap/client.rs, a host file of 414 lines [M, .linux-prototype/spike/neverest].

io-pim is not proposed: its catalogue would replace `connect_smtp` (about 20 lines) and add a vocabulary, secret sources and a backend conversion (Himalaya's src/pim.rs is 514 lines), the send rules of src/sync/submit.rs staying neverest's. Net lines deleted: none [E].

## 4. Steps

Each slice ends on its check, is reviewed by an agent that did not write it, and is committed (signed, branch `coroutine-v2`, on the owner's grant) before the next.

- A. Baseline, no change to src/. A1: on 46a16d5, the names and counts of `cargo test --all-features`, clippy over the 13 CI sets, the `rustls-ring,imap,smtp` test build, cargo deny. A2: the released binary built from `git archive v1.0.0` with `--locked` in a scratch directory. A3: the oracle harness (below), run released against master: identical, which proves the harness. A4: the request transcript of every scripted unit test (method, target, body, connection index) recorded on master. A5: the container suites run locally and the live jobs dispatched on master on the owner's word.
- B. Core, the controller alone. B1: the git pins in `[patch.crates-io]` (io-free, io-proxy, pimalaya-stream, io-http, io-imap, io-smtp, io-webdav, io-msgraph, io-gmail, io-gcal, io-gpeople, io-oauth), the TLS features forwarding to pimalaya-stream alone, `pimalaya-stream/net`, MSRV 1.92, the OAuth helpers of tests/common/mod.rs; check: one version of each family crate in `cargo tree -d`, the `rustls-ring` set builds and passes. B2: IMAP, the template of a socket host; check: `rustls-ring,imap`, the deadline and lost-connection tests each failing with its rule removed, the IMAP oracle. B3: `HttpHost` and the scripted network; check: its own tests, one per `Step`. B4: DAV, the template of an HTTP connector; check: `rustls-ring,carddav` and `rustls-ring,caldav`, tests/pair.rs, the DAV oracle.
- C. The other connectors, one agent each, on its own feature set and target directory: C1 SMTP (`rustls-ring,imap,smtp`, tests/intents.rs), C2 Graph (`rustls-ring,msgraph`), C3 Gmail (`rustls-ring,gmail`), then C4 Google Calendar and C5 Google People.
- D. The whole: `cargo test --all-features` with every test of A1 under its name or a written reason, clippy over the 13 sets, cargo deny, no `ClientStd` left in src/, the transcripts of A4 compared, the oracle in full, the container suites.
- E. Live, through CI only, on the owner's word: the google and microsoft jobs dispatched on the branch, read against A5.
- F. Fold the delta into cairn/spec/sync.md, the log entry, CHANGELOG, CONTRIBUTING's feature matrix; a-signal-cancels-a-hung-read reworded.
- G. One squash commit on master once the libraries are released, their pins replaced by versions.

Why IMAP first: Himalaya's host and the spike are its references, its tests run over a loopback server and need no new double, it is the one connector that streams bodies, and the binary oracle covers it best. DAV second: the smallest HTTP connector and the only one with its own loopback server.

Parallel or not: the cargo features make each connector its own compile unit, so the pins of B1 break only the connectors not yet ported, and each is checked on a feature set the others do not build. C1, C2 and C3 run in parallel on disjoint folders; C4 and C5 in parallel after C3, which fixes `google_send`. The controller alone edits Cargo.toml, src/main.rs, src/client.rs, src/throttle.rs, src/error.rs, src/http.rs, src/scripted.rs, src/account.rs, src/sync/submit.rs and src/sync/invitation.rs; an agent needing a line there says so in its report. A and B are sequential.

The oracle. The released binary and the migrated one each run one scenario list on fresh scratch stores and fresh loopback servers. A harness in Rust under tests/ (ignored by default, the released binary named by an environment variable) compares, per step: the exit code; the `--json` output, only the `error` and `sources` texts set aside (src/error.rs: the code is the contract, the message is not); the final store read through io-pimdir's reader (collections, items, flags, body hashes, queue rows, conflicts); the servers' end state and request log. The servers are the ones the suites already use, written in Rust or real: tests/fakedav/mod.rs (extended to CalDAV and to a fault closing the connection after each answer), the scripted SMTP of tests/intents.rs, maddy from the dev shell, Stalwart and Radicale containers locally. No Perl, no Python.

| Scenarios | On |
|---|---|
| Contract with no server: bare run, missing configuration, usage error, `account list`, `json-schema`, an endpoint down, the lock wait and a signal during it | none |
| A first run, then a second that must write nothing | IMAP (maddy, Stalwart), CardDAV, CalDAV |
| A pair, both directions: add, edit, flag, move, delete on each side; a collection created and deleted | two fakedav, two Stalwart |
| Conflicts: both sides edit, `conflict list` and a decision, a duplicate `UID`, a refused write, a forbidden delete | CardDAV, CalDAV |
| Interrupted runs: SIGINT mid-download, SIGKILL mid-run then a rerun, a run killed mid-send | IMAP, SMTP |
| Hand-over: a store the released binary wrote synced by the migrated one, and the reverse, each finding nothing to do | every server above |
| Failure shapes: wrong password, a 429 then a 503, a silent server, a server closing between requests, a truncated listing | fakedav, scripted SMTP, loopback IMAP |

Beyond it: Gmail, Graph, Google Calendar and Google People answer on fixed hosts, so no binary reaches a loopback server for them without a TLS-terminating proxy (question 4). They are held by their scripted unit and driver tests kept by name, the transcripts of A4, and the live jobs.

## 5. Stop criteria

- S1. A test of A1 (688 unit, 156 integration) dropped or renamed without its reason in tasks.md.
- S2. The oracle differs outside the inherited list below, or a CI suite does.
- S3. Connector, seam and host code over 16,863 lines, +15 % of the 14,664 of 46a16d5.
- S4. A behaviour change missing from delta.md; each fix with a test failing on master.
- S5. io-free's allocation rule has no test here; in its place: a body crossing the IMAP host is copied in pieces of 128 KiB at most, and no connector holds whole a body master streamed.
- S6, neverest's own. The two binaries leave a server or a store in different states, or a hand-over reports a hunk: the night stops there, whatever the `--json` says.

Inherited differences, each for CHANGELOG. From pimalaya-stream: an `https://` proxy URL is refused, an invalid first proxy variable fails the connection, credentials that could never authenticate are refused, a proxy URL's credentials are percent-decoded, an explicit port 80 is kept. From io-http's layer: a connection the server closed while it idled is found before the next request, and a read lost on a reused connection is sent again once, on DAV and Google as Graph already did; a write is not (question 2). From the hand-written errors: each message says its own level once, the causes in `sources`; codes and exit codes do not move. By Himalaya's precedent (3.1.0, ruled 2026-12-06) the proxy entries ship as security fixes and the MSRV raise as a plain change, so 1.1.0 (question 3).

## 6. Order and prerequisites

Before the first line: the pins locked once at B1 and moved only between slices; the owner's grant for the branch; questions 1 and 2 ruled, since they shape every host; the io-google switch of io-gmail, io-gcal and io-gpeople before C3 (question 5). Before G: the libraries' v1.0.0, a released neverest taking no git source.

Among the applications, the family plan puts neverest after cardamum and calendula and before carillon and the Android app, and that order serves it: the twins consume io-webdav, io-gpeople, io-gcal and io-msgraph on one kind each (family plan, section 1), so the HTTP host, the `WebdavContext` wiring and the Google error readers are proven there first, before the application where a wrong reading deletes data. To decide once for the three: the fate of a lost DAV write (question 2), the deadlines (question 1), the version the proxy refusals take (question 3). With the Android app neverest shares the io-pimdir seam of section 3, which asks nothing of io-pimdir.

| Change in cairn/changes | Verdict |
|---|---|
| a-signal-cancels-a-hung-read | Park, then reword. Its blocker goes: a host answers its own reads, so it can read in short slices and answer `NetError::Interrupted` on the signal, with no pimalaya-stream release. A behaviour change, so a change of its own after G. |
| jmap-sources (a draft, not active) | Park. Written after G, straight onto io-jmap's `JmapClient` over the HTTP host; its facts are of io-jmap 0.10.0 and must be read again. |
| sources-register-through-io-pimdir | Settle first (question 6): engine files only, no behaviour change. |
| connector-listings-fail-rather-than-shrink | Park. Its DAV 409 test is written after B4 on the new double; its Graph check is live. |
| a-move-into-a-same-id-message-keeps-both | Park. Blocked on imap-codec (no `EMAILID`), the same 2.0.0-alpha.10 on both io-imap branches. |
| the-live-night-findings | Park. Its open task waits on an io-msgraph field and a tenant with Teams. |

## 7. Risks

| Risk | Where | What detects it |
|---|---|---|
| A mail sent twice, or parked though never sent | src/sync/submit.rs:738-773 replaced by `SmtpDataError::Unconfirmed` | tests/intents.rs `a_send_without_a_verdict_is_parked_as_unconfirmed`, `a_run_killed_mid_send_never_sends_the_message_again`; src/sync/submit.rs `a_hang_up_after_the_dot_is_unconfirmed_and_before_it_is_not` |
| A Graph send read as failed when it left, or the reverse | src/msgraph/client/wire.rs, its record now fed by the host | src/sync/submit.rs `a_graph_status_decides_and_silence_after_the_request_is_unconfirmed`; a test failing with the record removed |
| A refusal read as a failure, a gone member as an error | 24 downcasts of library errors in 8 files, 8 arms on `Io` or `Tls` variants that no longer exist | a table test per connector, errors built as the real path builds them; the deletion and refusal scenarios |
| A resend where master sent once, or none where it sent twice | the layer's probe and resend against src/msgraph/client.rs:2359-2477, src/gcal/client.rs:1350, src/gpeople/client.rs:589 | those tests by name; the transcripts of A4; no test of 1.0.0 covers the DAV reconnect, so A adds the fakedav fault first |
| SCRAM-SHA-256 stops authenticating, or four connections share one nonce | src/sasl.rs:52, an empty nonce in an account cloned per connection | io-imap refuses an empty one before writing (`EmptyNonce`); a unit test on two connections; a SCRAM login on Stalwart |
| A body filed under another message | the body pump copied into src/imap/host.rs | src/sync/remote.rs:2730-2751 (`RepeatBody`, `HangUp`, `Refuse`); the body hashes of the oracle |
| A scripted test passing for a wrong reason | src/scripted.rs re-based under a layer that probes | one mutation per rule, the named test failing, as Himalaya's 12 of 12 |
| A host with no deadline blocks for ever, or fails at once on a socket not ready | `NetHost` timeouts are off by default | three deadline tests per host, each failing with its setter removed |
| Checkpoints of 1.0.0 unreadable | the connectors' cursor encoders, not to touch | the hand-over scenarios |
| An API moving under an agent | five libraries took breaking commits on 2026-12-07 | pins moved by the controller only, between slices |

## 8. Cost

About 1.1 unit [E]: IMAP 0.08, SMTP 0.04, the HTTP host and the scripted network 0.08, DAV 0.10, Graph 0.25, Gmail 0.15, Google Calendar 0.07, Google People 0.04, the oracle 0.20, reviews and the fold 0.10. The unit is 28,600 lines rewritten; here about 2,500 lines of 14,664 change and 950 are new, but about 12,000 lines of tests are re-based and the oracle is built from nothing: the cost is in checking. Four to five sessions: A; B; C in one or two; D to F. The REST oracle of question 4 would add two to three.

## Defaults taken on 2026-12-07, to confirm

Taken to apply the plan before the owner ruled, each to confirm: question 1, connect and write deadlines of one minute on every host (src/net.rs `NET_TIMEOUT`); question 2, a DAV write lost on a reused connection is not resent (io-http's rule); question 3, the next version is 1.1.0; question 4, no loopback CONNECT responder; question 5, the Google connectors are ported last, a follow-up slice taking io-google; pimalaya-config stays on crates.io 0.6.0; interruptible reads in slices wait for the change a-signal-cancels-a-hung-read.

## 9. Open questions for the owner

1. Connect and write deadlines. Recommended: every host sets them to its read deadline, as Himalaya does. pimalaya-stream 0.4.1 retried a write not ready for a minute, and `NetHost` does so only under a write timeout, so leaving them off is a regression on macOS and keeps a silent TLS handshake hanging. The other way costs a pimalaya-stream change.
2. A DAV write lost on a closed connection. 1.0.0 runs it again (spec, "A DAV connection survives a server that closes it"); io-http, by the ruling of 2026-12-06, does not. Recommended: follow io-http, the push staying pending and pushed again by the next run (exit 4 in that race), because a landed create sent again reads as a 412. Keeping 1.0.0's rule costs 15 lines and a difference with cardamum and calendula.
3. The version. Recommended: 1.1.0, as ruled for Himalaya. The other reading makes 2.0.0 of three proxy refusals.
4. A binary oracle for the four REST connectors: a loopback responder ending a CONNECT tunnel in TLS under a certificate pinned by `tls.cert` (feasible on paper [E], not tried), and a stateful fake per provider. Recommended: no, two to three sessions for what the kept tests, the transcripts and the live jobs already hold; without it no offline run compares the two binaries on Gmail or Graph.
5. Port the Google connectors after io-gmail, io-gcal and io-gpeople depend on io-google. Recommended: yes; otherwise their three error readers are ported twice, about 0.05 unit and a second review.
6. Land sources-register-through-io-pimdir before the branch. Recommended: yes: it touches engine files the migration leaves alone, so the squash commit stays about hosts, and the oracle then checks its "no behaviour change" against 1.0.0 as well. Parking it costs one more change open across the migration.
7. No Fastmail job exists in neverest's CI, so IMAP, CardDAV and CalDAV never run live through this migration. Recommended: accept it, the containers covering them; a pull-only Fastmail job costs one workflow entry and its secrets.
8. A Gmail send whose write failed on a reused connection. src/sync/submit.rs `gmail_verdict` reads no exchange record, so it parks such a send unconfirmed (no duplicate, a manual unpark), as 1.0.0 did, where a Graph send in the same case stays pending. Recommended: propose apart, feeding `gmail_verdict` the host's exchange record as Graph's `send_mime` reads it; this change keeps 1.0.0's verdict.
