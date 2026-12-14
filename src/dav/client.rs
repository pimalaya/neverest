//! # DAV client
//!
//! [`DavClient`] runs io-webdav's coroutines on neverest's [`HttpHost`],
//! behind the same adapter surface as the IMAP and Graph backends, serving
//! CardDAV (RFC 6352) and CalDAV (RFC 4791) alike.
//!
//! One adapter serves both, since they differ only in the home set they
//! discover, the collection they list and a new resource's extension
//! ([`DavKind`]). This is the mutable-content side of the sync, where the ETag
//! and `If-Match` plumbing built for mail is exercised.
//!
//! Three shapes differ from the mail backends: a collection is keyed by its
//! path segment under the home set as served, else by its path (a display name
//! is optional, mutable and free to collide); items resolve at `Full` only, a
//! report carrying no `UID`; flags are known-empty, not unknown.
//!
//! Enumeration is RFC 6578 where the server implements it: a rejected token
//! ([`WebdavSyncCollectionError::InvalidSyncToken`]) gets a fresh full report,
//! and a truncated one (§3.6) is drained from the token it returned.
//!
//! A server implementing none of it refuses with the RFC 3253 §3.6
//! `DAV:supported-report` precondition: such a collection is listed by
//! `PROPFIND`, the same ids and ETags with no token, rather than not synced.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{Read, Write},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use io_free::run::Run;
use io_webdav::{
    client::{WebdavRun, WebdavSession, error::WebdavClientError},
    rfc4791::calendar::{CALDAV, CaldavCalendar, CaldavCalendarPatch},
    rfc4918::{
        WebdavMultistatus, WebdavProperty, collection_id, collection_path,
        follow_redirects::WebdavFollowRedirectsError, propfind::webdav_propfind, resolve_href,
        send::WebdavSendError, typed::WebdavUnreadableEntry,
    },
    rfc6352::addressbook::{CarddavAddressbook, CarddavAddressbookPatch},
    rfc6578::sync_collection::{
        SYNC_COLLECTION, WebdavSyncChange, WebdavSyncCollectionError, WebdavSyncCollectionOptions,
        WebdavSyncDelta,
    },
};
use log::{debug, warn};
use secrecy::SecretString;
use url::Url;

use crate::{
    account::{DavAccount, DavEndpoint},
    client::{EnumEntry, Enumeration, Gone, WrittenItem},
    collection::Collection,
    error::{ErrorCode, names_the_request},
    flag::Flag,
    http::HttpHost,
    kind::{Kind, LinkId},
    throttle::{Request, Throttle},
};

/// How many truncated rounds one enumeration drains before giving up, so a
/// server answering "truncated" forever cannot spin the sync.
const MAX_SYNC_ROUNDS: usize = 32;

/// Which DAV flavour a session speaks: the whole of the protocol difference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DavKind {
    /// CardDAV (RFC 6352): address books of contact cards.
    Card,
    /// CalDAV (RFC 4791): calendars of calendar object resources.
    #[cfg_attr(not(feature = "caldav"), allow(dead_code))]
    Cal,
}

impl DavKind {
    /// The IANA media type of the resources this flavour syncs, recorded as the
    /// pimdir collection's `kind`.
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Card => "text/vcard",
            Self::Cal => "text/calendar",
        }
    }

    /// The item kind whose derivations read those resources.
    fn item_kind(self) -> Kind {
        match self {
            Self::Card => Kind::Vcard,
            Self::Cal => Kind::Ical,
        }
    }

    /// The conventional extension a new resource is named with.
    fn extension(self) -> &'static str {
        match self {
            Self::Card => "vcf",
            Self::Cal => "ics",
        }
    }
}

impl fmt::Display for DavKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Card => write!(f, "CardDAV"),
            Self::Cal => write!(f, "CalDAV"),
        }
    }
}

/// neverest's HTTP host serving WebDAV, over io-webdav's session: the base
/// URL, the credential and what discovery found.
pub type DavHost = HttpHost<WebdavSession>;

/// A live DAV session, scoped to one home set.
pub struct DavClient {
    kind: DavKind,
    inner: DavHost,
    /// The source's back-off, shared by its connections.
    throttle: Arc<Throttle>,
    /// The sync token each collection of the last listing stated (RFC 6578
    /// §4), by key.
    tokens: BTreeMap<String, String>,
}

impl DavClient {
    /// Opens the session and discovers the home set, so a misconfigured URL or
    /// credential fails here rather than at the first enumeration.
    ///
    /// A home set the account names is taken as it is, nothing discovered.
    pub fn connect(account: &DavAccount, throttle: Arc<Throttle>) -> Result<Self> {
        let DavAccount {
            kind,
            endpoint,
            alpn,
            auth,
            net,
        } = account;
        let kind = *kind;
        let server = endpoint.url();
        let session = WebdavSession::new(server.clone(), auth.clone());
        let mut inner = HttpHost::new(net.clone(), alpn.clone(), session);
        inner
            .reach(server)
            .with_context(|| format!("Cannot connect to the {kind} server"))?;
        let mut client = Self {
            kind,
            inner,
            throttle,
            tokens: BTreeMap::new(),
        };

        if configured_home(&mut client.inner.session, kind, endpoint) {
            return Ok(client);
        }

        let home = match kind {
            DavKind::Card => {
                client.op(|dav| dav.app.carddav_addressbook_home_set(&mut dav.session))
            }
            DavKind::Cal => client.op(|dav| dav.app.caldav_calendar_home_set(&mut dav.session)),
        }
        .with_context(|| format!("Cannot discover the {kind} home set"));
        let home = anonymous_hint(auth.as_ref(), home)?;
        debug!("{kind} home set: {home}");

        Ok(client)
    }

