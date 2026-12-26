---
cairn: delta
change: the-app-catalogue
---

# Delta

Every requirement below belongs to cairn/spec/sync.md.

## ADDED Requirements

None.

## MODIFIED Requirements

### Requirement: A connection goes through the configured proxy
An account SHALL take `proxy.url`, `proxy.username` and `proxy.password` (a secret), and so SHALL every backend table and every `smtp` table, as the sibling CLIs do (pimalaya-config cairn/spec/net.md): `url` a `socks5://`, `socks5h://`, `socks://` or `http://` proxy URL, `password` requiring `username`. Every connection a source opens, its send channel's included, SHALL go through the proxy its own table names, else the account's, else the one the environment names when the connection opens, else none: for an HTTPS target (an implicit TLS endpoint offering `http/1.0`, `http/1.1` or `h2` through ALPN) the first set of `https_proxy`, `HTTPS_PROXY`, `all_proxy` and `ALL_PROXY`, for any other target the first set of `all_proxy` and `ALL_PROXY`. A loopback target, or one `no_proxy` (else `NO_PROXY`) names, SHALL bypass the environment's proxy. Each endpoint's tables SHALL be projected once a run onto the view its connections open with (src/account.rs `net_view`), the decision itself being io-free-hosts' net module's at each connection.

A `proxy.url` or a proxy variable naming `https://` SHALL be refused, TLS to the proxy not being spoken. The first variable set SHALL be the only one read, and a value that is no proxy URL SHALL fail the connection, never fall through to the next variable or to a direct connection. The username and password of a proxy URL SHALL be percent-decoded; credentials that could never authenticate (a SOCKS5 username without a password, an HTTP username holding a colon) SHALL be refused; an error about a proxy URL SHALL show its scheme, host and port only.

#### Scenario: One source through a SOCKS proxy
- GIVEN an account naming `proxy.url = "http://proxy.example.org:3128"` and one source naming `proxy.url = "socks5h://127.0.0.1:1080"`
- WHEN a sync opens the account's sources
- THEN that source connects through the SOCKS proxy and every other through the HTTP one (src/account.rs `the_closest_proxy_wins_and_none_reads_the_environment`)

#### Scenario: A typo in the environment
- GIVEN `all_proxy=htp://proxy.corp:3128` and an account naming no proxy
- WHEN an IMAP source is opened
- THEN it fails naming `all_proxy`, and nothing is connected, directly or otherwise

### Requirement: A Graph connection is reused only after a whole answer
The connection is the HTTP host's, kept and reopened by the io-http layer of the library's session, which probes a reused connection before writing on it, so one the server closed while it idled receives no request. A Graph session SHALL send its next request on the same connection only after an exchange that read a whole answer on a connection the server neither ended nor asked to close, and SHALL close the connections idle for more than 60 seconds before the next request, below the two minutes after which Graph closes one. What an exchange did on its connection (opened it, wrote the request whole, began an answer, met the end of the stream) SHALL be read from the network requests its catalogue's net module answers, from the start of each attempt, a proxy's handshake left out. Any other failure (a read that timed out, a reset, an answer cut short) SHALL drop the connection, so a late answer is never read as the next request's. A request that only reads (a `GET`, a `$batch` of gets) that met a reused connection already dead before any octet of its answer (reset, aborted, broken pipe, end of stream) SHALL be sent again once, on a new connection (RFC 9112 §9.3.1); a read that timed out SHALL NOT be sent again, nor SHALL a request that creates, sends or moves.

#### Scenario: A connection closed while it idled
- **GIVEN** a Graph session whose connection the server closed after its last answer
- **WHEN** the session asks for the next page of a listing
- **THEN** the page is asked again on a new connection and the listing goes on

#### Scenario: A move on a dead connection
- **GIVEN** that session
- **WHEN** it pushes a move
- **THEN** the move fails without being sent again, and the next request opens a new connection

### Requirement: A lost connection ends an IMAP or SMTP session
Once a command failed with an error its library reads as a lost connection (a network failure, a deadline passed, a response cut short or too long), the session SHALL refuse every later command unwritten, until the connector opens a new one, so the late bytes of one command never answer the next.

