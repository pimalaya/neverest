//! # Google People client
//!
//! [`GpeopleClient`] wraps io-gpeople's std client behind the adapter
//! surface the sync engine needs, projecting persons onto vCards through
//! io-gpeople's `vcard` feature.
//!
//! The address book is one collection, [`CONTACTS`]: People files every
//! contact under the user's connections, and a contact group is a label a
//! person carries any number of, not a folder.
//!
//! `enumerate` lists connections from a sync token, the engine's opaque
//! checkpoint: a resumed listing reports changes, a deleted person carrying
//! `metadata.deleted`; an expired token (HTTP 410) restarts a full listing.
//! The `etag` is the revision, People enforcing it on update via the body.

use std::{
    io::{Read, Write},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use io_gpeople::v1::{
    client::{GpeopleRun, GpeopleSession},
    rest::people::{
        GpeoplePerson, GpeoplePersonField, GpeoplePersonResponse, GpeopleStatus,
        connections::list::GpeopleConnectionListParams,
        vcard::{GPEOPLE_PERSON_VCARD_FIELDS, GpeoplePersonVcard},
    },
    send::{GPEOPLE_API_BASE, GpeopleApiError, GpeopleSendError},
};
use log::{debug, trace, warn};
use secrecy::ExposeSecret;
use url::Url;

use crate::{
    account::GoogleAccount,
    client::{EnumEntry, Enumeration, Gone, WrittenItem},
    collection::Collection,
    error::{ErrorCode, names_the_request},
    flag::Flag,
    http::HttpHost,
    throttle::{GoogleAnswer, GoogleError, Request, Throttle, google_code, google_send},
};

/// The one collection a People account syncs: every connection.
pub const CONTACTS: &str = "contacts";

/// The person fields of the enumeration: the metadata carries the
/// `deleted` marker of a resumed listing, the rest is read per body.
const ENUMERATION_FIELDS: &[GpeoplePersonField] = &[GpeoplePersonField::Metadata];

/// The page size requested from the connections listing.
const PAGE_SIZE: u32 = 1000;

/// The most persons one `people:batchGet` reads.
const BATCH_GET_SIZE: usize = 200;

/// neverest's HTTP host serving Google People.
pub type GpeopleHost = HttpHost<GpeopleSession>;

/// The live People session of one side.
pub struct GpeopleClient {
    /// The People connections, opened again as the server closes them.
    host: GpeopleHost,
    /// The source's back-off, shared by its connections.
    throttle: Arc<Throttle>,
}

impl GpeopleClient {
    /// Reaches the People API, which then takes a bearer token.
    ///
    /// A connection is opened and closed here, so a server out of reach
    /// fails before the sync starts.
    pub fn connect(account: &GoogleAccount, throttle: Arc<Throttle>) -> Result<Self> {
        let GoogleAccount {
            token, alpn, net, ..
        } = account;
        let http_auth = format!("Bearer {}", token.expose_secret()).into();
        let mut host = HttpHost::new(net.clone(), alpn.clone(), GpeopleSession::new(http_auth));
        let base = Url::parse(GPEOPLE_API_BASE).context("Cannot parse the People API base")?;
        host.reach(&base)
            .context("Cannot connect to Google People")?;

        Ok(Self { host, throttle })
    }

    /// Runs one People operation over the host, which opens a connection
    /// again once the server closed it.
    ///
    /// The source's [`Throttle`] sends it again while Google throttles it
    /// (429, a 502 to 504, or a 403 rate limit). A request creating a contact
    /// goes through [`create`](Self::create) instead.
    fn op<T>(
        &mut self,
        run: impl FnMut(&mut GpeopleHost) -> Result<T, GpeopleSendError>,
    ) -> Result<T, GpeopleSendError> {
        self.send(Request::Idempotent, run)
    }

    /// Runs one People request creating a contact.
    ///
    /// Sent again on a refusal Google answers before doing anything (429, a
    /// rate limit), never on a 503, after which the contact may exist.
    fn create<T>(
        &mut self,
        run: impl FnMut(&mut GpeopleHost) -> Result<T, GpeopleSendError>,
    ) -> Result<T, GpeopleSendError> {
        self.send(Request::Create, run)
    }

    /// Runs one People request of `request`, as [`op`](Self::op) describes.
    fn send<T>(
        &mut self,
        request: Request,
        run: impl FnMut(&mut GpeopleHost) -> Result<T, GpeopleSendError>,
    ) -> Result<T, GpeopleSendError> {
        let throttle = Arc::clone(&self.throttle);
        google_send(&mut self.host, &throttle, request, 1, run)
    }

    /// Lists the one address book a People account has.
    pub fn list_collections(&mut self) -> Result<Vec<Collection>> {
        Ok(vec![Collection {
            id: CONTACTS.to_owned(),
            name: String::from("Contacts"),
            total: None,
            unread: None,
            role: Some(String::from("default")),
            takes_tasks: None,
            presentation: None,
        }])
    }

    /// The one address book, the default by construction. A check-only
    /// probe.
    pub fn default_collection(&self) -> Option<String> {
        Some(CONTACTS.to_owned())
    }

    /// Enumerates the connections, incrementally from the checkpoint's sync
    /// token when it holds one and the token has not expired.
    pub fn enumerate(&mut self, collection: &str, cursor: Option<&[u8]>) -> Result<Enumeration> {
        ensure_contacts(collection)?;

        let token = cursor.and_then(|bytes| String::from_utf8(bytes.to_vec()).ok());
        let (persons, complete, next) = match token {
            None => self.list(None)?,
            Some(token) => match self.list(Some(&token)) {
                Err(err) if is_expired(&err) => {
                    warn!("people sync token expired, restarting a full listing");
                    self.list(None)?
                }
                result => result?,
            },
        };

        let mut items = Vec::new();
        let mut vanished = Vec::new();
        for person in persons {
            let id = person.id().to_owned();
            if id.is_empty() {
                continue;
            }
            let deleted = person
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.deleted)
                .unwrap_or(false);
            if deleted {
                if !complete {
                    vanished.push(id);
                }
            } else {
                items.push(EnumEntry::bare(
                    id,
                    Default::default(),
                    Some(person.etag).filter(|etag| !etag.is_empty()),
                ));
            }
        }

        Ok(Enumeration {
            items,
            vanished,
            complete,
            checkpoint: Some(next.into_bytes()),
            ..Default::default()
        })
    }

    /// Pages through the connections listing, returning the persons,
    /// whether the listing was full, and the next sync token.
    fn list(&mut self, token: Option<&str>) -> Result<(Vec<GpeoplePerson>, bool, String)> {
        debug!("begin people connections listing");
        trace!("resumed: {}", token.is_some());

        let mut persons = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let params = GpeopleConnectionListParams {
                page_size: Some(PAGE_SIZE),
                page_token: page_token.as_deref(),
                request_sync_token: true,
                sync_token: token,
                ..Default::default()
            };
            let page = self
                .op(|people| {
                    people.app.gpeople_connection_list(
                        &mut people.session,
                        ENUMERATION_FIELDS,
                        &params,
                    )
                })
                .map_err(anyhow::Error::new)
                .context("List People connections error")?;

            persons.extend(page.connections);

            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => {
                    let next = page
                        .next_sync_token
                        .context("The People listing returned no sync token")?;
                    debug!("end of people connections listing");
                    trace!("persons: {}", persons.len());
                    return Ok((persons, token.is_none(), next));
                }
            }
        }
    }

    /// Reads one person with every field the projection manages.
    fn person(&mut self, id: &str) -> Result<GpeoplePerson> {
        let resource_name = format!("people/{id}");
        self.op(|people| {
            people.app.gpeople_person_get(
                &mut people.session,
                &resource_name,
                GPEOPLE_PERSON_VCARD_FIELDS,
                &[],
            )
        })
        .with_context(|| format!("Get person {id} error"))
    }

    /// Streams the vCards of an id set through `people:batchGet`, 200 a
    /// request, each committed with its etag as its batch lands.
    ///
    /// Answers the persons a batch answered not found (404, 410), gone; one
    /// it refused otherwise goes unanswered, read alone by the caller.
    pub fn fetch_bodies<S: Write>(
        &mut self,
        collection: &str,
        ids: &[&str],
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        ensure_contacts(collection)?;

        let mut gone = Vec::new();
        for chunk in ids.chunks(BATCH_GET_SIZE) {
            let names: Vec<String> = chunk.iter().map(|id| format!("people/{id}")).collect();
            let answered = self
                .op(|people| {
                    people.app.gpeople_person_batch_get(
                        &mut people.session,
                        &names,
                        GPEOPLE_PERSON_VCARD_FIELDS,
                        &[],
                    )
                })
                .with_context(|| format!("Get a batch of {} persons error", names.len()))?;

            for response in answered.responses {
                let (id, person) = match batch_entry(response) {
                    Some(BatchEntry::Read(id, person)) => (id, person),
                    Some(BatchEntry::Gone(id)) => {
                        debug!("person {id} gone before it was read");
                        gone.push(id);
                        continue;
                    }
                    Some(BatchEntry::Unanswered(id, status)) => {
                        debug!("person {id} unanswered by its batch: {status:?}");
                        continue;
                    }
                    None => continue,
                };
                let id = id.as_str();

                let mut sink =
                    open(id).with_context(|| format!("Open body sink for {id} error"))?;
                sink.write_all(person.to_vcard().as_bytes())
                    .with_context(|| format!("Store person {id} error"))?;
                done(id, Some(person.etag.as_str()), sink)
                    .with_context(|| format!("Commit person {id} error"))?;
            }
        }

        Ok(gone)
    }

    /// Streams one person's vCard into `sink`, returning its etag.
    ///
    /// A person People answers missing (404, 410) fails with [`Gone`]: one
    /// deleted since its listing is owed nothing more in the run, rather
    /// than failing the address book's fetch in every run.
    pub fn get_item_stream(
        &mut self,
        collection: &str,
        id: &str,
        mut sink: impl Write,
    ) -> Result<Option<String>> {
        ensure_contacts(collection)?;

        let person = match self.person(id) {
            Ok(person) => person,
            Err(err) if is_missing(&err) => {
                return Err(err.context(Gone(format!("{id} in {collection}"))));
            }
            Err(err) => return Err(err),
        };
        sink.write_all(person.to_vcard().as_bytes())
            .with_context(|| format!("Stream person {id} error"))?;
        Ok(Some(person.etag))
    }

    /// Creates a person from a vCard.
    ///
    /// A person whose UID did not survive the write would read back under
    /// one minted from its resource name, a second person for every other
    /// source, so it is deleted again and the write refused.
    pub fn add_item_stream(&mut self, collection: &str, source: impl Read) -> Result<WrittenItem> {
        ensure_contacts(collection)?;

        let vcard = read_vcard(source)?;
        let GpeoplePersonVcard { person, dropped } = GpeoplePerson::from_vcard(&vcard)?;
        if !dropped.is_empty() {
            warn!("people cannot hold the properties {dropped:?} of a new contact, too long");
        }
        let uid = person.stashed_uid();

        let created = self
            .create(|people| {
                people.app.gpeople_contact_create(
                    &mut people.session,
                    &person,
                    GPEOPLE_PERSON_VCARD_FIELDS,
                    &[],
                )
            })
            .context("Create People contact error")?;

        if uid.is_some() && created.stashed_uid() != uid {
            let resource_name = created.resource_name.clone();
            if let Err(err) = self.op(|people| {
                people
                    .app
                    .gpeople_contact_delete(&mut people.session, &resource_name)
            }) {
                warn!("cannot delete person {resource_name} that lost its UID: {err}");
            }
            bail!(
                "People did not keep the UID of the created contact, so it would read back as another person"
            );
        }

        Ok(WrittenItem {
            id: created.id().to_owned(),
            revision: Some(created.etag),
        })
    }

    /// Replaces a person from a vCard, the update mask shrunk to what
    /// differs from the server copy and the etag guarding the write.
    ///
    /// A masked update replaces each masked field whole, so what People
    /// holds there and a vCard cannot show is merged back first.
    pub fn update_item_stream(
        &mut self,
        id: &str,
        source: impl Read,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        let vcard = read_vcard(source)?;
        let current = self.person(id)?;

        let GpeoplePersonVcard {
            mut person,
            dropped,
        } = GpeoplePerson::from_vcard(&vcard)?;
        if !dropped.is_empty() {
            warn!("people cannot hold the properties {dropped:?} of {id}, too long");
        }
        person.resource_name = current.resource_name.clone();

        let base = GpeoplePerson::from_vcard(&current.to_vcard())?.person;
        let lost = person.unremovable_properties(&base);
        if !lost.is_empty() {
            warn!("people keeps stashed properties {lost:?} of {id} the edit dropped");
        }

        let fields = person.changed_fields(&base);
        if fields.is_empty() {
            return Ok(Some(current.etag));
        }

        person.merge_unprojected(&current, &fields);

        person.etag = if_match.map_or(current.etag, str::to_owned);

        let updated = self
            .op(|people| {
                people.app.gpeople_contact_update(
                    &mut people.session,
                    &person,
                    &fields,
                    GPEOPLE_PERSON_VCARD_FIELDS,
                    &[],
                )
            })
            .with_context(|| format!("Update person {id} error"))?;

        Ok(Some(updated.etag))
    }

    /// Deletes a person, refused when it moved since `if_match`, People
    /// taking no etag on delete; one gone already counts as deleted.
    pub fn delete_item(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        match self.delete_item_once(id, if_match) {
            Err(err) if is_missing(&err) => {
                debug!("person {id} gone already, its delete counts as done");
                Ok(())
            }
            deleted => deleted,
        }
    }

    fn delete_item_once(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        if let Some(expected) = if_match {
            let current = self.person(id)?;
            if current.etag != expected {
                bail!(
                    "Person {id} changed on Google since the last sync, the next run picks the edit up"
                );
            }
        }

        let resource_name = format!("people/{id}");
        self.op(|people| {
            people
                .app
                .gpeople_contact_delete(&mut people.session, &resource_name)
        })
        .with_context(|| format!("Delete person {id} error"))?;
        Ok(())
    }

    /// Rejected: People contacts have no flags.
    pub fn update_flags(&mut self, _ids: &[&str], _add: &[Flag], _remove: &[Flag]) -> Result<()> {
        bail!("Google contacts have no flags (store not supported)")
    }
}