    /// The media type of the items this session syncs.
    pub fn media_type(&self) -> &'static str {
        self.kind.media_type()
    }

    /// Runs one WebDAV exchange; the [`Throttle`] resends on 429, 503.
    ///
    /// The host opens a connection the server had closed, and sends a read
    /// lost with a reused connection again once, never a write.
    fn op<T>(
        &mut self,
        run: impl FnMut(&mut DavHost) -> Result<T, WebdavClientError>,
    ) -> Result<T, WebdavClientError> {
        self.send(Request::Idempotent, run)
    }

    /// Runs one WebDAV exchange creating a resource or a collection.
    ///
    /// Sent again on a 429 alone, answered before anything is applied, never on
    /// a 503, after which the resource may exist.
    fn op_create<T>(
        &mut self,
        run: impl FnMut(&mut DavHost) -> Result<T, WebdavClientError>,
    ) -> Result<T, WebdavClientError> {
        self.send(Request::Create, run)
    }

    /// Runs one WebDAV exchange of `request`, as [`op`](Self::op) describes.
    fn send<T>(
        &mut self,
        request: Request,
        mut run: impl FnMut(&mut DavHost) -> Result<T, WebdavClientError>,
    ) -> Result<T, WebdavClientError> {
        let throttle = Arc::clone(&self.throttle);
        throttle.call(
            1,
            || run(&mut self.inner),
            |err| {
                throttle_status(err)
                    .is_some_and(|status| request.retries(status))
                    .then_some(None)
            },
            |body| WebdavClientError::Send(WebdavSendError::HttpStatus { status: 429, body }),
        )
    }

    /// Lists every collection of this session's kind.
    ///
    /// Counts are never reported: DAV has no cheap total. A collection's id is
    /// its key, its display name free to collide, change or be absent; the name
    /// still shows, falling back to the key (often a server's UUID).
    pub fn list_collections(&mut self, _with_counts: bool) -> Result<Vec<Collection>> {
        let kind = self.kind;
        let mut tokens = BTreeMap::new();
        let mut token = |key: &str, token: Option<String>| {
            if let Some(token) = token {
                tokens.insert(key.to_owned(), token);
            }
        };
        let collections: Result<BTreeMap<String, Listed>> = match kind {
            DavKind::Card => self
                .op(|dav| dav.app.carddav_addressbook_list(&mut dav.session))
                .map(|books| {
                    books
                        .into_iter()
                        .map(|book| {
                            let key = listed_key(book.id, &book.href);
                            token(&key, book.sync_token);
                            (key, (book.display_name, None))
                        })
                        .collect()
                }),
            DavKind::Cal => self
                .op(|dav| dav.app.caldav_calendar_list(&mut dav.session))
                .map(|calendars| {
                    calendars
                        .into_iter()
                        .map(|calendar| {
                            let tasks = takes_tasks(&calendar.components);
                            let key = listed_key(calendar.id, &calendar.href);
                            token(&key, calendar.sync_token);
                            (key, (calendar.display_name, tasks))
                        })
                        .collect()
                }),
        }
        .with_context(|| format!("Cannot list the {kind} collections"));
        self.tokens = tokens;
        let auth = self.inner.session.http_auth.as_ref();
        let collections = anonymous_hint(auth, collections)?;

        Ok(collections
            .into_iter()
            .map(|(id, (display, takes_tasks))| Collection {
                name: display
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| id.clone()),
                id,
                total: None,
                unread: None,
                role: None,
                takes_tasks,
            })
            .collect())
    }

    /// The collections of `settled`, by name and checkpoint, whose sync
    /// token in the last listing is that checkpoint (RFC 6578 §4).
    ///
    /// Nothing changed there since, so each stands at it still.
    pub fn quiet_collections(&self, settled: &[(String, String)]) -> Vec<(String, String)> {
        settled
            .iter()
            .filter(|(key, checkpoint)| {
                !checkpoint.is_empty() && self.tokens.get(key) == Some(checkpoint)
            })
            .cloned()
            .collect()
    }

    /// The collection a new item goes to when none is named, by id.
    ///
    /// For CalDAV, the calendar the scheduling inbox names as
    /// `schedule-default-calendar-URL` (RFC 6638 §9.2), if any; CardDAV names
    /// none. A check-only probe: a failed lookup is no default, never an error.
    pub fn default_collection(&mut self) -> Result<Option<String>> {
        if self.kind == DavKind::Card {
            return Ok(None);
        }

        match self.schedule_default_calendar() {
            Ok(id) => Ok(id),
            Err(err) => {
                debug!("no default calendar stated: {err}");
                Ok(None)
            }
        }
    }

    /// Follows the principal's `schedule-inbox-URL` to the inbox's
    /// `schedule-default-calendar-URL`, and keys it as a listing does.
    fn schedule_default_calendar(&mut self) -> Result<Option<String>, WebdavClientError> {
        let principal = self.op(|dav| dav.app.webdav_current_user_principal(&mut dav.session))?;
        let Some(inbox) = self.propfind_href(principal.path(), SCHEDULE_INBOX_URL)? else {
            return Ok(None);
        };
        let Some(calendar) = self.propfind_href(&inbox, SCHEDULE_DEFAULT_CALENDAR_URL)? else {
            return Ok(None);
        };
        let Some(home) = &self.inner.session.calendar_home_set else {
            return Ok(None);
        };
        Ok(collection_key(home.path(), &calendar))
    }

    /// The path of the href a `Depth: 0` PROPFIND of `path` states for
    /// `prop`, asked on the session's own origin ([`stated_path`]).
    fn propfind_href(
        &mut self,
        path: &str,
        prop: WebdavProperty,
    ) -> Result<Option<String>, WebdavClientError> {
        let props = [prop];
        let multistatus = self.op(|dav| {
            let HttpHost { app, session } = dav;
            let found = app.run(|io| {
                session.run(io, async |http, base_url, http_auth, user_agent| {
                    let propfind = webdav_propfind::<WebdavMultistatus, _>(
                        http, base_url, http_auth, user_agent, path, 0, &props,
                    );
                    propfind.await
                })
            });
            Ok(found?)
        })?;
        let base = self.inner.session.base_url.clone();
        Ok(multistatus
            .responses
            .iter()
            .find_map(|entry| entry.text(prop))
            .and_then(|href| stated_path(&base, href)))
    }

    /// Creates a collection, named after the collection key.
    pub fn create_collection(&mut self, collection: &str) -> Result<()> {
        self.create_collection_named(collection, collection)
    }

    /// Creates the collection keyed `collection` (its path segment) and
    /// displayed as `name`.
    pub fn create_collection_named(&mut self, collection: &str, name: &str) -> Result<()> {
        let kind = self.kind;
        let name = Some(name.to_owned());

        match kind {
            DavKind::Card => {
                let book = CarddavAddressbook {
                    id: collection.to_owned(),
                    display_name: name,
                    ..Default::default()
                };
                self.op_create(|dav| dav.app.carddav_addressbook_create(&mut dav.session, &book))
            }
            DavKind::Cal => {
                let calendar = CaldavCalendar {
                    id: collection.to_owned(),
                    display_name: name,
                    ..Default::default()
                };
                self.op_create(|dav| dav.app.caldav_calendar_create(&mut dav.session, &calendar))
            }
        }
        .with_context(|| format!("Cannot create the {kind} collection {collection}"))
    }

    /// Displays the collection keyed `collection` as `name`, its key kept:
    /// a `PROPPATCH` of `DAV:displayname` alone.
    pub fn rename_collection(&mut self, collection: &str, name: &str) -> Result<()> {
        let kind = self.kind;
        let name = Some(name.to_owned());

        match kind {
            DavKind::Card => {
                let patch = CarddavAddressbookPatch {
                    id: collection.to_owned(),
                    display_name: Some(name),
                    description: None,
                    color: None,
                };
                self.op(|dav| dav.app.carddav_addressbook_update(&mut dav.session, &patch))
            }
            DavKind::Cal => {
                let patch = CaldavCalendarPatch {
                    id: collection.to_owned(),
                    display_name: Some(name),
                    description: None,
                    color: None,
                    tz: None,
                };
                self.op(|dav| dav.app.caldav_calendar_update(&mut dav.session, &patch))
            }
        }
        .with_context(|| format!("Cannot rename the {kind} collection {collection}"))
    }

    /// Deletes a collection.
    pub fn delete_collection(&mut self, collection: &str) -> Result<()> {
        let kind = self.kind;

        match kind {
            DavKind::Card => self.op(|dav| {
                dav.app
                    .carddav_addressbook_delete(&mut dav.session, collection)
            }),
            DavKind::Cal => {
                self.op(|dav| dav.app.caldav_calendar_delete(&mut dav.session, collection))
            }
        }
        .with_context(|| format!("Cannot delete the {kind} collection {collection}"))
    }

    /// Enumerates through `sync-collection`, its token the engine's checkpoint.
    ///
    /// RFC 6578 is an extension: a collection refused with the RFC 3253 §3.6
    /// `DAV:supported-report` precondition is listed instead, its checkpoint
    /// empty, which reads back as no cursor.
    pub fn enumerate(&mut self, collection: &str, cursor: Option<&[u8]>) -> Result<Enumeration> {
        if !has_sync_collection(self.reports(collection)) {
            debug!(
                "{} server advertises no `sync-collection` for {collection}, listing it",
                self.kind
            );
            return self
                .list(collection)
                .with_context(|| format!("Cannot list {collection}"));
        }

        let token = cursor
            .filter(|cursor| !cursor.is_empty())
            .map(String::from_utf8_lossy)
            .map(String::from);

        match self.sync(collection, token.as_deref()) {
            Ok(enumeration) => Ok(enumeration),
            Err(err) if is_invalid_sync_token(&err) => {
                warn!(
                    "{} sync token rejected for {collection}, enumerating in full",
                    self.kind
                );
                self.sync(collection, None)
                    .with_context(|| format!("Cannot enumerate {collection} in full"))
            }
            Err(err) if err.is_unsupported_report() => {
                debug!(
                    "{} server has no `sync-collection`, listing {collection} instead",
                    self.kind
                );
                self.list(collection)
                    .with_context(|| format!("Cannot list {collection}"))
            }
            Err(err) => {
                Err(anyhow::Error::new(err).context(format!("Cannot enumerate {collection}")))
            }
        }
    }

    /// The reports the server advertises for a collection.
    ///
    /// Read from the `supported-report-set` io-webdav caches while listing,
    /// under the id [`webdav_id`] gives the key.
    fn reports(&self, collection: &str) -> Option<&BTreeSet<String>> {
        let id = webdav_id(collection);
        match self.kind {
            DavKind::Card => self.inner.session.addressbook_reports.get(&id),
            DavKind::Cal => self.inner.session.calendar_reports.get(&id),
        }
    }

    /// One `sync-collection` REPORT, or the `PROPFIND` listing standing in for
    /// it under [`WebdavSyncCollectionOptions::fallback`].
    fn sync_collection(
        &mut self,
        collection: &str,
        token: Option<&str>,
        opts: WebdavSyncCollectionOptions,
    ) -> Result<WebdavSyncDelta, WebdavClientError> {
        match self.kind {
            DavKind::Card => self.op(|dav| {
                dav.app
                    .carddav_card_sync(&mut dav.session, collection, token, opts)
            }),
            DavKind::Cal => self.op(|dav| {
                dav.app
                    .caldav_item_sync(&mut dav.session, collection, token, opts)
            }),
        }
    }

    /// One full `PROPFIND` listing, for a server with no `sync-collection`.
    ///
    /// No token, so every run lists it whole; truncated or naming a member
    /// with an error, it is incomplete. Not the query report: its filter
    /// parses every resource, one unparsable failing all.
    fn list(&mut self, collection: &str) -> Result<Enumeration, WebdavClientError> {
        let opts = WebdavSyncCollectionOptions { fallback: true };
        let mut delta = self.sync_collection(collection, None, opts)?;
        self.keep_members(collection, &mut delta);

        let listing = listed(delta);
        if listing.truncated {
            warn!(
                "{} server truncated the listing of {collection}, reconciling as a delta",
                self.kind
            );
        }
        self.warn_errored(collection, &listing.errored);

        Ok(listing)
    }

    /// The URL `collection` is requested at, its members' hrefs checked
    /// against it; `None` while the home set is unknown.
    fn collection_url(&self, collection: &str) -> Option<Url> {
        let home = match self.kind {
            DavKind::Card => self.inner.session.addressbook_home_set.as_ref(),
            DavKind::Cal => self.inner.session.calendar_home_set.as_ref(),
        }?;
        match collection.contains("://") {
            true => Url::parse(collection).ok(),
            false => resolve_href(home, &collection_path(home.path(), collection)),
        }
    }

    /// Keeps the rows of `delta` naming a member of `collection`, warning
    /// of every other one.
    ///
    /// Stalwart lists a sibling book's tombstone in a book's delta: keyed by
    /// its last segment, it removed the same-named member of this book.
    fn keep_members(&self, collection: &str, delta: &mut WebdavSyncDelta) {
        let Some(url) = self.collection_url(collection) else {
            return;
        };
        let kind = self.kind;
        let member = |href: &str| {
            let member = is_member(&url, href);
            if !member {
                warn!("{kind} server listed {href} outside {collection} in its listing, skipped");
            }
            member
        };
        delta.changed.retain(|change| member(&change.href));
        delta.vanished.retain(|href| member(href));
        delta.unreadable.retain(|row| member(&row.href));
    }

    /// Warns of the members `collection`'s listing named with an error.
    fn warn_errored(&self, collection: &str, errored: &[(String, Option<u16>)]) {
        for (id, status) in errored {
            warn!(
                "{} server listed {id} of {collection} with status {status:?}, \
                 reconciling as a delta",
                self.kind
            );
        }
    }

    /// One enumeration, draining every truncated round into a single result.
    ///
    /// A listing still truncated, or naming a member with an error, is
    /// incomplete, lest a member read as deleted (RFC 6578 §3.6); with an
    /// error its checkpoint stays put, the token being past that change.
    fn sync(
        &mut self,
        collection: &str,
        token: Option<&str>,
    ) -> Result<Enumeration, WebdavClientError> {
        let mut rounds = SyncRounds::new(token);

        for _ in 0..MAX_SYNC_ROUNDS {
            let mut delta =
                self.sync_collection(collection, rounds.token.as_deref(), Default::default())?;
            self.keep_members(collection, &mut delta);

            if !rounds.take(delta) {
                break;
            }
        }

        let enumeration = rounds.finish();
        if enumeration.truncated {
            warn!(
                "{} server truncated the listing of {collection}, reconciling as a delta",
                self.kind
            );
        }
        self.warn_errored(collection, &enumeration.errored);

        Ok(enumeration)
    }

    /// Batch-fetches bodies in one multiget round-trip, routing each into the
    /// sink the caller opens for it.
    ///
    /// Answers the ids the server said are gone (404, 410), named by
    /// [`href_id`] as the enumeration names members; any other unreadable row
    /// stays unanswered, for the caller's lone read to report.
    pub fn fetch_bodies<S: Write>(
        &mut self,
        collection: &str,
        ids: &[&str],
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let kind = self.kind;
        let (objects, unreadable) = match kind {
            DavKind::Card => self
                .op(|dav| {
                    dav.app
                        .carddav_card_multiget(&mut dav.session, collection, ids)
                })
                .map(|ok| {
                    let cards = ok
                        .cards
                        .into_iter()
                        .map(|card| (href_id(&card.href), card.etag, card.data))
                        .collect::<Vec<_>>();
                    (cards, ok.unreadable)
                }),
            DavKind::Cal => self
                .op(|dav| {
                    dav.app
                        .caldav_item_multiget(&mut dav.session, collection, ids)
                })
                .map(|ok| {
                    let items = ok
                        .items
                        .into_iter()
                        .map(|item| (href_id(&item.href), item.etag, item.data))
                        .collect::<Vec<_>>();
                    (items, ok.unreadable)
                }),
        }
        .with_context(|| format!("Cannot fetch {kind} bodies from {collection}"))?;

        for (id, etag, data) in objects {
            let mut sink = open(&id)?;
            sink.write_all(&data)?;

            done(&id, etag.as_deref(), sink)?;
        }

        let mut gone = Vec::new();
        for entry in unreadable {
            match multiget_gone(&entry) {
                Some(id) => gone.push(id),
                None => debug!(
                    "{kind} multiget of {collection} could not read {} (status {:?})",
                    entry.href, entry.status,
                ),
            }
        }

        Ok(gone)
    }

    /// Streams one resource's raw bytes, returning the ETag they correspond to.
    ///
    /// A resource the server answers missing (404, 410) fails with [`Gone`]:
    /// a member every read finds missing is owed nothing more in the run,
    /// rather than failing its collection's fetch in every run.
    pub fn get_item_stream(
        &mut self,
        collection: &str,
        id: &str,
        mut sink: impl Write,
    ) -> Result<Option<String>> {
        let (data, etag) = match self.read(collection, id) {
            Ok(read) => read,
            Err(err) if is_gone(&err) => {
                return Err(anyhow::Error::new(err).context(Gone(format!("{id} in {collection}"))));
            }
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context(format!("Cannot read {id} in {collection}"))
                );
            }
        };

        sink.write_all(&data)?;

        Ok(etag)
    }

    /// Creates a resource, addressed by the item's `UID`.
    ///
    /// The minted part of the key joins it where there is one, so a second copy
    /// of that `UID` never lands on the href its twin holds.
    pub fn add_item_stream(
        &mut self,
        collection: &str,
        mut source: impl Read,
        link: LinkId<'_>,
    ) -> Result<WrittenItem> {
        let mut body = Vec::new();
        source.read_to_end(&mut body)?;

        let id = resource_id(self.kind, link, &body);

        self.create(collection, &id, body)
            .with_context(|| format!("Cannot create {id} in {collection}"))
    }

    /// Replaces a resource in place, conditionally on the last-synced ETag.
    ///
    /// A server whose copy moved since rejects the write rather than losing the
    /// other edit, which is what the engine's conflict path waits for.
    pub fn update_item_stream(
        &mut self,
        collection: &str,
        id: &str,
        mut source: impl Read,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        let mut body = Vec::new();
        source.read_to_end(&mut body)?;

        let updated = match self.kind {
            DavKind::Card => self
                .op(|dav| {
                    dav.app.carddav_card_update(
                        &mut dav.session,
                        collection,
                        id,
                        body.clone(),
                        if_match,
                    )
                })
                .map(|updated| updated.etag),
            DavKind::Cal => self
                .op(|dav| {
                    dav.app.caldav_item_update(
                        &mut dav.session,
                        collection,
                        id,
                        body.clone(),
                        if_match,
                    )
                })
                .map(|updated| updated.etag),
        };

        updated.with_context(|| format!("Cannot update {id} in {collection}"))
    }

    /// Deletes a resource, conditionally on the last-synced ETag.
    ///
    /// A resource already gone (404, 410) is deleted: pushes are at least
    /// once, and a create delivered by a move took the member it superseded
    /// along before that member's delete is pushed (pimdir SYNC §4).
    pub fn delete_item(
        &mut self,
        collection: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        match self.delete(collection, id, if_match) {
            Err(err) if is_gone(&err) => {
                debug!("{id} is already gone from {collection}: {err}");
                Ok(())
            }
            deleted => deleted.with_context(|| format!("Cannot delete {id} from {collection}")),
        }
    }

    /// Moves resources between collections.
    ///
    /// Each goes by `MOVE` ([`move_item`](Self::move_item)): Fastmail refuses a
    /// create while the source holds the `UID`. Else it is re-created at the
    /// target, the source deleted once that is accepted.
    pub fn move_items(&mut self, from: &str, to: &str, ids: &[&str]) -> Result<()> {
        for id in ids {
            if self.move_item(from, to, id, None)?.is_some() {
                continue;
            }

            let (data, etag) = self
                .read(from, id)
                .with_context(|| format!("Cannot read {id} for a move"))?;

            self.create(to, id, data)
                .with_context(|| format!("Cannot create {id} in {to}"))?;

            self.delete(from, id, etag.as_deref())
                .with_context(|| format!("Cannot delete the moved {id} from {from}"))?;
        }

        Ok(())
    }

    /// Moves one resource into `to` server side, keeping its id (WebDAV
    /// `MOVE`, RFC 4918 §9.9, `Overwrite: F`), gated on `if_match`.
    ///
    /// Answers the moved resource and its ETag, or `None` when the server
    /// cannot move it: CardDAV, a 405, 501 or 404 (Google's for a held member,
    /// pimdir SYNC §4). Other refusals err, [`is_duplicate_uid`] among them.
    pub fn move_item(
        &mut self,
        from: &str,
        to: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<Option<WrittenItem>> {
        if !moves_server_side(self.kind) {
            return Ok(None);
        }

        match self.op_create(|dav| {
            dav.app
                .caldav_item_move(&mut dav.session, from, id, to, if_match)
        }) {
            Ok(moved) => Ok(Some(WrittenItem {
                id: served_segment(&moved.href).to_owned(),
                revision: moved.etag,
            })),
            Err(err) if is_unsupported_move(&err) => {
                debug!("{} server cannot move {id} from {from}: {err}", self.kind);
                Ok(None)
            }
            Err(err) => {
                Err(anyhow::Error::new(err)
                    .context(format!("Cannot move {id} from {from} into {to}")))
            }
        }
    }

    /// Rejected: DAV has no flags.
    ///
    /// The enumeration reports every member known-empty, and a flag kept only
    /// in the store is never pushed, the flag right withheld for non-mail
    /// kinds.
    pub fn update_flags(&mut self, _ids: &[&str], _add: &[Flag], _remove: &[Flag]) -> Result<()> {
        bail!("{} has no flags (store not supported)", self.kind)
    }

    /// Reads one resource's raw bytes and the ETag they correspond to.
    fn read(
        &mut self,
        collection: &str,
        id: &str,
    ) -> Result<(Vec<u8>, Option<String>), WebdavClientError> {
        match self.kind {
            DavKind::Card => self
                .op(|dav| dav.app.carddav_card_read(&mut dav.session, collection, id))
                .map(|card| (card.data, card.etag)),
            DavKind::Cal => self
                .op(|dav| dav.app.caldav_item_read(&mut dav.session, collection, id))
                .map(|item| (item.data, item.etag)),
        }
    }

    /// Creates one resource under the given name, reporting what the server
    /// assigned it.
    fn create(
        &mut self,
        collection: &str,
        id: &str,
        body: Vec<u8>,
    ) -> Result<WrittenItem, WebdavClientError> {
        match self.kind {
            DavKind::Card => self
                .op_create(|dav| {
                    dav.app
                        .carddav_card_create(&mut dav.session, collection, id, body.clone())
                })
                .map(|created| WrittenItem {
                    id: served_segment(&created.href).to_owned(),
                    revision: created.etag,
                }),
            DavKind::Cal => self
                .op_create(|dav| {
                    dav.app
                        .caldav_item_create(&mut dav.session, collection, id, body.clone())
                })
                .map(|created| WrittenItem {
                    id: served_segment(&created.href).to_owned(),
                    revision: created.etag,
                }),
        }
    }

    /// Deletes one resource, conditionally on an ETag.
    fn delete(
        &mut self,
        collection: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<(), WebdavClientError> {
        match self.kind {
            DavKind::Card => self.op(|dav| {
                dav.app
                    .carddav_card_delete(&mut dav.session, collection, id, if_match)
            }),
            DavKind::Cal => self.op(|dav| {
                dav.app
                    .caldav_item_delete(&mut dav.session, collection, id, if_match)
            }),
        }
    }
}

/// Takes the home set `endpoint` names into `session`, if any: a configured
/// home set is where the session lists, nothing discovered.
fn configured_home(session: &mut WebdavSession, kind: DavKind, endpoint: &DavEndpoint) -> bool {
    let DavEndpoint::Home(home) = endpoint else {
        return false;
    };

    match kind {
        DavKind::Card => session.addressbook_home_set = Some(home.clone()),
        DavKind::Cal => session.calendar_home_set = Some(home.clone()),
    }
    debug!("{kind} home set, as configured: {home}");
    true
}

/// The path alone of `href`, stated in an answer from `base`: a URL on another
/// origin is asked on `base`'s, the credential never leaving it.
fn stated_path(base: &Url, href: &str) -> Option<String> {
    resolve_href(base, href).map(|url| url.path().to_owned())
}

/// Whether a resource of `kind` moves server side: io-webdav moves no card.
fn moves_server_side(kind: DavKind) -> bool {
    kind == DavKind::Cal
}

/// The id ([`href_id`]) of a member a multiget answered missing (404, 410);
/// `None` for any other unreadable row, left unanswered.
fn multiget_gone(entry: &WebdavUnreadableEntry) -> Option<String> {
    matches!(entry.status, Some(404 | 410)).then(|| href_id(&entry.href))
}

/// The rounds of one `sync-collection` enumeration, drained into a single
/// result.
///
/// A listing still truncated, or naming a member with an error, is
/// incomplete, lest a member read as deleted (RFC 6578 §3.6); with an error
/// its checkpoint stays put, the token being past that change.
struct SyncRounds {
    /// Whether the enumeration started from no token: a whole listing.
    first: bool,
    /// The checkpoint it started from.
    start: Vec<u8>,
    /// The token the next round asks from.
    token: Option<String>,
    items: Vec<EnumEntry>,
    vanished: Vec<String>,
    errored: Vec<(String, Option<u16>)>,
    truncated: bool,
}

impl SyncRounds {
    /// The rounds of an enumeration from `token`, `None` for a first one.
    fn new(token: Option<&str>) -> Self {
        Self {
            first: token.is_none(),
            start: token.unwrap_or_default().as_bytes().to_vec(),
            token: token.map(String::from),
            items: Vec::new(),
            vanished: Vec::new(),
            errored: Vec::new(),
            truncated: false,
        }
    }

    /// Folds the answer of one round in, answering whether another round is
    /// owed: the answer was truncated and carries the token to drain it from.
    fn take(&mut self, delta: WebdavSyncDelta) -> bool {
        self.errored.extend(errored(&delta));
        self.items.extend(delta.changed.into_iter().map(entry));
        self.vanished
            .extend(delta.vanished.iter().map(|href| href_id(href)));
        self.truncated = delta.truncated;

        if self.truncated && delta.sync_token.is_none() {
            return false;
        }
        self.token = delta.sync_token;
        self.truncated
    }

    /// The enumeration the rounds taken make.
    fn finish(self) -> Enumeration {
        let checkpoint = match self.errored.is_empty() {
            true => self.token.unwrap_or_default().into_bytes(),
            false => self.start,
        };

        Enumeration {
            items: self.items,
            vanished: self.vanished,
            complete: self.first && !self.truncated && self.errored.is_empty(),
            truncated: self.truncated,
            errored: self.errored,
            checkpoint: Some(checkpoint),
            ..Default::default()
        }
    }
}

/// The enumeration one `PROPFIND` listing `delta` makes: no token, so every
/// run lists it whole; truncated or naming an errored member, it is incomplete.
fn listed(delta: WebdavSyncDelta) -> Enumeration {
    let errored = errored(&delta);

    Enumeration {
        items: delta.changed.into_iter().map(entry).collect(),
        vanished: Vec::new(),
        complete: !delta.truncated && errored.is_empty(),
        truncated: delta.truncated,
        errored,
        checkpoint: Some(Vec::new()),
        ..Default::default()
    }
}

/// The scheduling inbox of a principal (RFC 6638 §2.2.1).
const SCHEDULE_INBOX_URL: WebdavProperty = WebdavProperty {
    ns: CALDAV,
    local: "schedule-inbox-URL",
};

/// The calendar a scheduling inbox files new invitations in (RFC 6638
/// §9.2).
const SCHEDULE_DEFAULT_CALENDAR_URL: WebdavProperty = WebdavProperty {
    ns: CALDAV,
    local: "schedule-default-calendar-URL",
};

/// The key a listing gives the collection at `path` under the home set `home`,
/// as [`listed_key`] keys a calendar.
///
/// Its last segment directly under the home set, as served, else its path with
/// a leading slash (Google lists calendars as `/caldav/v2/<calendar>/events/`).
fn collection_key(home: &str, path: &str) -> Option<String> {
    let key = listed_key(collection_id(home, path), path);
    (!key.trim_matches('/').is_empty()).then_some(key)
}

/// The key of the collection io-webdav lists as `id` at `href`: a path id
/// as it stands, else the href's last segment as the server served it.
///
/// io-webdav decodes that segment (`My%20Cal` read as `My Cal`), as it
/// reads a raw `My Cal` another server serves: the segment is the key
/// io-webdav 0.9.1 gave, so no store key moves and the two stay apart.
fn listed_key(id: String, href: &str) -> String {
    match id.starts_with('/') {
        true => id,
        false => served_segment(href).to_owned(),
    }
}

/// The id io-webdav lists the collection keyed `key` under, keying its cache.
///
/// A segment is decoded as its listing decodes one, any other key kept.
fn webdav_id(key: &str) -> String {
    match key.contains(['/', '?', '#']) {
        true => key.to_owned(),
        false => collection_id("", key),
    }
}

/// The last path segment of `href` as served, query and fragment dropped.
///
/// It is the id io-webdav 0.9.1 read from an href, before it decoded one.
fn served_segment(href: &str) -> &str {
    let path = href.split(['?', '#']).next().unwrap_or(href);
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

/// One changed member of a `sync-collection` delta as an enumeration entry.
fn entry(change: WebdavSyncChange) -> EnumEntry {
    EnumEntry {
        id: href_id(&change.href),
        flags: BTreeSet::new(),
        revision: change.etag,
        meta: None,
    }
}

/// The members `delta` listed with an error, each named by [`href_id`] as the
/// enumeration names members, with its status.
fn errored(delta: &WebdavSyncDelta) -> Vec<(String, Option<u16>)> {
    delta
        .unreadable
        .iter()
        .map(|row| (href_id(&row.href), row.status))
        .collect()
}

/// The addressing id of a member href: its last non-empty path segment, in the
/// one spelling [`canonical_segment`] gives.
///
/// A server may spell octets literally or encoded: Stalwart lists
/// `urn:uuid:x.vcf` as `urn%3Auuid%3Ax.vcf`, which once read as a second
/// resource and duplicated the item.
fn href_id(href: &str) -> String {
    let segment = href
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(href);
    canonical_segment(segment)
}

/// Whether `href` names a member of the collection at `collection`: its
/// parent path is the collection's, segment by segment, every escape decoded.
///
/// An href no URL parses is kept, as the listing named it.
fn is_member(collection: &Url, href: &str) -> bool {
    let Some(href) = resolve_href(collection, href) else {
        return true;
    };
    let segments = |url: &Url| -> Vec<Vec<u8>> {
        url.path()
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(decoded_segment)
            .collect()
    };
    let mut parent = segments(&href);
    parent.pop();
    parent == segments(collection)
}

/// The bytes a path segment spells, every escape decoded.
fn decoded_segment(segment: &str) -> Vec<u8> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%')
            .then(|| segment.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                i += 3;
            }
            None => {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
    }
    decoded
}

/// One spelling for a segment: an encoded unreserved octet decoded (RFC 3986
/// §6.2.2.2), a literal `:` encoded, every escape upper case.
///
/// A colon in a relative reference's first segment reads as a scheme (RFC 3986
/// §4.2): io-webdav got a 404 reading `urn:uuid:x.vcf` back. Other escapes
/// (`/`, space) stay encoded, decoding would name another resource.
fn canonical_segment(segment: &str) -> String {
    let mut canonical = String::with_capacity(segment.len());
    let mut rest = segment;
    while let Some(char) = rest.chars().next() {
        let escaped = rest
            .strip_prefix('%')
            .and_then(|tail| tail.get(..2))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (char, escaped) {
            (_, Some(byte)) => {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    canonical.push(char::from(byte));
                } else {
                    canonical.push_str(&format!("%{byte:02X}"));
                }
                rest = &rest[3..];
            }
            (':', None) => {
                canonical.push_str("%3A");
                rest = &rest[1..];
            }
            (char, None) => {
                canonical.push(char);
                rest = &rest[char.len_utf8()..];
            }
        }
    }
    canonical
}