#### Scenario: A late answer
- GIVEN an IMAP command whose read timed out, the server answering it afterwards
- WHEN the connector runs its next command without reconnecting
- THEN the command is refused unwritten

### Requirement: An account's TLS reaches every endpoint field by field
An account SHALL take a `tls` table, as himalaya does and with its keys (`provider`, `rustls.crypto`, `cert`, `client.cert`, `client.key`; pimalaya-config cairn/spec/net.md), and every `tls` table of its endpoints (sugar, `sources.<name>`, `targets.<name>`) and of their `smtp` channels SHALL take each field it leaves unset from the account's: the provider, the rustls crypto, the trusted certificate, and the client certificate and its key as one unit. A field an endpoint sets SHALL win. The inheritance SHALL hold wherever an endpoint is opened or checked, the namespaced account a run builds included. The type SHALL be pimalaya-config's `TlsConfig`, which every binary reading no extra TLS key shares.

#### Scenario: One CA for every endpoint, one provider overridden
- GIVEN an account naming `tls.provider = "native-tls"` and `tls.cert = "/etc/ca.pem"`, an `imap` source naming `tls.provider = "rustls"` and an `smtp` channel naming no `tls`
- WHEN `neverest --json account check` runs
- THEN the `imap` row's `tls` reads `{provider: "rustls", crypto: null, cert: "/etc/ca.pem", clientCert: null}` and its `smtp` row's `{provider: "native-tls", crypto: null, cert: "/etc/ca.pem", clientCert: null}` (src/config.rs `the_account_tls_is_inherited_field_by_field`)

### Requirement: A path key expands at deserialize, never at a call site
Every path-valued configuration key (`store.root`, every `tls.cert`) SHALL be shell-expanded as pimalaya-config's loader deserializes the file (`toml::load`, the fields marked `shell::expanded`), a named source's included, a leading `~` and every `$VAR` or `${VAR}` alike, as in every Pimalaya CLI, so a value reaching any call site is already resolved. A key SHALL NOT be expanded at the point it is read: one reader forgetting is a lookup for a literal `./~/…` path, which fails naming a file the user never wrote. A variable that is not set SHALL leave the value as written.

An absent optional key SHALL stay absent rather than expanding an empty path, which is what `#[serde(default)]` beside the deserializer buys.

#### Scenario: A certificate under the home directory is found
- GIVEN `imap.tls.cert = "~/ca.pem"`
- WHEN the configuration is loaded
- THEN the certificate path is the one under the user's home directory

#### Scenario: A store under a variable
- GIVEN `store.root = "$HOME/store"`
- WHEN the configuration is loaded
- THEN the store is the one under the user's home directory

### Requirement: Credentials are resolved once per run
A run SHALL resolve every configured secret once, up front, into a runtime account holding the values themselves, and SHALL open every connection from that account. Nothing below that seam may spawn a process to authenticate: a second connection to a side, whether opened eagerly for the connection budget or lazily for a concurrent fetch, SHALL cost a handshake and no credential read.

Resolution SHALL memoize the commands it spawns, keyed on the command as the configuration wrote it, so a configuration naming one password entry from several tables SHALL spawn it once per run rather than once per table.

The key SHALL be the configured shape itself, a shell line or a program with its arguments, compared as written and never across the two: a shell line and the argv spelling that runs it through the platform shell SHALL resolve on their own. Reading one as the other means guessing what a configuration meant, and handing a credential to a field that did not ask for it is the failure that guess would cause.

A credential that fails to resolve SHALL fail its endpoint, not the account: the error SHALL be raised when that endpoint is read, and reported where a source that could not be opened is already reported, so the account's other sources still sync.

The wait SHALL be visible. A credential store answers in seconds when its agent is locked, so the resolution SHALL be reported while it runs, and each spawned command SHALL be logged with the time it took. A command SHALL run on the bootstrap catalogue, lent the terminal when standard input is one, so that it can prompt. Neither the resolved value nor the command arguments SHALL be logged, a command line being free to carry the secret itself.