/// Refuses any collection but the one People has.
fn ensure_contacts(collection: &str) -> Result<()> {
    if collection != CONTACTS {
        bail!("Google People has one address book, `{CONTACTS}`, not `{collection}`");
    }
    Ok(())
}

/// What one response of a `people:batchGet` answers.
#[derive(Debug)]
enum BatchEntry {
    /// The person of this id, read.
    Read(String, Box<GpeoplePerson>),
    /// The person of this id is gone (404, 410): owed nothing more.
    Gone(String),
    /// The person of this id was not read, for the status given: left to
    /// its lone read.
    Unanswered(String, Option<GpeopleStatus>),
}

/// What `response` answers, `None` when it names no person of the
/// account (`people/<id>`).
fn batch_entry(response: GpeoplePersonResponse) -> Option<BatchEntry> {
    let id = response
        .requested_resource_name?
        .strip_prefix("people/")?
        .to_owned();

    Some(match response.person {
        Some(person) => BatchEntry::Read(id, Box::new(person)),
        None if matches!(response.http_status_code, Some(404 | 410)) => BatchEntry::Gone(id),
        None => BatchEntry::Unanswered(id, response.status),
    })
}

/// Whether a listing failed on an expired sync token.
///
/// HTTP 410, or the 400 People answers as often, naming the expired token
/// (`FAILED_PRECONDITION`, `EXPIRED_SYNC_TOKEN`).
fn is_expired(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| match cause.downcast_ref::<GpeopleSendError>() {
            Some(send) => {
                send.status() == Some(410)
                    || (send.status() == Some(400) && names_expired_token(&cause.to_string()))
            }
            _ => false,
        })
}