/// The resource name a new item is created under: `UID`, mint, extension.
///
/// The body fallback is only for an item stating no identity at all: a minted
/// key states one its twin already took, and a colliding `PUT` is not refused
/// but applied to the resource already there, losing it and reporting success.
fn resource_id(kind: DavKind, link: LinkId<'_>, body: &[u8]) -> String {
    let extension = kind.extension();
    let hint = link.hint.map(str::trim).filter(|hint| !hint.is_empty());

    let name = match (hint, link.mint) {
        (Some(uid), None) => sanitize(uid),
        (Some(uid), Some(mint)) => format!("{}-{}", sanitize(uid), sanitize(mint)),
        (None, Some(mint)) => sanitize(mint),
        (None, None) => {
            let link = kind.item_kind().parse_body(body, body.len() as u64).link_id;
            sanitize(link.0.trim_start_matches("hash:"))
        }
    };

    format!("{name}.{extension}")
}

/// Keeps a `UID` addressable as one path segment.
///
/// A `UID` is free-form and may carry a `/` or a space, which no URL path
/// survives. A `:` stays, encoded as [`canonical_segment`] spells it, so a
/// `urn:uuid:` stays recognisable.
fn sanitize(uid: &str) -> String {
    uid.chars()
        .map(|char| match char {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => String::from(char),
            ':' => String::from("%3A"),
            _ => String::from('-'),
        })
        .collect()
}