An account is resolved once and never re-read within a run. This is exact for a one-shot sync and SHALL NOT be relied on by a long-lived caller, which would resolve a new account rather than refresh this one.

#### Scenario: One entry named by four tables
- GIVEN an account whose `imap`, `smtp`, `carddav` and `caldav` tables name one
`password.command`
- WHEN a run resolves it
- THEN the command runs once, whatever connection budget the sources carry

### Requirement: Every remote backend is a cargo feature
Each remote SHALL be gated by a cargo feature named after the configuration table it builds: `imap` for the IMAP backend, `msgraph` for the Microsoft Graph backends, `carddav` for the CardDAV backend, `caldav` for the CalDAV backend, `gpeople` for the Google People backend, `gcal` for the Google Calendar backend, `gmail` for the Gmail backend, `smtp` for the SMTP submission channel.

Backends read from one table SHALL share its feature: `msgraph` covers Graph mail, contacts and calendars, all under the `msgraph` table. CardDAV and CalDAV share one adapter but are two tables, so they take one feature each, as cardamum's `carddav` and calendula's `caldav`: code serving both kinds SHALL build under either feature, and opening a source of one kind only under that kind's. A feature that merely aliases another is not introduced for an older spelling (no `dav`).

All of them SHALL ship in the default feature set, `msgraph` included again: it was held out under `msgraph-waits-for-its-domains` because a Graph account meant mail and nothing said so, and declaring the domain is what lifts that.

A missing backend SHALL surface at runtime, never at build time: every feature combination compiles, the configuration surface stays whole (every source config still parses), and an unavailable backend fails when the source is *opened*, coded `backend-not-built` and naming the cargo feature that builds it; a JMAP source, which no feature opens yet, fails saying so. A build with neither `smtp` nor `msgraph` has no send channel and SHALL warn rather than perform a submit intent. Neverest's `native-tls`, `rustls-aws` and `rustls-ring` features SHALL forward to io-free-hosts alone, and `vendored` to io-pimdir and io-free-hosts, the backend crates declaring no TLS feature.

#### Scenario: A CalDAV source in a CardDAV-only build
- **GIVEN** a build with `carddav` and without `caldav`, and an account with a `caldav` table
- **WHEN** the source is opened
- **THEN** it fails coded `backend-not-built`, naming the `caldav` backend and `--features caldav`

### Requirement: Neverest is an io-free host
Every coroutine of io-imap, io-smtp, io-webdav, io-msgraph, io-gmail, io-gcal and io-gpeople SHALL run on an io-free catalogue (`app!`), through its library's extension traits (`ImapRun`, `ImapBodyRun`, `SmtpRun`, `WebdavRun`, `MsgraphRun`, `GmailRun`, `GcalRun`, `GpeopleRun`) or, for a coroutine they do not list, through `Run::run` and the library session's own `run`. The HTTP and SMTP connections SHALL share one catalogue (src/app.rs: neverest's net module over io-free-hosts' `net::std`, and the env module), IMAP SHALL have its own (src/imap/host.rs: those plus io-imap's tag module and a body module), and the configuration loader and the secret commands SHALL run on a bootstrap catalogue (src/app/boot.rs: fs, env and process modules). No pump loop, no host construction and no proxy decision SHALL be written in src/.

A connection SHALL be one `App`, owned by its client and never shared between threads; a source's pool of connections SHALL be as many `App`, over the one view its endpoint resolved for the run. A streamed IMAP command SHALL lend the sync's storage to the body module for that command alone, so no message body is held whole. io-pimdir's verbs keep their own coroutine model: neverest's drive loop (src/sync/mod.rs `run_verb_paged`) SHALL answer each remote yield by one blocking call of the connector, inside which the connector runs its io-free coroutines to completion.

#### Scenario: A build with one backend
- GIVEN a build with `--no-default-features --features rustls-ring,imap`
- WHEN it is compiled
- THEN its graph holds one version of each family crate, and no HTTP connector is built

#### Scenario: Four connections of one source
- GIVEN an IMAP source with `connections = 4`
- WHEN a run downloads bodies
- THEN each worker thread runs its own `App`, and the four share only the source's view and throttle

## REMOVED Requirements

None.
