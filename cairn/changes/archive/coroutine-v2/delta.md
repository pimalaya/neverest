---
cairn: delta
change: coroutine-v2
---

# Delta

Every requirement below belongs to cairn/spec/sync.md, the one capability file of the repository. Questions 1 and 2 of proposal.md, section 9, are folded as their defaults of 2026-12-07, to confirm.

## ADDED Requirements

### Requirement: Neverest is an io-free host
Every coroutine of io-imap, io-smtp, io-webdav, io-msgraph, io-gmail, io-gcal and io-gpeople SHALL run on a host of neverest's own, built on pimalaya-stream's `NetHost` and, for HTTP, on io-http's `HttpLayer`, each host implementing the blocking client trait of its library (`ImapClient`, `SmtpClient`, `WebdavClient`, `MsgraphClient`, `GmailClient`, `GcalClient`, `GpeopleClient`). No std client of a family crate SHALL be used in src/; io-oauth's stays in the live suites. A connection SHALL have its own host, owned by its client and never shared between threads. io-pimdir's verbs keep their own coroutine model: neverest's drive loop (src/sync/mod.rs `run_verb_paged`) SHALL answer each remote yield by one blocking call of the connector, inside which the connector runs its io-free coroutines to completion.

#### Scenario: A build with one backend
- GIVEN a build with `--no-default-features --features rustls-ring,imap`
- WHEN it is compiled
- THEN its graph holds one version of each family crate, and no HTTP connector is built

#### Scenario: Four connections of one source
- GIVEN an IMAP source with `connections = 4`
- WHEN a run downloads bodies
- THEN each worker thread drives its own host, and the four share only the source's throttle

### Requirement: Network deadlines
A read asking no deadline SHALL wait 60 seconds at most on IMAP, SMTP, CardDAV and CalDAV, and 30 seconds at most on Gmail, Google Calendar, Google People and Microsoft Graph, as neverest 1.0.0 did. The connect, the TLS handshake and each write SHALL wait 60 seconds at most on every host, where 1.0.0 bounded none of them (question 1, default). A socket operation a signal interrupted SHALL run again, and a socket not ready before its deadline SHALL be asked again for the time left.

#### Scenario: A silent server
- GIVEN an IMAP server that accepts the connection and never greets
- WHEN a source is opened
- THEN the open fails once 60 seconds have passed, and the source is reported unreached

### Requirement: A lost connection ends an IMAP or SMTP session
Once a command failed with an error its library reads as a lost connection (a network failure, a deadline passed, a response cut short or too long), the host SHALL refuse every later command on that session unwritten, until the connector opens a new one, so the late bytes of one command never answer the next.

#### Scenario: A late answer
- GIVEN an IMAP command whose read timed out, the server answering it afterwards
- WHEN the connector runs its next command without reconnecting
- THEN the command is refused unwritten

### Requirement: The HTTP host follows no redirect
The HTTP host SHALL hand a 3xx answer back to the coroutine that asked, and SHALL decide a redirect a coroutine proposes as that coroutine proposes it, having no policy of its own. A DAV discovery answered by a redirect SHALL fail, as it did in 1.0.0, and no credential SHALL follow a redirect.