/// The HTTP status an exchange failed with, wherever it surfaces.
///
/// [`Request::retries`] reads 429, or 503 for an idempotent exchange (RFC 9110
/// §15.6.4), as a throttle; io-webdav keeps no `Retry-After`, so the wait is
/// neverest's back-off.
fn throttle_status(err: &WebdavClientError) -> Option<u16> {
    refused(err).map(|(status, _)| status)
}

/// The status and body of an answer that refused an exchange, wherever
/// io-webdav surfaces it.
fn refused(err: &WebdavClientError) -> Option<(u16, &str)> {
    match err {
        WebdavClientError::Send(WebdavSendError::HttpStatus { status, body })
        | WebdavClientError::WebdavSyncCollection(WebdavSyncCollectionError::Send(
            WebdavSendError::HttpStatus { status, body },
        ))
        | WebdavClientError::WebdavFollowRedirects(WebdavFollowRedirectsError::HttpStatus {
            status,
            body,
        }) => Some((*status, body)),
        _ => None,
    }
}

/// The code of a DAV refusal in an error chain.
///
/// A 507 or `quota-not-exceeded` (RFC 4331 §6) is `quota-exceeded`, a 429 past
/// the waits `rate-limited`, a 403 naming `need-privileges` (RFC 3744 §7.1.1)
/// or nothing `permission-denied`, any other a failed precondition.
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    let (status, body) = refused(cause.downcast_ref::<WebdavClientError>()?)?;

    match status {
        _ if body.contains("quota-not-exceeded") => Some(ErrorCode::QuotaExceeded),
        507 => Some(ErrorCode::QuotaExceeded),
        429 => Some(ErrorCode::RateLimited),
        403 if body.contains("need-privileges") || !names_precondition(body) => {
            Some(ErrorCode::PermissionDenied)
        }
        _ => None,
    }
}