/// Whether a read failed on a person People no longer holds (HTTP 404, 410).
fn is_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<GpeopleSendError>(),
            Some(send) if matches!(send.status(), Some(404 | 410))
        )
    })
}

/// Whether an error text names an expired sync token.
fn names_expired_token(text: &str) -> bool {
    text.contains("EXPIRED_SYNC_TOKEN") || text.contains("Sync token is expired")
}

/// Whether a People answer in an error chain refused the change as it
/// stands, its status naming the request ([`names_the_request`]).
///
/// A rate limit is told apart by [`crate::error::refusal`].
pub(crate) fn refuses(cause: &(dyn std::error::Error + 'static)) -> bool {
    match cause.downcast_ref::<GpeopleSendError>() {
        Some(GpeopleSendError::Api(err)) => names_the_request(err.status),
        _ => false,
    }
}

/// The code of a People refusal in an error chain ([`google_code`]).
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    match cause.downcast_ref::<GpeopleSendError>()? {
        GpeopleSendError::Api(err) => google_code(&google_answer(err)),
        _ => None,
    }
}

/// A People error as the throttle reads it.
fn google_answer(err: &GpeopleApiError) -> GoogleAnswer<'_> {
    GoogleAnswer {
        status: err.status,
        message: &err.message,
        reasons: &err.reasons,
        detail_reasons: &err.detail_reasons,
        google_status: err.google_status.as_deref(),
    }
}