### Requirement: The SCRAM nonce is drawn for each connection
A connection authenticating with `scram-sha-256` SHALL carry a client nonce of its own, at least 18 octets of printable ASCII without a comma, drawn from a cryptographically secure generator the operating system seeds (rand's thread generator, as io-imap 0.12 drew it) where the connection is opened: the account is resolved once a run and opens several connections, which SHALL NOT share a nonce. An empty nonce SHALL never reach a server.

#### Scenario: Two connections of one source
- GIVEN an IMAP source authenticating with `scram-sha-256` and opening two connections
- WHEN both authenticate
- THEN each sends a nonce of its own

### Requirement: Minimum Rust version
neverest SHALL build on Rust 1.92, the family's single MSRV, and its Cargo.toml SHALL declare it.

## MODIFIED Requirements

### Requirement: Every remote backend is a cargo feature
Its last sentence: neverest's `native-tls`, `rustls-aws`, `rustls-ring` and `vendored` features SHALL forward to pimalaya-stream alone (and `vendored` to io-pimdir and pimalaya-config), the backend crates declaring no TLS feature; no longer to each optional backend crate.

### Requirement: A DAV connection survives a server that closes it
A DAV source's connection is the HTTP host's: one per origin, checked before it is reused and opened again when the server closed it between requests, the discovery already paid for kept. A request that only reads (`PROPFIND`, `REPORT`, `GET`) lost on a reused connection before any octet of its answer SHALL be sent again once on a new connection. A request that writes (`PUT`, `DELETE`, `MOVE`, `MKCOL`, `MKCALENDAR`, `PROPPATCH`) lost that way SHALL NOT be sent again: it fails with its network error, the write is reported rejected and kept in the store, and the next run settles it after listing. No longer: the exchange run again whatever its method on an end of stream.

#### Scenario: A server answering HTTP/1.0
- GIVEN a CardDAV server closing the connection after each answer
- WHEN a source syncs
- THEN every request goes out on a connection the host opened for it, and the run reports as it would on a server keeping the connection

#### Scenario: A create lost as it left
- GIVEN a server closing the connection as a `PUT` arrives
- WHEN the run pushes that create
- THEN the `PUT` is written once, the run exits 3 with the create reported rejected, and the next run finds the member and writes nothing

### Requirement: A Google stream that failed is reopened
A Gmail, Google Calendar or Google People request whose connection failed mid-exchange SHALL leave that connection closed, the next request opening a new one. The rule is the HTTP host's, shared by every HTTP connector; src/throttle.rs `google_send` keeps the pacing and the waits and no longer reopens a stream. A request that only reads, lost on a reused connection before any octet of its answer, SHALL be sent again once on a new connection, where 1.0.0 failed it.

### Requirement: A Graph connection is reused only after a whole answer
The connection is the HTTP host's, kept and reopened by io-http's layer, which probes a reused connection before writing on it, so one the server closed while it idled receives no request. Graph's own rules stay the connector's: a connection idle for more than 60 seconds SHALL be closed before the next request; a `$batch` of gets met by a reused connection already dead SHALL be sent again once, the connector vouching that it only reads; a read that timed out, and a request that creates, sends or moves, SHALL NOT be sent again. What an exchange did on its connection (the request written whole, an answer begun, the stream ended) SHALL be read from the network requests the host answers, no longer from a wrapper around the stream.

### Requirement: A send that may have been delivered is never sent again
Over SMTP, "the data's final `.` was written and flushed and no reply read" SHALL be read from io-smtp's `SmtpDataError::Unconfirmed`, the host answering a write only once its octets went out; no longer by counting the writes of a hand-driven exchange. Over Graph and Gmail the rule is unchanged, the exchange record coming from the HTTP host. The exchange record starts empty at each run of the host, so a request refused before any octet left is never read as written. The text an unconfirmed row keeps after its prefix is the library's message, no contract (io-smtp's `SMTP DATA body sent, reply failed: ...` for `SMTP DATA failed: Reached unexpected EOF ...`). Nothing else of the requirement moves.

### Requirement: A connection goes through the configured proxy
Added to it: a `proxy.url` or a proxy variable naming `https://` SHALL be refused, TLS to the proxy not being spoken; of `all_proxy` and `https_proxy`, the first one set SHALL be the only one read, and a value that is no proxy URL SHALL fail the connection, never fall through to the next variable or to a direct connection; the username and password of a proxy URL SHALL be percent-decoded; credentials that could never authenticate (a SOCKS5 username without a password, an HTTP username holding a colon) SHALL be refused; an error about a proxy URL SHALL show its scheme, host and port only.

#### Scenario: A typo in the environment
- GIVEN `all_proxy=htp://proxy.corp:3128` and an account naming no proxy
- WHEN a source is opened
- THEN it fails naming `all_proxy`, and nothing is connected, directly or otherwise

## REMOVED Requirements

None.