/// Whether a DAV answer in an error chain refused the change as it stands.
///
/// A status naming the request ([`names_the_request`]), a failed precondition
/// (RFC 4791 §5.3.2) or a forbidden write (pimdir SYNC §4); a duplicate `UID`
/// is caught before, with its own report entry.
pub(crate) fn refuses(cause: &(dyn std::error::Error + 'static)) -> bool {
    cause
        .downcast_ref::<WebdavClientError>()
        .and_then(refused)
        .is_some_and(|(status, _)| names_the_request(status))
}

/// Whether a refusal's body is a `DAV:error` element, which names the
/// precondition the request failed (RFC 4918 §16).
fn names_precondition(body: &str) -> bool {
    body.contains(":error") || body.contains("<error")
}

/// A listed collection's display name, and whether it takes tasks.
type Listed = (Option<String>, Option<bool>);

/// `result`, a 401 answered to a session with no `auth` saying so: the
/// server asks for credentials the account never configured.
fn anonymous_hint<T>(auth: Option<&SecretString>, result: Result<T>) -> Result<T> {
    match result {
        Err(err) if auth.is_none() && answered_401(&err) => {
            Err(err
                .context("The server asks for credentials, and the account configures no `auth`"))
        }
        result => result,
    }
}

/// Whether a request in an error chain was answered 401.
fn answered_401(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<WebdavClientError>())
        .any(|err| http_status(err) == Some(401))
}

/// The status a plain request failed with, as io-webdav surfaces a non-2xx
/// answer to anything but a report.
fn http_status(err: &WebdavClientError) -> Option<u16> {
    match err {
        WebdavClientError::Send(WebdavSendError::HttpStatus { status, .. }) => Some(*status),
        _ => None,
    }
}

/// Whether a `MOVE` was answered as one the server cannot do (pimdir SYNC §4).
///
/// Not allowed (405), not implemented (501), or not found (404), Google's
/// answer for a member it holds; a duplicate `UID` is never one of these.
fn is_unsupported_move(err: &WebdavClientError) -> bool {
    matches!(http_status(err), Some(405 | 501 | 404))
}

/// Whether a request found its resource gone (404, 410).
fn is_gone(err: &WebdavClientError) -> bool {
    matches!(http_status(err), Some(404 | 410))
}

/// Whether a write was refused for `no-uid-conflict` (RFC 4791 §5.3.2, RFC
/// 6352 §6.3.2), the collection already holding that `UID`.
///
/// The error crosses the client seam as an [`anyhow::Error`], so the typed
/// refusal is read back out of its chain.
pub fn is_duplicate_uid(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<WebdavClientError>()
            .is_some_and(WebdavClientError::is_duplicate_uid)
    })
}