impl GoogleError for GpeopleSendError {
    fn answer(&self) -> Option<GoogleAnswer<'_>> {
        match self {
            Self::Api(err) => Some(google_answer(err)),
            _ => None,
        }
    }

    fn throttled(message: String) -> Self {
        Self::Api(Box::new(GpeopleApiError {
            status: 429,
            message,
            ..Default::default()
        }))
    }
}

/// Reads a whole vCard body as UTF-8 text.
fn read_vcard(mut source: impl Read) -> Result<String> {
    let mut vcard = String::new();
    source
        .read_to_string(&mut vcard)
        .context("Read the vCard to push to Google error")?;
    Ok(vcard)
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use serde_json::json;

    use crate::{
        error,
        gpeople::client::*,
        scripted::{Server, Step, json},
    };

    /// People answers an expired sync token with a 400 as often as a 410
    /// (seen on CI, 2026-10-05), which restarts a full listing too.
    #[test]
    fn an_expired_sync_token_is_named_in_a_400() {
        assert!(names_expired_token(
            "People API returned HTTP 400: Sync token is expired. Clear local cache and retry call without the sync token."
        ));
        assert!(names_expired_token(
            "400 FAILED_PRECONDITION EXPIRED_SYNC_TOKEN"
        ));
        assert!(!names_expired_token(
            "People API returned HTTP 400: Invalid personFields mask"
        ));
    }

    #[test]
    fn people_has_one_address_book() {
        assert!(ensure_contacts(CONTACTS).is_ok());
        assert!(ensure_contacts("friends").is_err());
    }

    /// A session over the connections `server` opens.
    fn over(server: &Server) -> GpeopleClient {
        let context = GpeopleSession::new(SecretString::from("Bearer token"));
        GpeopleClient {
            host: HttpHost::scripted(server.clone(), context),
            throttle: Arc::new(Throttle::new("gpeople")),
        }
    }

    /// The error People answers `status` with.
    fn api(status: u16, body: &str) -> GpeopleSendError {
        GpeopleSendError::Api(Box::new(GpeopleApiError::parse(status, body.as_bytes())))
    }

    /// A person deleted between its listing and its read is gone, and its
    /// delete counts as done: a 404 or a 410 alike.
    ///
    /// Failing instead, it would fail the fetch of the address book in every
    /// run until a listing took it away, and the delete would be held as
    /// refused for good.
    #[test]
    fn a_person_missing_from_its_read_is_gone() {
        for status in [404, 410] {
            let body = format!(r#"{{"error":{{"code":{status},"message":"Not Found"}}}}"#);
            let err = anyhow::Error::new(api(status, &body)).context("Get person c1 error");
            assert!(is_missing(&err), "{status}: {err:#}");
        }
        assert!(!is_missing(&anyhow::Error::new(api(412, "{}"))));
    }

    /// A delete of a person gone already counts as done, as on every other
    /// source; a stale base does not.
    #[test]
    fn a_delete_of_a_person_gone_already_counts_as_done() {
        let gone = anyhow::Error::new(api(410, "{}")).context("Delete person c1 error");
        assert!(is_missing(&gone), "{gone:#}");
        let stale = anyhow::Error::new(api(412, "{}")).context("Delete person c1 error");
        assert!(!is_missing(&stale), "{stale:#}");
    }

    /// A write People answers with a status naming the request (400) is
    /// refused as it stands.
    ///
    /// A stale base (409, 412) stays rejected (pimdir SYNC §4).
    #[test]
    fn a_write_refused_as_it_stands_is_told_by_its_status() {
        let cases = [
            (400, "Invalid resource name", true),
            (409, "Aborted", false),
            (412, "Precondition failed", false),
        ];

        for (status, message, refused) in cases {
            let body = format!(r#"{{"error":{{"code":{status},"message":"{message}"}}}}"#);
            let err = anyhow::Error::new(api(status, &body)).context("Delete person c1 error");

            let reason = error::refusal(&err);
            assert_eq!(reason.is_some(), refused, "{status}: {err:#}");
        }
    }

    /// A refusal carries the code 1.0.0 gave it: rights refused, none for a
    /// request it names.
    #[test]
    fn a_refusal_carries_its_code_through_the_host() {
        let cases = [
            (403, "PERMISSION_DENIED", Some(ErrorCode::PermissionDenied)),
            (400, "INVALID_ARGUMENT", None),
        ];

        for (status, google, code) in cases {
            let body = format!(
                r#"{{"error":{{"code":{status},"message":"Refused","status":"{google}"}}}}"#
            );
            let err = anyhow::Error::new(api(status, &body)).context("Delete person c1 error");

            assert_eq!(error::code(&err), code, "{status}: {err:#}");
        }
    }

    /// Persons are read by `people:batchGet` with their etags; one answered not
    /// found is gone, never an error; one answered otherwise is read alone.
    #[test]
    fn a_batch_reads_its_persons_and_a_missing_one_is_gone() {
        let response = |id: &str, status: u16, person: bool| GpeoplePersonResponse {
            requested_resource_name: Some(format!("people/{id}")),
            http_status_code: Some(status),
            person: person.then(|| GpeoplePerson {
                etag: format!("e-{id}"),
                ..Default::default()
            }),
            ..Default::default()
        };

        let Some(BatchEntry::Read(id, person)) = batch_entry(response("c1", 200, true)) else {
            panic!("c1 is read");
        };
        assert_eq!((id.as_str(), person.etag.as_str()), ("c1", "e-c1"));
        for status in [404, 410] {
            let entry = batch_entry(response("c2", status, false));
            assert!(
                matches!(entry, Some(BatchEntry::Gone(id)) if id == "c2"),
                "{status}"
            );
        }
        let entry = batch_entry(response("c3", 500, false));
        assert!(matches!(entry, Some(BatchEntry::Unanswered(id, _)) if id == "c3"));

        let foreign = GpeoplePersonResponse {
            requested_resource_name: Some(String::from("contactGroups/g1")),
            ..response("c4", 200, true)
        };
        assert!(batch_entry(foreign).is_none());
    }

    /// The answer of a `people:batchGet` reading `ids`, those in `missing`
    /// answered not found.
    fn batch_answer(ids: &[String], missing: &[&str]) -> Vec<u8> {
        let responses: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| match missing.contains(&id.as_str()) {
                true => json!({
                    "requestedResourceName": format!("people/{id}"),
                    "httpStatusCode": 404,
                    "status": { "code": 5, "message": "Requested entity was not found." },
                }),
                false => json!({
                    "requestedResourceName": format!("people/{id}"),
                    "httpStatusCode": 200,
                    "person": {
                        "resourceName": format!("people/{id}"),
                        "etag": format!("e-{id}"),
                        "names": [{ "displayName": format!("Person {id}") }],
                    },
                }),
            })
            .collect();
        let body = json!({ "responses": responses }).to_string();
        json("200 OK", &body)
    }

    /// An address book of 450 persons is read in 3 requests, 200 a batch.
    #[test]
    fn four_hundred_fifty_persons_are_read_in_three_requests() {
        let ids: Vec<String> = (0..450).map(|n| format!("c{n}")).collect();
        let script = ids
            .chunks(200)
            .map(|chunk| Step::Reply(batch_answer(chunk, &[])))
            .collect();
        let server = Server::new(vec![script]);
        let mut client = over(&server);

        let asked: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut read = 0;
        client
            .fetch_bodies(
                CONTACTS,
                &asked,
                |_| Ok(Vec::new()),
                |_, _, _| {
                    read += 1;
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(read, 450);
        assert_eq!(server.lines().len(), 3);
    }
}