/// Whether a calendar takes tasks, by its `supported-calendar-component-set`.
///
/// `None` for no set stated, taking any component (RFC 4791 §5.2.3), else
/// whether the set names `VTODO`.
fn takes_tasks(components: &BTreeSet<String>) -> Option<bool> {
    if components.is_empty() {
        return None;
    }
    let vtodo = components
        .iter()
        .any(|component| component.eq_ignore_ascii_case("VTODO"));
    Some(vtodo)
}

/// Whether the server advertises `sync-collection` for a collection.
///
/// A collection nobody listed counts as supporting it: a server that does not
/// implement the report names the refusal itself, so the unknown case costs one
/// failed REPORT and never a wrong enumeration.
fn has_sync_collection(reports: Option<&BTreeSet<String>>) -> bool {
    match reports {
        Some(reports) => reports.contains(SYNC_COLLECTION.local),
        None => true,
    }
}

/// Whether the server rejected the sync token, the one enumeration failure
/// that is recoverable by falling back to a full report.
fn is_invalid_sync_token(err: &WebdavClientError) -> bool {
    matches!(
        err,
        WebdavClientError::WebdavSyncCollection(WebdavSyncCollectionError::InvalidSyncToken)
    )
}

#[cfg(all(test, feature = "carddav"))]
impl DavClient {
    /// A session of `kind` over a scripted server answering `replies` in order.
    ///
    /// Its home set `home` is already discovered; once the script runs dry,
    /// the server closes the connection and refuses any other.
    pub(crate) fn scripted(
        kind: DavKind,
        home: &str,
        replies: Vec<String>,
    ) -> (Self, crate::scripted::Server) {
        let base = Url::parse("https://dav.example.org/").unwrap();
        let wire = crate::scripted::Server::replying(replies);
        let mut context = WebdavSession::new(base.clone(), None);
        let home = Some(base.join(home).unwrap());
        match kind {
            DavKind::Card => context.addressbook_home_set = home,
            DavKind::Cal => context.calendar_home_set = home,
        }
        let client = Self {
            kind,
            inner: HttpHost::scripted(wire.clone(), context),
            throttle: Arc::new(Throttle::new("dav")),
            tokens: BTreeMap::new(),
        };
        (client, wire)
    }
}

#[cfg(test)]
mod tests {
    use crate::{dav::client::*, error::Failure};

    /// A member is told by its parent path, whatever the server escapes; a
    /// sibling book's member, the leak Stalwart lists, is not one.
    #[test]
    fn a_member_is_told_by_its_parent_path() {
        let book = Url::parse("http://localhost/dav/card/live@pimalaya.org/a/").unwrap();

        for href in [
            "/dav/card/live%40pimalaya.org/a/x.vcf",
            "/dav/card/live@pimalaya.org/a/x.vcf",
            "http://localhost/dav/card/live%40pimalaya.org/%61/urn%3Auuid%3Ax.vcf",
        ] {
            assert!(is_member(&book, href), "{href}");
        }
        for href in [
            "/dav/card/live%40pimalaya.org/b/x.vcf",
            "/dav/card/live%40pimalaya.org/a/sub/x.vcf",
            "/dav/card/live%40pimalaya.org/x.vcf",
        ] {
            assert!(!is_member(&book, href), "{href}");
        }
    }

    /// io-webdav decodes an escaped segment; the key stays the segment served.
    #[test]
    fn a_default_calendar_url_is_keyed_as_a_listing_keys_it() {
        let home = "/dav/cal/test%40pimalaya.org/";
        assert_eq!(
            collection_key(home, "/dav/cal/test%40pimalaya.org/default/").as_deref(),
            Some("default")
        );
        assert_eq!(collection_key("/cal", "/cal/work").as_deref(), Some("work"));
        assert_eq!(collection_key("/cal/", "/"), None);

        assert_eq!(
            collection_key("/cal/", "/cal/My%20Cal/").as_deref(),
            Some("My%20Cal")
        );
        assert_eq!(
            collection_key("/cal/", "/cal/R%C3%A9unions/").as_deref(),
            Some("R%C3%A9unions")
        );
    }

    /// A calendar outside the home set is keyed by its path, as io-webdav lists
    /// it.
    ///
    /// Google names every calendar `events` under its own path, so a last
    /// segment would make the default calendar any of them.
    #[test]
    fn a_default_calendar_outside_the_home_set_is_keyed_by_its_path() {
        let home = "/caldav/v2/alice%40g/";
        assert_eq!(
            collection_key(home, "/caldav/v2/x%40g/events/").as_deref(),
            Some("/caldav/v2/x%40g/events")
        );
        assert_eq!(
            collection_key(home, "/caldav/v2/alice@g/events/").as_deref(),
            Some("events")
        );
    }

    #[test]
    fn a_member_href_addresses_by_its_last_segment() {
        assert_eq!(href_id("/dav/books/default/card-1.vcf"), "card-1.vcf");
        assert_eq!(
            href_id("https://dav.example.org/books/default/card-1.vcf"),
            "card-1.vcf"
        );

        assert_eq!(href_id("/dav/books/default/"), "default");
        assert_eq!(href_id("card-1.vcf"), "card-1.vcf");
    }

    /// A `UID` a server lists encoded is the resource neverest created under
    /// it, not a second one.
    ///
    /// A literal colon names it too; an escaped `/`, space or `%` stays
    /// encoded, decoding it naming another resource or none.
    #[test]
    fn an_encoded_colon_names_the_resource_created_with_it() {
        let created = resource_id(DavKind::Card, stated("urn:uuid:4fbe8971-0bc3"), b"");
        assert_eq!(
            href_id("/dav/card/test/default/urn%3Auuid%3A4fbe8971-0bc3.vcf"),
            created
        );
        assert_eq!(
            href_id("/dav/card/test/default/urn%3auuid%3a4fbe8971-0bc3.vcf"),
            created
        );
        assert_eq!(
            href_id("/dav/card/test/default/urn:uuid:4fbe8971-0bc3.vcf"),
            created
        );
        assert_eq!(href_id("/books/card%2D1%2Evcf"), "card-1.vcf");

        assert_eq!(href_id("/books/a%2fb.vcf"), "a%2Fb.vcf");
        assert_eq!(href_id("/books/a%20b.vcf"), "a%20b.vcf");
        assert_eq!(href_id("/books/100%25.vcf"), "100%25.vcf");
        assert_eq!(href_id("/books/bad%zz%4.vcf"), "bad%zz%4.vcf");
        assert_eq!(href_id("/books/é:.vcf"), "é%3A.vcf");
    }

    /// The link id of an item whose content states its identity, as
    /// [`Kind::split_link_id`] reads it.
    fn stated(uid: &str) -> LinkId<'_> {
        LinkId {
            hint: Some(uid),
            mint: None,
        }
    }

    #[test]
    fn a_new_resource_is_addressed_by_its_uid_under_its_kinds_extension() {
        assert_eq!(
            resource_id(DavKind::Card, stated("card-1"), b""),
            "card-1.vcf"
        );
        assert_eq!(
            resource_id(DavKind::Cal, stated("event-1"), b""),
            "event-1.ics"
        );

        assert_eq!(
            resource_id(DavKind::Card, stated("urn:uuid:4fbe8971-0bc3"), b""),
            "urn%3Auuid%3A4fbe8971-0bc3.vcf"
        );
        assert_eq!(
            resource_id(DavKind::Card, stated("a b/c"), b""),
            "a-b-c.vcf"
        );
    }

    /// Two items sharing a `UID` reach two hrefs: the minted part of the second
    /// one's key keeps its `PUT` off the resource the first already holds.
    #[test]
    fn a_minted_copy_is_addressed_beside_its_twin_rather_than_over_it() {
        let twin = stated("event-1@google.com");
        let copy = LinkId {
            hint: Some("event-1@google.com"),
            mint: Some("event-1%2540google.com.ics"),
        };

        let twin = resource_id(DavKind::Cal, twin, b"");
        let copy = resource_id(DavKind::Cal, copy, b"");

        assert_eq!(twin, "event-1-google.com.ics");
        assert_eq!(copy, "event-1-google.com-event-1-2540google.com.ics.ics");
        assert_ne!(twin, copy);
    }

    /// Two bodies that hash the same are what got the pair minted, so a
    /// body-derived name would be the collision itself.
    #[test]
    fn a_minted_copy_without_a_uid_is_never_named_after_its_body() {
        let card = b"BEGIN:VCARD\r\nVERSION:4.0\r\nFN:No Uid\r\nEND:VCARD\r\n";
        let copy = LinkId {
            hint: None,
            mint: Some("card-2.vcf"),
        };

        let twin = resource_id(DavKind::Card, LinkId::default(), card);
        let copy = resource_id(DavKind::Card, copy, card);

        assert_eq!(copy, "card-2.vcf.vcf");
        assert_ne!(twin, copy);
    }

    #[test]
    fn a_resource_without_a_uid_is_addressed_by_its_body_digest() {
        let card = b"BEGIN:VCARD\r\nVERSION:4.0\r\nFN:No Uid\r\nEND:VCARD\r\n";
        let event =
            b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:No Uid\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        for (kind, body, extension) in [
            (DavKind::Card, card.as_slice(), ".vcf"),
            (DavKind::Cal, event.as_slice(), ".ics"),
        ] {
            let id = resource_id(kind, LinkId::default(), body);

            assert!(id.ends_with(extension), "got {id}");
            assert!(!id.starts_with("hash:"), "the prefix is not a path segment");
            assert_eq!(id, resource_id(kind, LinkId::default(), body));
        }
    }

    /// RFC 6578 is an extension, so a collection advertising no
    /// `sync-collection` is listed instead, decided before any REPORT is sent.
    #[test]
    fn a_collection_without_the_report_is_listed_instead() {
        let advertised = |reports: &[&str]| {
            reports
                .iter()
                .map(|report| String::from(*report))
                .collect::<BTreeSet<String>>()
        };

        assert!(!has_sync_collection(Some(&advertised(&[
            "addressbook-multiget",
            "addressbook-query",
        ]))));
        assert!(!has_sync_collection(Some(&advertised(&[
            "calendar-multiget",
            "calendar-query",
        ]))));
        assert!(has_sync_collection(Some(&advertised(&[
            "calendar-query",
            "sync-collection",
        ]))));

        assert!(
            has_sync_collection(None),
            "a collection nobody listed is enumerated by the report, whose refusal names itself",
        );
    }

    /// A component set leaving VTODO out is an events-only calendar; no set
    /// at all takes any component (RFC 4791 §5.2.3).
    #[test]
    fn a_calendar_takes_tasks_as_its_component_set_says() {
        let set = |components: &[&str]| {
            components
                .iter()
                .map(|component| String::from(*component))
                .collect::<BTreeSet<String>>()
        };

        assert_eq!(takes_tasks(&set(&["VEVENT"])), Some(false));
        assert_eq!(takes_tasks(&set(&["VEVENT", "VJOURNAL"])), Some(false));
        assert_eq!(takes_tasks(&set(&["VEVENT", "VTODO"])), Some(true));
        assert_eq!(takes_tasks(&set(&["vtodo"])), Some(true));
        assert_eq!(takes_tasks(&set(&[])), None);
    }

    /// The error a request answered `status` with `body` fails with.
    fn answered(status: u16, body: &str) -> WebdavClientError {
        WebdavClientError::Send(WebdavSendError::HttpStatus {
            status,
            body: body.to_owned(),
        })
    }

    /// A server asking for credentials of a session configuring no `auth`
    /// says the account configures none, so a forgotten table reads as one.
    #[test]
    fn a_401_with_no_auth_names_the_missing_auth() {
        let listing = || -> Result<()> {
            Err(anyhow::Error::new(answered(401, ""))
                .context("Cannot list the CardDAV collections"))
        };

        let err = anonymous_hint(None, listing()).unwrap_err();
        assert!(
            format!("{err:#}").contains("configures no `auth`"),
            "{err:#}"
        );

        let auth = SecretString::from("Basic dTpw");
        let err = anonymous_hint(Some(&auth), listing()).unwrap_err();
        assert!(
            !format!("{err:#}").contains("configures no `auth`"),
            "{err:#}"
        );

        let refused = Err(anyhow::Error::new(answered(403, "")));
        let err = anonymous_hint::<()>(None, refused).unwrap_err();
        assert!(
            !format!("{err:#}").contains("configures no `auth`"),
            "{err:#}"
        );
    }

    /// A configured home set is where the session lists, nothing discovered.
    #[test]
    fn a_configured_home_set_is_taken_without_discovery() {
        let home = Url::parse("http://127.0.0.1:1/card/user/").unwrap();
        let server = Url::parse("http://127.0.0.1:1/").unwrap();

        let mut session = WebdavSession::new(server.clone(), None);
        let endpoint = DavEndpoint::Home(home.clone());
        assert!(configured_home(&mut session, DavKind::Card, &endpoint));
        assert_eq!(session.addressbook_home_set, Some(home.clone()));
        assert_eq!(session.calendar_home_set, None);
        assert_eq!(session.principal_url, None);

        let mut session = WebdavSession::new(server.clone(), None);
        assert!(configured_home(&mut session, DavKind::Cal, &endpoint));
        assert_eq!(session.calendar_home_set, Some(home));

        let mut session = WebdavSession::new(server.clone(), None);
        let endpoint = DavEndpoint::Server(server);
        assert!(!configured_home(&mut session, DavKind::Card, &endpoint));
        assert_eq!(session.addressbook_home_set, None);
    }

    /// The URLs a server states on another origin are asked by their path on
    /// the configured one: its credential never leaves it.
    #[test]
    fn a_default_calendar_stated_on_another_origin_is_asked_on_the_server() {
        let base = Url::parse("https://dav.example.org/").unwrap();

        let inbox = stated_path(&base, "https://other.example/dav/inbox/");
        assert_eq!(inbox.as_deref(), Some("/dav/inbox/"));
        let calendar = stated_path(&base, "https://other.example/dav/cal/work/").unwrap();
        assert_eq!(
            collection_key("/dav/cal/", &calendar).as_deref(),
            Some("work")
        );
        assert_eq!(
            stated_path(&base, "/dav/inbox/").as_deref(),
            Some("/dav/inbox/")
        );
    }

    /// A server answering the `MOVE` as one it cannot do has the item
    /// uploaded instead; any other refusal is the caller's to report.
    #[test]
    fn a_move_the_server_cannot_do_is_answered_none() {
        for status in [405, 501, 404] {
            assert!(is_unsupported_move(&answered(status, "")), "{status}");
        }
        assert!(!is_unsupported_move(&answered(412, "")));

        let refusal = "<d:error xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
                       <c:no-uid-conflict/></d:error>";
        let duplicate = WebdavClientError::Send(WebdavSendError::DuplicateUid {
            status: 403,
            body: refusal.to_owned(),
        });
        assert!(!is_unsupported_move(&duplicate));
        let err = anyhow::Error::new(duplicate).context("Cannot move t1.ics from tasks into work");
        assert!(is_duplicate_uid(&err), "{err:#}");
        let err = anyhow::Error::new(answered(412, "")).context("Cannot move t1.ics");
        assert!(!is_duplicate_uid(&err), "{err:#}");
    }

    /// A refused write is coded by its status and the precondition its body
    /// names.
    ///
    /// A 403 naming none, or `need-privileges`, is a matter of rights; one
    /// naming what the body failed is not.
    #[test]
    fn a_refused_write_is_coded_by_its_status_and_precondition() {
        let error = |body: &str| {
            format!(
                "<d:error xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{body}</d:error>"
            )
        };
        let cases = [
            (403, String::new(), Some(ErrorCode::PermissionDenied)),
            (
                403,
                error("<d:need-privileges/>"),
                Some(ErrorCode::PermissionDenied),
            ),
            (403, error("<c:valid-calendar-data/>"), None),
            (507, String::new(), Some(ErrorCode::QuotaExceeded)),
            (
                403,
                error("<d:quota-not-exceeded/>"),
                Some(ErrorCode::QuotaExceeded),
            ),
            (409, String::new(), None),
        ];

        for (status, body, code) in cases {
            let err = anyhow::Error::new(answered(status, &body))
                .context("Cannot update t1.ics in tasks");

            let failure = Failure::of(&err);
            assert_eq!(failure.code, code, "{status} {body}: {err:#}");
            assert_eq!(failure.error, "Cannot update t1.ics in tasks", "{err:#}");
        }
    }

    /// io-webdav moves no card: CardDAV answers none without a request.
    #[test]
    fn a_card_is_never_moved_server_side() {
        assert!(!moves_server_side(DavKind::Card));
    }

    /// A CalDAV relocation is a `MOVE` keyed by its destination segment, not a
    /// create then delete a one-`UID`-per-account server (Fastmail) refuses.
    #[test]
    fn a_relocation_moves_rather_than_recreates() {
        assert!(moves_server_side(DavKind::Cal));
        assert_eq!(served_segment("/dav/cal/work/t1.ics"), "t1.ics");
        assert_eq!(
            served_segment("/dav/cal/R%C3%A9unions/r%C3%A9union%201.ics"),
            "r%C3%A9union%201.ics"
        );
    }

    /// With no `MOVE` (Google answers 404) the item is re-created at the target
    /// then deleted on its ETag; any other refusal fails, nothing re-created.
    #[test]
    fn a_relocation_recreates_where_the_server_cannot_move() {
        assert!(is_unsupported_move(&answered(404, "")));
        assert!(!is_unsupported_move(&answered(403, "")));
        assert!(!is_unsupported_move(&answered(412, "")));
    }

    /// A delete finding its member gone is done: a create delivered by a
    /// move took it along (pimdir SYNC §4).
    #[test]
    fn a_delete_of_a_member_already_gone_is_done() {
        assert!(is_gone(&answered(404, "")));
        assert!(is_gone(&answered(410, "")));
        assert!(!is_gone(&answered(412, "")));
    }

    /// A listed collection is keyed by the segment its server served.
    ///
    /// That is io-webdav 0.9.1's key (`My%20Cal`), never the decoded id (`My
    /// Cal`), a raw `My Cal` or `Réunions` kept too. Its reports are cached
    /// under the id io-webdav gives the key.
    #[test]
    fn a_listed_collection_is_keyed_by_the_segment_served() {
        let listed = |id: &str, href: &str| listed_key(id.to_owned(), href);

        assert_eq!(listed("My Cal", "/dav/cal/My%20Cal/"), "My%20Cal");
        assert_eq!(listed("My Cal", "/dav/cal/My Cal/"), "My Cal");
        assert_eq!(
            listed("Réunions 2026", "/dav/cal/R%C3%A9unions%202026/"),
            "R%C3%A9unions%202026"
        );
        assert_eq!(
            listed("Réunions", "https://dav.example.org/dav/cal/Réunions/"),
            "Réunions"
        );
        assert_eq!(
            listed("/team/x%20y/events", "/team/x%20y/events/"),
            "/team/x%20y/events"
        );

        assert_eq!(webdav_id("My%20Cal"), "My Cal");
        assert_eq!(webdav_id("Réunions"), "Réunions");
        assert_eq!(webdav_id("/team/x%20y/events"), "/team/x%20y/events");
        let reports = BTreeSet::from([String::from("calendar-multiget")]);
        assert!(!has_sync_collection(Some(&reports)));
    }

    /// A multiget answers each body, and each member gone, under [`href_id`].
    ///
    /// As the enumeration names members: an escape kept (`a%20b.ics`, which
    /// io-webdav decodes), a raw space or non-ASCII byte kept raw; any other
    /// unreadable row is left unanswered.
    #[test]
    fn a_multiget_answers_each_member_under_the_segment_served() {
        for name in [
            "a%20b.ics",
            "r%C3%A9union%201.vcf",
            "raw b.ics",
            "réunion 2.vcf",
        ] {
            assert_eq!(href_id(&format!("/dav/cal/My%20Cal/{name}")), name);
        }

        let unreadable = |name: &str, status| WebdavUnreadableEntry {
            href: format!("/dav/cal/My%20Cal/{name}"),
            status,
            ..Default::default()
        };
        assert_eq!(
            multiget_gone(&unreadable("gone%20%C3%A9.ics", Some(404))).as_deref(),
            Some("gone%20%C3%A9.ics")
        );
        assert_eq!(
            multiget_gone(&unreadable("gone é.vcf", Some(410))).as_deref(),
            Some("gone é.vcf")
        );
        assert_eq!(multiget_gone(&unreadable("locked.ics", Some(423))), None);
        assert_eq!(multiget_gone(&unreadable("bare.ics", None)), None);
    }

    /// A member the server names on create (a `Location`) keeps its segment.
    ///
    /// As io-webdav 0.9.1 read it: an escape kept (io-webdav decodes it), a raw
    /// space or non-ASCII byte kept raw, a query dropped.
    #[test]
    fn a_created_member_keeps_the_segment_its_location_served() {
        for (location, key) in [
            (
                "/dav/cal/My%20Cal/r%C3%A9union%201.ics",
                "r%C3%A9union%201.ics",
            ),
            ("/dav/card/My%20Cal/raw réunion.vcf", "raw réunion.vcf"),
            (
                "https://dav.example.org/dav/cal/My%20Cal/x%20y.ics?v=1",
                "x%20y.ics",
            ),
            ("/dav/cal/My%20Cal/t1.ics#f", "t1.ics"),
        ] {
            assert_eq!(served_segment(location), key, "{location}");
        }
    }

    /// One `sync-collection` round listing `card`, truncated when
    /// `truncated`, carrying `token` when given.
    fn round(card: &str, truncated: bool, token: Option<&str>) -> WebdavSyncDelta {
        WebdavSyncDelta {
            changed: vec![WebdavSyncChange {
                href: format!("/dav/books/default/{card}.vcf"),
                etag: Some(format!("e-{card}")),
            }],
            sync_token: token.map(String::from),
            truncated,
            ..Default::default()
        }
    }

    /// The enumeration `rounds` make from `token`, drained as
    /// [`DavClient::sync`] drains them, at most [`MAX_SYNC_ROUNDS`].
    fn drained(token: Option<&str>, rounds: Vec<WebdavSyncDelta>) -> Enumeration {
        let mut sync = SyncRounds::new(token);
        for delta in rounds.into_iter().take(MAX_SYNC_ROUNDS) {
            if !sync.take(delta) {
                break;
            }
        }
        sync.finish()
    }

    /// A first listing the server keeps truncating is no complete snapshot:
    /// read as one, every card past the cut would be inferred deleted.
    #[test]
    fn a_listing_truncated_to_the_last_round_is_incomplete() {
        let rounds = (0..MAX_SYNC_ROUNDS + 1)
            .map(|round_| round(&format!("c{round_}"), true, Some(&format!("t{round_}"))))
            .collect();
        let listed = drained(None, rounds);

        assert_eq!(listed.items.len(), MAX_SYNC_ROUNDS);
        assert!(!listed.complete);
        assert!(listed.truncated);
        let last = format!("t{}", MAX_SYNC_ROUNDS - 1);
        assert_eq!(listed.checkpoint.as_deref(), Some(last.as_bytes()));
    }

    /// A truncated answer with no token ends the listing there, incomplete.
    ///
    /// Restarting would cut it at the same place, so the checkpoint stays the
    /// one it started from.
    #[test]
    fn a_truncated_answer_without_a_token_ends_the_listing() {
        let rounds = || vec![round("c0", true, None), round("c1", true, None)];

        let listed = drained(None, rounds());
        let ids: Vec<_> = listed.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c0.vcf"]);
        assert!(!listed.complete);
        assert_eq!(listed.checkpoint.as_deref(), Some(&b""[..]));

        let listed = drained(Some("t0"), rounds());
        assert!(!listed.complete);
        assert_eq!(listed.checkpoint.as_deref(), Some(&b"t0"[..]));
    }

    /// A truncation followed to its end is a whole first listing.
    #[test]
    fn a_truncation_followed_to_its_end_is_complete() {
        let rounds = vec![
            round("c0", true, Some("t0")),
            round("c1", false, Some("t1")),
            round("c2", false, Some("t2")),
        ];
        let listed = drained(None, rounds);

        assert_eq!(listed.items.len(), 2);
        assert!(listed.complete);
        assert_eq!(listed.checkpoint.as_deref(), Some(&b"t1"[..]));

        let listed = drained(Some("t1"), vec![round("c3", false, Some("t3"))]);
        assert!(!listed.complete, "a delta is never a whole listing");
        assert_eq!(listed.checkpoint.as_deref(), Some(&b"t3"[..]));
    }

    /// A member listed with an error makes the listing incomplete.
    ///
    /// Read as a whole collection, the member would read as deleted. The
    /// checkpoint stays the one the listing started from, so the next run asks
    /// again rather than skipping past the member's change.
    #[test]
    fn a_member_listed_with_an_error_makes_the_listing_incomplete() {
        let errored = vec![(String::from("c1.vcf"), Some(403))];
        let refused = |token: Option<&str>| {
            let mut delta = round("c0", false, token);
            delta.unreadable.push(WebdavUnreadableEntry {
                href: String::from("/dav/books/default/c1.vcf"),
                status: Some(403),
                ..Default::default()
            });
            delta
        };

        let listed = drained(None, vec![refused(Some("t1"))]);
        let ids: Vec<_> = listed.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c0.vcf"]);
        assert!(!listed.complete);
        assert!(!listed.truncated);
        assert_eq!(listed.errored, errored);
        assert_eq!(listed.checkpoint.as_deref(), Some(&b""[..]));

        let listed = drained(Some("t0"), vec![refused(Some("t1"))]);
        assert!(!listed.complete);
        assert_eq!(listed.errored, errored);
        assert_eq!(listed.checkpoint.as_deref(), Some(&b"t0"[..]));

        let listing = listed_of(refused(None));
        assert_eq!(listing.items.len(), 1);
        assert!(!listing.complete);
        assert_eq!(listing.errored, errored);
        assert!(listed_of(round("c0", false, None)).complete);
        assert!(!listed_of(round("c0", true, None)).complete);
    }

    /// [`listed`], under a name the tests' bindings leave free.
    fn listed_of(delta: WebdavSyncDelta) -> Enumeration {
        listed(delta)
    }
}
