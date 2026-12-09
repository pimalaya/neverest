//! # Google Calendar client
//!
//! [`GcalClient`] wraps io-gcal's std client behind the adapter surface the
//! sync engine needs, projecting events onto iCalendar through io-gcal's
//! `ical` feature.
//!
//! The user's calendar list gives the collections. An item is a lone event
//! or a series with its modified instances, keyed by the series' event id as
//! a CalDAV resource holds a whole series: Google returns a modified instance
//! as its own event, pointing at the series through `recurringEventId`.
//!
//! `enumerate` lists events from a sync token, the engine's opaque
//! checkpoint; an expired one (HTTP 410) restarts a full listing. A revision
//! joins the etags of a series and its instances, so any edit moves it; a
//! resumed listing's is partial but still differs, the body read stores it.
//!
//! An update and a delete are checked against that joined revision, then
//! guarded natively by the series event's own etag. A series is written
//! through its master, then each occurrence it overrides through its
//! instance; a create whose overrides do not all land is deleted again.
//!
//! Google stores no floating time: one is anchored in the calendar's zone,
//! else the user's ([`crate::zone`]), before the write, which then reports
//! no revision, so the next sync reads the event back.
//!
//! A new event the account organises with attendees to tell, or asking a
//! Google Meet, is inserted with its UID as `iCalUID`, which Google keeps;
//! any other is imported, notifying nobody. Invitation intents patch the
//! account's attendee or delete its meeting, with `sendUpdates=all`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{Read, Write},
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use anyhow::{Context, Result, bail};
use io_gcal::v3::{
    client::{GcalRun, GcalSession},
    rest::{
        calendar_list::list::GcalCalendarListEntryListParams,
        events::{
            GcalEvent, GcalEventAttendee, GcalEventAttendeeResponseStatus, GcalEventStatus,
            GcalSendUpdates, import::GcalEventImportParams, insert::GcalEventInsertParams,
            instances::GcalEventInstanceListParams, list::GcalEventListParams,
            patch::GcalEventPatchParams, update::GcalEventUpdateParams,
        },
    },
    send::{GCAL_API_BASE, GcalApiError, GcalSendError},
};
use io_pimdir::summary::calendar;
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use log::{debug, trace, warn};
use pimalaya_cli::error::CodedError;
use secrecy::ExposeSecret;
use url::Url;

use crate::{
    account::GoogleAccount,
    calendar::{OccurrenceId, Occurrences, OriginalStart},
    client::{EnumEntry, Enumeration, Gone, WrittenItem},
    collection::Collection,
    error::{ErrorCode, names_the_request},
    flag::Flag,
    http::HttpHost,
    sync::invitation::{Partstat, Refusal, occurrence_window},
    throttle::{GoogleAnswer, GoogleError, Request, Throttle, google_code, google_send},
    zone::{self, UTC},
};

/// The series each calendar's last listing returned whole, by calendar
/// then event id, shared by the connections of one source.
pub type Listed = Arc<Mutex<HashMap<String, HashMap<String, Vec<GcalEvent>>>>>;

/// The page size requested from the events listing.
const PAGE_SIZE: u32 = 2500;

/// The conference data version every event write declares: `1` honours a
/// create request and keeps the conference the merged payload carries.
const CONFERENCE_DATA_VERSION: Option<u8> = Some(1);

/// Whether the written event asks for a new Google Meet
/// (`X-PIMDIR-ONLINE-MEETING`, pimdir STORAGE Annex B.1).
///
/// Its write then reports no revision: the next sync reads the event back,
/// the meeting's `CONFERENCE` in and the request property out.
fn asks_meeting(event: &GcalEvent) -> bool {
    event
        .conference_data
        .as_ref()
        .is_some_and(|conference| conference.create_request.is_some())
}

/// neverest's HTTP host serving Google Calendar.
pub type GcalHost = HttpHost<GcalSession>;

/// The live Google Calendar session of one side.
pub struct GcalClient {
    /// The Calendar connections, opened again as the server closes them.
    host: GcalHost,
    /// The source's back-off, shared by its connections.
    throttle: Arc<Throttle>,
    /// The account's own address, its primary calendar's id, read once
    /// when a new event first needs it.
    owner: Option<String>,
    /// The zone a floating time is anchored in when the calendar states
    /// none, the user's.
    floating_zone: &'static str,
    /// The series the last listings returned whole, read with no request;
    /// a write to a calendar forgets its own.
    listed: Listed,
}

impl GcalClient {
    /// Reaches the Calendar API, which then takes a bearer token.
    ///
    /// A connection is opened and closed here, so a server out of reach
    /// fails before the sync starts.
    pub fn connect(account: &GoogleAccount, throttle: Arc<Throttle>) -> Result<Self> {
        let GoogleAccount {
            token,
            alpn,
            net,
            listed,
        } = account;
        let http_auth = format!("Bearer {}", token.expose_secret()).into();
        let mut host = HttpHost::new(net.clone(), alpn.clone(), GcalSession::new(http_auth));
        let base = Url::parse(GCAL_API_BASE).context("Cannot parse the Calendar API base")?;
        host.reach(&base)
            .context("Cannot connect to Google Calendar")?;

        Ok(Self {
            host,
            throttle,
            owner: None,
            floating_zone: zone::floating_zone(),
            listed: Arc::clone(listed),
        })
    }

    /// The listed series, a poisoned lock read through: it holds no
    /// invariant a panic could break.
    fn listed(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Vec<GcalEvent>>>> {
        self.listed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs one Calendar operation over the host, which opens a connection
    /// again once the server closed it.
    ///
    /// The source's [`Throttle`] sends it again while Google throttles it
    /// (429, a 502 to 504, or a 403 rate limit). A request creating an event
    /// goes through [`create`](Self::create) instead.
    fn op<T>(
        &mut self,
        run: impl FnMut(&mut GcalHost) -> Result<T, GcalSendError>,
    ) -> Result<T, GcalSendError> {
        self.send(Request::Idempotent, run)
    }

    /// Runs one Calendar request creating an event, which may invite its
    /// attendees.
    ///
    /// Sent again on a refusal Google answers before doing anything (429, a
    /// rate limit), never on a 5xx.
    fn create<T>(
        &mut self,
        run: impl FnMut(&mut GcalHost) -> Result<T, GcalSendError>,
    ) -> Result<T, GcalSendError> {
        self.send(Request::Create, run)
    }

    /// Runs one Calendar request of `request`, as [`op`](Self::op) describes.
    fn send<T>(
        &mut self,
        request: Request,
        run: impl FnMut(&mut GcalHost) -> Result<T, GcalSendError>,
    ) -> Result<T, GcalSendError> {
        let throttle = Arc::clone(&self.throttle);
        google_send(&mut self.host, &throttle, request, 1, run)
    }

    /// Lists the calendars of the user's calendar list, keyed by id and
    /// named by the user's own name for them.
    pub fn list_collections(&mut self) -> Result<Vec<Collection>> {
        Ok(self.calendars()?.0)
    }

    /// The id of the user's primary calendar, the one the calendar list
    /// marks `primary`. A check-only probe.
    pub fn default_collection(&mut self) -> Result<Option<String>> {
        Ok(self.calendars()?.1)
    }

    /// Lists the calendars, and names the primary one.
    ///
    /// Hidden ones are listed too: still the account's, left out they would
    /// read as deleted.
    fn calendars(&mut self) -> Result<(Vec<Collection>, Option<String>)> {
        let mut collections = Vec::new();
        let mut primary = None;
        let mut page_token: Option<String> = None;

        loop {
            let params = GcalCalendarListEntryListParams {
                page_token: page_token.as_deref(),
                show_hidden: true,
                ..Default::default()
            };
            let page = self
                .op(|gcal| {
                    gcal.app
                        .gcal_calendar_list_entry_list(&mut gcal.session, &params)
                })
                .context("List Google calendars error")?;

            for entry in page.items {
                let Some(id) = entry.id.filter(|id| !id.is_empty()) else {
                    continue;
                };
                let is_primary = primary.is_none() && entry.primary == Some(true);
                if is_primary {
                    primary = Some(id.clone());
                }
                let name = entry
                    .summary_override
                    .or(entry.summary)
                    .unwrap_or_else(|| id.clone());
                collections.push(Collection {
                    id,
                    name,
                    total: None,
                    unread: None,
                    role: is_primary.then(|| String::from("default")),
                    takes_tasks: None,
                });
            }

            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => return Ok((collections, primary)),
            }
        }
    }

    /// Enumerates a calendar, incrementally from the checkpoint's sync
    /// token when it holds one and the token has not expired.
    ///
    /// A full listing reports removals by absence, only a resumed one names
    /// them. An expired token is Google's to give, some calendars (a public
    /// holiday one) refusing every token: nothing to fix, so said at debug.
    pub fn enumerate(&mut self, calendar: &str, cursor: Option<&[u8]>) -> Result<Enumeration> {
        let token = cursor.and_then(|bytes| String::from_utf8(bytes.to_vec()).ok());
        let (events, complete, next) = match token {
            None => self.list(calendar, None)?,
            Some(token) => match self.list(calendar, Some(&token)) {
                Err(err) if is_expired(&err) => {
                    debug!("calendar sync token of {calendar} expired, listing it whole");
                    self.list(calendar, None)?
                }
                result => result?,
            },
        };

        let mut series: BTreeMap<String, Vec<GcalEvent>> = BTreeMap::new();
        let mut vanished = Vec::new();
        for event in events {
            let Some(id) = event.id.clone().filter(|id| !id.is_empty()) else {
                continue;
            };
            match event.recurring_event_id.clone() {
                Some(master) => series.entry(master).or_default().push(event),
                None if is_cancelled(&event) => vanished.push(id),
                None => series.entry(id).or_default().insert(0, event),
            }
        }

        let mut whole = HashMap::new();
        let items = series
            .into_iter()
            .filter(|(id, _)| !vanished.contains(id))
            .map(|(id, events)| {
                let entry =
                    EnumEntry::bare(id.clone(), Default::default(), Some(revision(&events)));
                if is_whole(&events, complete) {
                    whole.insert(id, events);
                }
                entry
            })
            .collect();
        self.listed().insert(calendar.to_owned(), whole);

        if complete {
            vanished.clear();
        }

        Ok(Enumeration {
            items,
            vanished,
            complete,
            checkpoint: Some(next.into_bytes()),
            ..Default::default()
        })
    }

    /// Pages through a calendar's events, series and modified instances
    /// rather than expanded occurrences, deleted ones included.
    ///
    /// Returns the events, whether the listing was full, and the next sync
    /// token.
    fn list(
        &mut self,
        calendar: &str,
        token: Option<&str>,
    ) -> Result<(Vec<GcalEvent>, bool, String)> {
        debug!("begin calendar events listing");
        trace!("calendar: {calendar}, resumed: {}", token.is_some());

        let mut events = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let params = GcalEventListParams {
                max_results: Some(PAGE_SIZE),
                page_token: page_token.as_deref(),
                show_deleted: true,
                sync_token: token,
                ..Default::default()
            };
            let page = self
                .op(|gcal| {
                    gcal.app
                        .gcal_event_list(&mut gcal.session, calendar, &params)
                })
                .map_err(anyhow::Error::new)
                .with_context(|| format!("List events of {calendar} error"))?;

            events.extend(page.items);

            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => {
                    let next = page.next_sync_token.with_context(|| {
                        format!("The listing of {calendar} returned no sync token")
                    })?;
                    debug!("end of calendar events listing");
                    trace!("events: {}", events.len());
                    return Ok((events, token.is_none(), next));
                }
            }
        }
    }

    /// Reads a series event with every modified instance of it, the series
    /// first.
    fn series(&mut self, calendar: &str, id: &str) -> Result<Vec<GcalEvent>> {
        let master = self
            .op(|gcal| {
                gcal.app
                    .gcal_event_get(&mut gcal.session, calendar, id, None, None)
            })
            .with_context(|| format!("Get event {id} of {calendar} error"))?;

        let mut events = vec![master.clone()];
        let Some(uid) = master
            .ical_uid
            .clone()
            .filter(|_| !master.recurrence.is_empty())
        else {
            return Ok(events);
        };

        let mut page_token: Option<String> = None;
        loop {
            let params = GcalEventListParams {
                ical_uid: Some(&uid),
                page_token: page_token.as_deref(),
                show_deleted: true,
                ..Default::default()
            };
            let page = self
                .op(|gcal| {
                    gcal.app
                        .gcal_event_list(&mut gcal.session, calendar, &params)
                })
                .with_context(|| format!("List instances of {id} error"))?;

            events.extend(
                page.items
                    .into_iter()
                    .filter(|event| event.recurring_event_id.as_deref() == Some(id)),
            );

            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => return Ok(events),
            }
        }
    }

    /// Reads one item as iCalendar with the revision it corresponds to, from
    /// its calendar's last listing when that returned it whole.
    fn item(&mut self, calendar: &str, id: &str) -> Result<(String, String)> {
        let listed = self
            .listed()
            .get_mut(calendar)
            .and_then(|listed| listed.remove(id));
        let events = match listed {
            Some(events) => events,
            None => self.series(calendar, id)?,
        };
        let (master, instances) = events.split_first().context("Empty event series")?;
        let instances: Vec<&GcalEvent> = instances.iter().collect();

        Ok((master.to_ical_series(&instances), revision(&events)))
    }

    /// Streams the iCalendar objects of an id set, each committed with its
    /// joined revision.
    pub fn fetch_bodies<S: Write>(
        &mut self,
        calendar: &str,
        ids: &[&str],
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<()> {
        for id in ids {
            let (ical, revision) = self.item(calendar, id)?;
            let mut sink = open(id).with_context(|| format!("Open body sink for {id} error"))?;
            sink.write_all(ical.as_bytes())
                .with_context(|| format!("Store event {id} error"))?;
            done(id, Some(&revision), sink).with_context(|| format!("Commit event {id} error"))?;
        }
        Ok(())
    }

    /// Streams one item's iCalendar object into `sink`, returning its
    /// joined revision.
    ///
    /// An event Google answers missing (404, 410) fails with [`Gone`]: one
    /// deleted since its listing is owed nothing more in the run, rather
    /// than failing its calendar's fetch in every run.
    pub fn get_item_stream(
        &mut self,
        calendar: &str,
        id: &str,
        mut sink: impl Write,
    ) -> Result<Option<String>> {
        let (ical, revision) = match self.item(calendar, id) {
            Ok(read) => read,
            Err(err) if is_missing(&err) => {
                return Err(err.context(Gone(format!("{id} in {calendar}"))));
            }
            Err(err) => return Err(err),
        };
        sink.write_all(ical.as_bytes())
            .with_context(|| format!("Stream event {id} error"))?;
        Ok(Some(revision))
    }

    /// Creates an event from an iCalendar object, then the overrides of a
    /// series, deleting it again when they do not all land.
    ///
    /// A UID stays the `iCalUID`: one the account organises is inserted,
    /// inviting if scheduled, telling nobody if it only asks a Meet (an import
    /// leaves that pending); any other is imported. No UID: inserted.
    pub fn add_item_stream(&mut self, calendar: &str, source: impl Read) -> Result<WrittenItem> {
        self.listed().remove(calendar);
        let (ical, anchored) = self.anchor(calendar, read_ical(source)?)?;
        let occurrences = Occurrences::read(&ical)?;
        occurrences.refuse_ranges("Google Calendar")?;
        let mut event = GcalEvent::from_ical(&ical)?;
        let meeting = asks_meeting(&event);

        let has_uid = event.ical_uid.as_deref().is_some_and(|uid| !uid.is_empty());
        let invites = has_uid && calendar::scheduled(&ical) && self.organises(calendar, &event)?;
        let meets = !invites && meeting && has_uid && self.organises(calendar, &event)?;
        let quiet = invites && !occurrences.overrides.is_empty();
        let attendees = match quiet {
            true => mem::take(&mut event.attendees),
            false => Vec::new(),
        };
        let created = if invites || meets {
            event.organizer = None;
            let params = GcalEventInsertParams {
                send_updates: Some(match quiet || meets {
                    true => GcalSendUpdates::None,
                    false => GcalSendUpdates::All,
                }),
                conference_data_version: CONFERENCE_DATA_VERSION,
                ..Default::default()
            };
            self.create(|gcal| {
                gcal.app
                    .gcal_event_insert(&mut gcal.session, calendar, &event, &params)
            })
            .with_context(|| format!("Insert scheduled event into {calendar} error"))?
        } else if has_uid {
            let params = GcalEventImportParams {
                conference_data_version: CONFERENCE_DATA_VERSION,
                ..Default::default()
            };
            self.create(|gcal| {
                gcal.app
                    .gcal_event_import(&mut gcal.session, calendar, &event, &params)
            })
            .with_context(|| format!("Import event into {calendar} error"))?
        } else {
            let params = GcalEventInsertParams {
                conference_data_version: CONFERENCE_DATA_VERSION,
                ..Default::default()
            };
            self.create(|gcal| {
                gcal.app
                    .gcal_event_insert(&mut gcal.session, calendar, &event, &params)
            })
            .with_context(|| format!("Insert event into {calendar} error"))?
        };

        let mut written = Some(revision(std::slice::from_ref(&created)));
        let id = created
            .id
            .context("Google returned the created event without an id")?;

        if !occurrences.overrides.is_empty() {
            let silent = GcalSendUpdates::None;
            let inherit = quiet.then_some(attendees.as_slice());
            let wrote = self.write_overrides(calendar, &id, &occurrences, silent, inherit);
            if let Err(err) = wrote {
                let deleted = self.op(|gcal| {
                    gcal.app
                        .gcal_event_delete(&mut gcal.session, calendar, &id, Some(silent), None)
                });
                if let Err(undo) = deleted {
                    warn!("cannot delete series {id} of {calendar} again: {undo}");
                }
                return Err(err.context(format!(
                    "Google took the series created in {calendar} without its \
                     occurrences, so it was deleted again"
                )));
            }
            if quiet && let Err(err) = self.invite(calendar, &id, attendees) {
                let all = Some(GcalSendUpdates::All);
                let deleted = self.op(|gcal| {
                    gcal.app
                        .gcal_event_delete(&mut gcal.session, calendar, &id, all, None)
                });
                if let Err(undo) = deleted {
                    warn!("cannot delete series {id} of {calendar} again: {undo}");
                }
                return Err(err.context(format!(
                    "Google took the series created in {calendar} without its \
                     attendees, so it was deleted again"
                )));
            }
            written = self
                .series(calendar, &id)
                .ok()
                .map(|events| revision(&events));
        }

        Ok(WrittenItem {
            id,
            revision: written.filter(|_| !meeting && !anchored),
        })
    }

    /// `ical` with its floating times anchored in the zone of `calendar`,
    /// the user's when Google states none, and whether it held any.
    fn anchor(&mut self, calendar: &str, ical: Vec<u8>) -> Result<(Vec<u8>, bool)> {
        if !crate::calendar::has_floating(&ical)? {
            return Ok((ical, false));
        }

        let entry = self
            .op(|gcal| {
                gcal.app
                    .gcal_calendar_list_entry_get(&mut gcal.session, calendar)
            })
            .with_context(|| format!("Get the Google calendar {calendar} error"))?;
        let zone = match entry.time_zone.filter(|zone| !zone.is_empty()) {
            Some(zone) => {
                debug!("floating time of an event of {calendar} anchored in {zone}");
                zone
            }
            None => {
                let zone = self.floating_zone;
                warn!("Google states no zone for {calendar}: floating time anchored in {zone}");
                zone.to_owned()
            }
        };
        let zone = (zone != UTC).then_some(zone.as_str());

        Ok((crate::calendar::anchor_floating(&ical, zone)?, true))
    }

    /// Whether the account organises a new event: it names no organizer,
    /// or the calendar it lands on, or the account's own address.
    fn organises(&mut self, calendar: &str, event: &GcalEvent) -> Result<bool> {
        let Some(organizer) = event
            .organizer
            .as_ref()
            .and_then(|organizer| organizer.email.as_deref())
            .filter(|email| !email.is_empty())
        else {
            return Ok(true);
        };
        if organizer.eq_ignore_ascii_case(calendar) {
            return Ok(true);
        }

        let owner = match &self.owner {
            Some(owner) => owner.clone(),
            None => {
                let primary = self
                    .op(|gcal| {
                        gcal.app
                            .gcal_calendar_list_entry_get(&mut gcal.session, "primary")
                    })
                    .context("Get the primary Google calendar error")?;
                let owner = primary.id.unwrap_or_default();
                self.owner = Some(owner.clone());
                owner
            }
        };
        Ok(organizer.eq_ignore_ascii_case(&owner))
    }

    /// Replaces a series event from an iCalendar object, then the
    /// occurrences it overrides through their instances.
    ///
    /// Merged onto the server copy so fields iCalendar does not model
    /// survive. Attendees are notified unless the resource marks them for the
    /// client or for nobody (pimdir STORAGE Annex B.1).
    pub fn update_item_stream(
        &mut self,
        calendar: &str,
        id: &str,
        source: impl Read,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        self.listed().remove(calendar);
        let (ical, anchored) = self.anchor(calendar, read_ical(source)?)?;
        let occurrences = Occurrences::read(&ical)?;
        occurrences.refuse_ranges("Google Calendar")?;
        let projected = GcalEvent::from_ical(&ical)?;
        let meeting = asks_meeting(&projected);

        let mut events = self.series(calendar, id)?;
        check_revision(id, &events, if_match)?;
        let current = events.remove(0);

        let send_updates = match calendar::scheduled(&ical) {
            true => GcalSendUpdates::All,
            false => GcalSendUpdates::None,
        };
        let event = projected.merge(&current);
        let updated = self
            .op(|gcal| {
                gcal.app.gcal_event_update(
                    &mut gcal.session,
                    calendar,
                    id,
                    &event,
                    &GcalEventUpdateParams {
                        send_updates: Some(send_updates),
                        conference_data_version: CONFERENCE_DATA_VERSION,
                        ..Default::default()
                    },
                    current.etag.as_deref(),
                )
            })
            .with_context(|| format!("Update event {id} of {calendar} error"))?;

        let written = match occurrences.overrides.is_empty() {
            true => {
                events.insert(0, updated);
                Some(revision(&events))
            }
            false => {
                self.write_overrides(calendar, id, &occurrences, send_updates, None)?;
                self.series(calendar, id)
                    .ok()
                    .map(|events| revision(&events))
            }
        };

        Ok(written.filter(|_| !meeting && !anchored))
    }

    /// Deletes a series, refused when it moved since `if_match`; one gone
    /// from Google already, missing or cancelled, counts as deleted.
    pub fn delete_item(&mut self, calendar: &str, id: &str, if_match: Option<&str>) -> Result<()> {
        self.listed().remove(calendar);
        match self.delete_item_once(calendar, id, if_match) {
            Err(err) if is_missing(&err) => {
                debug!("event {id} of {calendar} gone already, its delete counts as done");
                Ok(())
            }
            deleted => deleted,
        }
    }

    fn delete_item_once(&mut self, calendar: &str, id: &str, if_match: Option<&str>) -> Result<()> {
        let events = self.series(calendar, id)?;
        if events.first().is_some_and(is_cancelled) {
            debug!("event {id} of {calendar} cancelled already, its delete counts as done");
            return Ok(());
        }
        check_revision(id, &events, if_match)?;
        let etag = events.first().and_then(|event| event.etag.clone());
        let send_updates = match events
            .first()
            .is_some_and(|event| !event.attendees.is_empty())
        {
            true => GcalSendUpdates::All,
            false => GcalSendUpdates::None,
        };

        self.op(|gcal| {
            gcal.app.gcal_event_delete(
                &mut gcal.session,
                calendar,
                id,
                Some(send_updates),
                etag.as_deref(),
            )
        })
        .with_context(|| format!("Delete event {id} of {calendar} error"))?;
        Ok(())
    }

    /// Adds `attendees` to series `id`, Google telling them of the series and
    /// of each occurrence it overrides.
    fn invite(
        &mut self,
        calendar: &str,
        id: &str,
        attendees: Vec<GcalEventAttendee>,
    ) -> Result<()> {
        let patch = GcalEvent {
            attendees,
            ..Default::default()
        };
        let params = GcalEventPatchParams {
            send_updates: Some(GcalSendUpdates::All),
            conference_data_version: CONFERENCE_DATA_VERSION,
            ..Default::default()
        };
        self.op(|gcal| {
            gcal.app
                .gcal_event_patch(&mut gcal.session, calendar, id, &patch, &params, None)
        })
        .with_context(|| format!("Invite the attendees of series {id} error"))?;
        Ok(())
    }

    /// Writes the occurrences series `id` overrides through their instances,
    /// each merged onto the instance Google holds.
    ///
    /// An override naming the `inherit` attendees leaves them to the series,
    /// which tells them last. One of an occurrence the series does not have
    /// is refused, coded `unsupported`.
    fn write_overrides(
        &mut self,
        calendar: &str,
        id: &str,
        occurrences: &Occurrences,
        send_updates: GcalSendUpdates,
        inherit: Option<&[GcalEventAttendee]>,
    ) -> Result<()> {
        let params = GcalEventUpdateParams {
            send_updates: Some(send_updates),
            conference_data_version: CONFERENCE_DATA_VERSION,
            ..Default::default()
        };

        for occurrence in &occurrences.overrides {
            let recurrence_id = &occurrence.recurrence_id;
            let instance = match self.instance(calendar, id, recurrence_id)? {
                Some(instance) => instance,
                None if occurrence.cancelled => continue,
                None => {
                    let message = format!(
                        "Google Calendar has no occurrence {recurrence_id} of series {id} \
                         to override"
                    );
                    return Err(CodedError::new(ErrorCode::Unsupported, message).into());
                }
            };
            let Some(instance_id) = instance.id.clone() else {
                continue;
            };

            let mut event = GcalEvent::from_ical(&occurrence.document)?.merge(&instance);
            if inherit.is_some_and(|inherit| same_people(inherit, &event.attendees)) {
                event.attendees.clear();
            }
            self.op(|gcal| {
                gcal.app.gcal_event_update(
                    &mut gcal.session,
                    calendar,
                    &instance_id,
                    &event,
                    &params,
                    instance.etag.as_deref(),
                )
            })
            .with_context(|| format!("Override occurrence {recurrence_id} of {id} error"))?;
        }

        Ok(())
    }

    /// The id of the instance of series `id` that a `RECURRENCE-ID` value
    /// names in the form of the series' `DTSTART`. None found refuses.
    pub fn occurrence(&mut self, calendar: &str, id: &str, recurrence_id: &str) -> Result<String> {
        let recurrence_id = &OccurrenceId::bare(recurrence_id);
        if occurrence_window(&recurrence_id.value).is_none() {
            return Err(anyhow::Error::new(Refusal(format!(
                "{recurrence_id} names no occurrence"
            ))));
        }

        match self
            .instance(calendar, id, recurrence_id)?
            .and_then(|instance| instance.id)
        {
            Some(instance_id) => Ok(instance_id),
            None => Err(anyhow::Error::new(Refusal(format!(
                "Series {id} has no occurrence {recurrence_id}"
            )))),
        }
    }

    /// The instance of series `id` whose original start `recurrence_id`
    /// names ([`names_occurrence`]), looked for two days either side.
    fn instance(
        &mut self,
        calendar: &str,
        id: &str,
        recurrence_id: &OccurrenceId,
    ) -> Result<Option<GcalEvent>> {
        let Some((start, end)) = occurrence_window(&recurrence_id.value) else {
            return Ok(None);
        };

        let mut page_token: Option<String> = None;
        loop {
            let params = GcalEventInstanceListParams {
                time_min: Some(&start),
                time_max: Some(&end),
                page_token: page_token.as_deref(),
                ..Default::default()
            };
            let page = self
                .op(|gcal| {
                    gcal.app
                        .gcal_event_instance_list(&mut gcal.session, calendar, id, &params)
                })
                .with_context(|| format!("List instances of {id} error"))?;

            let found = page
                .items
                .into_iter()
                .find(|instance| names_occurrence(instance, recurrence_id));
            if found.is_some() {
                return Ok(found);
            }

            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => return Ok(None),
            }
        }
    }

    /// Answers an invitation as the calendar's own attendee, the organizer
    /// told with `comment` (pimdir STORAGE Annex B.2 `calendar.reply`).
    ///
    /// Only that attendee changes, on the attendee list read right before
    /// and guarded by its etag.
    pub fn reply(
        &mut self,
        calendar: &str,
        id: &str,
        partstat: Partstat,
        comment: Option<&str>,
    ) -> Result<()> {
        self.listed().remove(calendar);
        let current = self
            .op(|gcal| {
                gcal.app
                    .gcal_event_get(&mut gcal.session, calendar, id, None, None)
            })
            .with_context(|| format!("Get event {id} of {calendar} error"))?;
        let patch = reply_patch(&current, partstat, comment)?;
        let params = GcalEventPatchParams {
            send_updates: Some(GcalSendUpdates::All),
            ..Default::default()
        };

        self.op(|gcal| {
            gcal.app.gcal_event_patch(
                &mut gcal.session,
                calendar,
                id,
                &patch,
                &params,
                current.etag.as_deref(),
            )
        })
        .with_context(|| format!("Reply to event {id} of {calendar} error"))?;
        Ok(())
    }

    /// Cancels a meeting the account organises, Google telling its
    /// attendees (pimdir STORAGE Annex B.2 `calendar.cancel`).
    ///
    /// Google sends its own notice, which carries no comment.
    pub fn cancel(&mut self, calendar: &str, id: &str) -> Result<()> {
        self.listed().remove(calendar);
        let current = self
            .op(|gcal| {
                gcal.app
                    .gcal_event_get(&mut gcal.session, calendar, id, None, None)
            })
            .with_context(|| format!("Get event {id} of {calendar} error"))?;
        if is_cancelled(&current) {
            return Ok(());
        }
        let organises = current
            .organizer
            .as_ref()
            .is_some_and(|organizer| organizer.is_self == Some(true));
        if !organises {
            return Err(anyhow::Error::new(Refusal(format!(
                "The account does not organise event {id}, so it cannot cancel it"
            ))));
        }

        self.op(|gcal| {
            gcal.app.gcal_event_delete(
                &mut gcal.session,
                calendar,
                id,
                Some(GcalSendUpdates::All),
                current.etag.as_deref(),
            )
        })
        .with_context(|| format!("Cancel event {id} of {calendar} error"))?;
        Ok(())
    }

    /// Rejected: calendar events have no flags.
    pub fn update_flags(&mut self, _ids: &[&str], _add: &[Flag], _remove: &[Flag]) -> Result<()> {
        bail!("Google calendar events have no flags (store not supported)")
    }
}

/// The patch answering an invitation: the attendee list with the account's
/// own entry answered.
///
/// Refused when the account is no attendee or organises the event.
fn reply_patch(
    current: &GcalEvent,
    partstat: Partstat,
    comment: Option<&str>,
) -> Result<GcalEvent> {
    let mut attendees = current.attendees.clone();
    let id = current.id.as_deref().unwrap_or_default();
    let Some(me) = attendees
        .iter_mut()
        .find(|attendee| attendee.is_self == Some(true))
    else {
        return Err(anyhow::Error::new(Refusal(format!(
            "The account is not an attendee of event {id}, so it cannot reply"
        ))));
    };
    if me.organizer == Some(true) {
        return Err(anyhow::Error::new(Refusal(format!(
            "The account organises event {id}, so it has no invitation to reply to"
        ))));
    }

    me.response_status = Some(match partstat {
        Partstat::Accepted => GcalEventAttendeeResponseStatus::Accepted,
        Partstat::Tentative => GcalEventAttendeeResponseStatus::Tentative,
        Partstat::Declined => GcalEventAttendeeResponseStatus::Declined,
    });
    if let Some(comment) = comment {
        me.comment = Some(comment.to_owned());
    }

    Ok(GcalEvent {
        attendees,
        ..Default::default()
    })
}

/// The joined revision of a series: its events' etags, the series first
/// and the instances by id.
fn revision(events: &[GcalEvent]) -> String {
    let mut etags: Vec<(&str, &str)> = events
        .iter()
        .map(|event| {
            let order = match event.recurring_event_id {
                Some(_) => event.id.as_deref().unwrap_or_default(),
                None => "",
            };
            (order, event.etag.as_deref().unwrap_or_default())
        })
        .collect();
    etags.sort();
    etags
        .into_iter()
        .map(|(_, etag)| etag)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two attendee lists name the same people, by address.
fn same_people(left: &[GcalEventAttendee], right: &[GcalEventAttendee]) -> bool {
    let people = |attendees: &[GcalEventAttendee]| {
        attendees
            .iter()
            .map(|attendee| attendee.email.as_deref().map(str::to_lowercase))
            .collect::<BTreeSet<_>>()
    };
    people(left) == people(right)
}

/// Whether a listing returned a series whole: a full listing returns every
/// event with every modified instance, a resumed one a lone event only.
fn is_whole(events: &[GcalEvent], complete: bool) -> bool {
    let Some(master) = events.first() else {
        return false;
    };
    if master.recurring_event_id.is_some() {
        return false;
    }
    complete || (master.recurrence.is_empty() && events.len() == 1)
}

/// Whether an event was cancelled, Google's tombstone for a deletion.
fn is_cancelled(event: &GcalEvent) -> bool {
    event.status == Some(GcalEventStatus::Cancelled)
}

/// Refuses a write when the series moved on Google since `if_match`.
fn check_revision(id: &str, events: &[GcalEvent], if_match: Option<&str>) -> Result<()> {
    match if_match {
        Some(expected) if revision(events) != expected => bail!(
            "Event {id} changed on Google since the last sync, the next run picks the edit up"
        ),
        _ => Ok(()),
    }
}

/// Whether a listing failed on an expired sync token (HTTP 410).
fn is_expired(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<GcalSendError>(),
            Some(send) if send.status() == Some(410)
        )
    })
}

/// Whether a read failed on an event Google no longer holds (HTTP 404, 410).
fn is_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<GcalSendError>(),
            Some(send) if matches!(send.status(), Some(404 | 410))
        )
    })
}

/// Whether a Calendar answer in an error chain refused the change as it
/// stands, its status naming the request ([`names_the_request`]).
///
/// A rate limit is told apart by [`crate::error::refusal`].
pub(crate) fn refuses(cause: &(dyn std::error::Error + 'static)) -> bool {
    match cause.downcast_ref::<GcalSendError>() {
        Some(GcalSendError::Api(err)) => names_the_request(err.status),
        _ => false,
    }
}

/// The code of a Calendar refusal in an error chain ([`google_code`]).
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    match cause.downcast_ref::<GcalSendError>()? {
        GcalSendError::Api(err) => google_code(&google_answer(err)),
        _ => None,
    }
}

/// A Calendar error as the throttle reads it.
fn google_answer(err: &GcalApiError) -> GoogleAnswer<'_> {
    GoogleAnswer {
        status: err.status,
        message: &err.message,
        reasons: &err.reasons,
        detail_reasons: &err.detail_reasons,
        google_status: err.google_status.as_deref(),
    }
}

/// Reads a whole iCalendar body as raw bytes.
fn read_ical(mut source: impl Read) -> Result<Vec<u8>> {
    let mut ical = Vec::new();
    source
        .read_to_end(&mut ical)
        .context("Read the iCalendar object to push to Google error")?;
    Ok(ical)
}

/// Whether `instance` is the occurrence `recurrence_id` names by its
/// original start: the same date, the same instant, or a zoneless wall time.
///
/// That wall time matches the one Google writes or the series' zone shows:
/// Google writes in the listing's zone, the calendar's by default, so one
/// compared as written misses an occurrence of a series in another zone.
fn names_occurrence(instance: &GcalEvent, recurrence_id: &OccurrenceId) -> bool {
    let Some(original) = &instance.original_start_time else {
        return false;
    };
    let zone = original
        .time_zone
        .as_deref()
        .or_else(|| instance.start.as_ref()?.time_zone.as_deref());

    if let Some(OriginalStart::Date(date)) = recurrence_id.start() {
        return original.date.as_deref().and_then(|day| day.parse().ok()) == Some(date);
    }
    let Some(written) = original.date_time.as_deref() else {
        return false;
    };

    let wall = written
        .get(..19)
        .and_then(|wall| wall.parse::<DateTime>().ok());
    if let (Some(OriginalStart::Wall(named)), Some(wall)) = (recurrence_id.start(), wall)
        && named == wall
    {
        return true;
    }

    let instant = written.parse::<Timestamp>().ok().or_else(|| {
        let zone = TimeZone::get(zone?).ok()?;
        Some(wall?.to_zoned_datetime(zone).ok()?.timestamp())
    });
    instant.is_some_and(|instant| recurrence_id.starts_at(instant, zone))
}

impl GoogleError for GcalSendError {
    fn answer(&self) -> Option<GoogleAnswer<'_>> {
        match self {
            Self::Api(err) => Some(google_answer(err)),
            _ => None,
        }
    }

    fn throttled(message: String) -> Self {
        Self::Api(Box::new(GcalApiError {
            status: 429,
            message,
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use io_gcal::v3::rest::events::{GcalEventAttendee, GcalEventDateTime};
    use secrecy::SecretString;

    use super::*;
    use crate::scripted::{Server, Step, json};

    /// An instance whose original start is `original`, of a series in
    /// `zone`.
    fn started(original: GcalEventDateTime, zone: Option<&str>) -> GcalEvent {
        GcalEvent {
            original_start_time: Some(original),
            start: Some(GcalEventDateTime {
                time_zone: zone.map(String::from),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn an_instance_is_the_occurrence_its_original_start_names() {
        let names = |instance: &GcalEvent, value: &str, zone: Option<&str>| {
            let recurrence_id = OccurrenceId {
                value: value.into(),
                zone: zone.map(String::from),
            };
            names_occurrence(instance, &recurrence_id)
        };

        let timed = started(
            GcalEventDateTime {
                date_time: Some("2026-10-06T09:00:00+02:00".into()),
                time_zone: Some("Europe/Paris".into()),
                ..Default::default()
            },
            None,
        );
        assert!(names(&timed, "20261006T090000", None));
        assert!(names(&timed, "20261006T090000", Some("Europe/Paris")));
        assert!(names(&timed, "20261006T070000Z", None));
        assert!(!names(&timed, "20261006T080000", None));
        assert!(!names(&timed, "20261013T090000", None));

        let utc = GcalEventDateTime {
            date_time: Some("2026-12-21T09:00:00Z".into()),
            ..Default::default()
        };
        let paris = started(utc.clone(), Some("Europe/Paris"));
        assert!(names(&paris, "20261221T100000", Some("Europe/Paris")));
        assert!(names(&paris, "20261221T100000", None));
        assert!(!names(&paris, "20261221T090000", Some("Europe/Paris")));
        let unzoned = started(utc, None);
        assert!(names(&unzoned, "20261221T100000", Some("Europe/Paris")));
        assert!(!names(&unzoned, "20261221T100000", None));

        let all_day = started(
            GcalEventDateTime {
                date: Some("2026-10-06".into()),
                ..Default::default()
            },
            None,
        );
        assert!(names(&all_day, "20261006", None));
        assert!(!names(&all_day, "20261007", None));
    }

    fn attendee(email: &str, me: bool, organizer: bool) -> GcalEventAttendee {
        GcalEventAttendee {
            email: Some(email.to_owned()),
            is_self: me.then_some(true),
            organizer: organizer.then_some(true),
            response_status: Some(GcalEventAttendeeResponseStatus::NeedsAction),
            ..Default::default()
        }
    }

    #[test]
    fn a_reply_answers_the_account_alone() {
        let current = GcalEvent {
            id: Some("meeting".into()),
            attendees: vec![
                attendee("alice@example.org", false, true),
                attendee("me@example.org", true, false),
                attendee("bob@example.org", false, false),
            ],
            ..Default::default()
        };

        let patch = reply_patch(&current, Partstat::Declined, Some("Away")).unwrap();

        assert_eq!(patch.attendees.len(), 3);
        assert_eq!(patch.attendees[0], current.attendees[0]);
        assert_eq!(patch.attendees[2], current.attendees[2]);
        assert_eq!(
            patch.attendees[1].response_status,
            Some(GcalEventAttendeeResponseStatus::Declined)
        );
        assert_eq!(patch.attendees[1].comment.as_deref(), Some("Away"));
        assert!(patch.summary.is_none() && patch.start.is_none());
    }

    #[test]
    fn a_reply_is_refused_to_the_organizer_and_to_a_stranger() {
        let organised = GcalEvent {
            attendees: vec![attendee("me@example.org", true, true)],
            ..Default::default()
        };
        let foreign = GcalEvent {
            attendees: vec![attendee("alice@example.org", false, true)],
            ..Default::default()
        };

        assert!(reply_patch(&organised, Partstat::Accepted, None).is_err());
        assert!(reply_patch(&foreign, Partstat::Accepted, None).is_err());
    }

    fn event(id: &str, master: Option<&str>, etag: &str) -> GcalEvent {
        GcalEvent {
            id: Some(id.to_owned()),
            recurring_event_id: master.map(str::to_owned),
            etag: Some(etag.to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn a_series_revision_moves_with_any_of_its_events() {
        let series = [
            event("standup", None, "\"1\""),
            event("standup_b", Some("standup"), "\"3\""),
            event("standup_a", Some("standup"), "\"2\""),
        ];
        let edited = [
            event("standup", None, "\"1\""),
            event("standup_b", Some("standup"), "\"4\""),
            event("standup_a", Some("standup"), "\"2\""),
        ];

        assert_eq!(revision(&series), "\"1\" \"2\" \"3\"");
        assert_ne!(revision(&series), revision(&edited));
        assert!(check_revision("standup", &series, Some("\"1\" \"2\" \"3\"")).is_ok());
        assert!(check_revision("standup", &edited, Some("\"1\" \"2\" \"3\"")).is_err());
    }

    #[test]
    fn a_lone_event_revision_is_its_etag() {
        assert_eq!(revision(&[event("lunch", None, "\"7\"")]), "\"7\"");
    }

    /// A session over the connections `server` opens, backing off by
    /// `throttle`.
    fn over(server: &Server, throttle: Throttle) -> GcalClient {
        let context = GcalSession::new(SecretString::from("Bearer token"));
        GcalClient {
            host: HttpHost::scripted(server.clone(), context),
            throttle: Arc::new(throttle),
            owner: None,
            floating_zone: UTC,
            listed: Listed::default(),
        }
    }

    /// An event Google refuses as it stands (its 400 on a time it cannot
    /// read, as a floating one) is refused for good.
    ///
    /// A duplicate id (409) and a rate limit (429) stay rejected (pimdir SYNC
    /// §4).
    #[test]
    fn an_event_refused_as_it_stands_is_told_by_its_status() {
        const EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
                             UID:e1\r\nDTSTAMP:20261101T000000Z\r\n\
                             DTSTART:20261124T130000Z\r\nDTEND:20261124T140000Z\r\n\
                             SUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let floating = r#"{"error":{"code":400,"message":"Missing time zone definition for start time.","errors":[{"reason":"timeRangeEmpty"}]}}"#;
        let duplicate = r#"{"error":{"code":409,"message":"The requested identifier already exists.","errors":[{"reason":"duplicate"}]}}"#;
        let limited = r#"{"error":{"code":429,"message":"Rate Limit Exceeded","errors":[{"reason":"rateLimitExceeded"}]}}"#;
        let cases = [
            ("400 Bad Request", floating, true),
            ("409 Conflict", duplicate, false),
            ("429 Too Many Requests", limited, false),
        ];

        for (status, body, refused) in cases {
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut client = over(
                &Server::replying([answer]),
                Throttle::new("gcal").waiting(Duration::ZERO),
            );

            let err = client
                .add_item_stream("c1", EVENT.as_bytes())
                .expect_err("refused");

            let reason = crate::error::refusal(&err);
            assert_eq!(reason.is_some(), refused, "{status}: {err:#}");
            if let Some(reason) = reason {
                assert!(reason.contains("Missing time zone definition"), "{reason}");
            }
        }
    }

    /// A refusal read off the host carries the code 1.0.0 gave it: rights
    /// refused, a rate limit, none for a request it names.
    #[test]
    fn a_refusal_carries_its_code_through_the_host() {
        const EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
                             UID:e1\r\nDTSTAMP:20261101T000000Z\r\n\
                             DTSTART:20261124T130000Z\r\nDTEND:20261124T140000Z\r\n\
                             SUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission","errors":[{"reason":"insufficientPermissions"}]}}"#;
        let limited = r#"{"error":{"code":403,"message":"Rate Limit Exceeded","errors":[{"reason":"rateLimitExceeded"}]}}"#;
        let many = r#"{"error":{"code":429,"message":"Too Many Requests","errors":[{"reason":"rateLimitExceeded"}]}}"#;
        let invalid =
            r#"{"error":{"code":400,"message":"Invalid value","errors":[{"reason":"invalid"}]}}"#;
        let cases = [
            ("403 Forbidden", denied, Some(ErrorCode::PermissionDenied)),
            ("403 Forbidden", limited, Some(ErrorCode::RateLimited)),
            ("429 Too Many Requests", many, Some(ErrorCode::RateLimited)),
            ("400 Bad Request", invalid, None),
        ];

        for (status, body, code) in cases {
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut client = over(
                &Server::replying([answer]),
                Throttle::new("gcal").waiting(Duration::ZERO),
            );

            let err = client
                .add_item_stream("c1", EVENT.as_bytes())
                .expect_err("refused");

            assert_eq!(crate::error::code(&err), code, "{status} {body}: {err:#}");
            let parks = !status.starts_with("429");
            let failure = crate::sync::invitation::Failure::classify(err);
            assert_eq!(failure.parks(), parks, "{status} {body}");
        }
    }

    /// A calendar the user hid in the Google UI is still the account's:
    /// left out of the listing, it would read as deleted.
    #[test]
    fn the_calendar_list_names_hidden_calendars() {
        let body = r#"{"items":[{"id":"c1","summary":"Hidden","hidden":true}]}"#;
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let server = Server::replying([answer]);
        let mut client = over(&server, Throttle::new("gcal"));

        let calendars = client.list_collections().unwrap();

        assert_eq!(calendars.len(), 1);
        let request = server.lines()[0].clone();
        assert!(request.contains("showHidden=true"), "{request}");
    }

    /// A stream an exchange failed on is in no state to carry the next one:
    /// the next request goes over a new connection.
    #[test]
    fn a_stream_that_failed_mid_exchange_is_reopened() {
        let body = r#"{"items":[{"id":"c1","summary":"Work"}]}"#;
        let server = Server::new(vec![
            vec![Step::Reset],
            vec![Step::Reply(json("200 OK", body))],
        ]);
        let mut client = over(&server, Throttle::new("gcal"));

        client.list_collections().expect_err("the stream reset");
        let calendars = client.list_collections().expect("a new connection");

        assert_eq!(calendars.len(), 1);
        assert_eq!(server.requests().len(), 2, "{:?}", server.requests());
    }

    /// An event deleted between its listing and its read is gone.
    ///
    /// Failing instead, it would fail the fetch of its calendar in every run
    /// until a listing took it away.
    #[test]
    fn an_event_missing_from_its_read_is_gone() {
        for status in ["404 Not Found", "410 Gone"] {
            let body = r#"{"error":{"code":404,"message":"Not Found"}}"#;
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut client = over(&Server::replying([answer]), Throttle::new("gcal"));

            let err = client
                .get_item_stream("c1", "e1", Vec::new())
                .expect_err("no event to read");

            assert!(Gone::is(&err), "{status}: {err:#}");
        }
    }

    /// An event deleted on Google before its delete is pushed counts as
    /// deleted, missing or kept as a cancelled tombstone.
    ///
    /// No delete is sent for it. Failing instead, the delete would be held
    /// as refused for good.
    #[test]
    fn a_delete_of_an_event_gone_already_counts_as_done() {
        let missing = r#"{"error":{"code":404,"message":"Not Found"}}"#;
        let cancelled = r#"{"id":"e1","status":"cancelled","etag":"\"1\""}"#;
        for (status, body) in [
            ("404 Not Found", missing),
            ("410 Gone", missing),
            ("200 OK", cancelled),
        ] {
            let server = Server::replying([json(status, body)]);
            let mut client = over(&server, Throttle::new("gcal"));

            client
                .delete_item("c1", "e1", None)
                .unwrap_or_else(|err| panic!("{status}: {err:#}"));

            assert_eq!(
                server.requests().len(),
                1,
                "{status}: {:?}",
                server.requests()
            );
        }
    }

    /// A full listing returns every event whole, so their bodies are read
    /// from it with no request.
    ///
    /// A series a resumed listing returns without its instances is read
    /// again, and so is any event of a calendar written since.
    #[test]
    fn the_bodies_of_a_full_listing_cost_no_request() {
        let full = r#"{"items":[
            {"id":"s1","iCalUID":"u1","etag":"\"1\"","status":"confirmed",
             "start":{"dateTime":"2026-11-26T10:00:00Z"},"end":{"dateTime":"2026-11-26T11:00:00Z"},
             "recurrence":["RRULE:FREQ=WEEKLY;COUNT=4"]},
            {"id":"s1_20261203T100000Z","iCalUID":"u1","etag":"\"2\"","status":"confirmed",
             "recurringEventId":"s1","originalStartTime":{"dateTime":"2026-12-03T10:00:00Z"},
             "start":{"dateTime":"2026-12-03T11:00:00Z"},"end":{"dateTime":"2026-12-03T12:00:00Z"}},
            {"id":"e1","iCalUID":"u2","etag":"\"3\"","status":"confirmed",
             "start":{"dateTime":"2026-11-27T10:00:00Z"},"end":{"dateTime":"2026-11-27T11:00:00Z"}}
        ],"nextSyncToken":"t1"}"#;
        let resumed = r#"{"items":[
            {"id":"s1","iCalUID":"u1","etag":"\"4\"","status":"confirmed",
             "start":{"dateTime":"2026-11-26T10:00:00Z"},"end":{"dateTime":"2026-11-26T11:00:00Z"},
             "recurrence":["RRULE:FREQ=WEEKLY;COUNT=5"]}
        ],"nextSyncToken":"t2"}"#;
        let server = Server::replying([json("200 OK", full), json("200 OK", resumed)]);
        let mut client = over(&server, Throttle::new("gcal"));

        let listed = client.enumerate("c1", None).unwrap();
        let mut bodies = BTreeMap::new();
        for entry in &listed.items {
            let mut body = Vec::new();
            let revision = client.get_item_stream("c1", &entry.id, &mut body).unwrap();
            assert_eq!(revision, entry.revision, "{}", entry.id);
            bodies.insert(entry.id.clone(), String::from_utf8(body).unwrap());
        }
        assert_eq!(
            server.requests().concat().len(),
            1,
            "{:?}",
            server.requests()
        );
        assert!(
            bodies["s1"].contains("RRULE:FREQ=WEEKLY;COUNT=4"),
            "{}",
            bodies["s1"]
        );
        assert!(bodies["s1"].contains("RECURRENCE-ID"), "{}", bodies["s1"]);
        assert!(bodies["e1"].contains("UID:u2"), "{}", bodies["e1"]);

        client.enumerate("c1", Some(b"t1")).unwrap();
        client
            .get_item_stream("c1", "s1", Vec::new())
            .expect_err("no answer left: the series is read again");
        assert_eq!(
            server.requests().concat().len(),
            3,
            "{:?}",
            server.requests()
        );
    }

    /// A resumed listing asks what the listing that issued its token asked.
    ///
    /// So a token Google refuses is the calendar's doing: the calendar is
    /// listed whole again.
    #[test]
    fn a_resumed_listing_asks_what_issued_its_token() {
        let answer = |status: &str, body: &str| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let answers = [
            answer("200 OK", r#"{"items":[],"nextSyncToken":"t1"}"#),
            answer("410 Gone", r#"{"error":{"code":410,"message":"Gone"}}"#),
            answer("200 OK", r#"{"items":[],"nextSyncToken":"t2"}"#),
        ];
        let server = Server::replying(answers);
        let mut client = over(&server, Throttle::new("gcal"));

        client.enumerate("c1", None).unwrap();
        let listed = client.enumerate("c1", Some(b"t1")).unwrap();

        assert!(listed.complete, "listed whole again");
        assert_eq!(listed.checkpoint.as_deref(), Some(&b"t2"[..]));
        let requests: Vec<String> = server
            .lines()
            .into_iter()
            .filter(|line| line.starts_with("GET "))
            .collect();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(
            requests[1].replace("&syncToken=t1", ""),
            requests[0],
            "{requests:?}"
        );
        assert_eq!(requests[2], requests[0], "{requests:?}");
    }

    /// A session answering `answers` in order, each a status and a JSON
    /// body, and what it was sent.
    fn answering(answers: &[(&str, &str)]) -> (GcalClient, Server) {
        let answers = answers.iter().map(|(status, body)| {
            let headers = match body.is_empty() {
                true => String::new(),
                false => format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    body.len()
                ),
            };
            format!("HTTP/1.1 {status}\r\n{headers}\r\n{body}").into_bytes()
        });
        let server = Server::replying(answers);
        (over(&server, Throttle::new("gcal")), server)
    }

    /// A daily series of four from 2026-11-23 at 13:00 UTC, the second
    /// occurrence moved to 15:00.
    const SERIES: &str = "BEGIN:VCALENDAR\r\n\
        VERSION:2.0\r\n\
        BEGIN:VEVENT\r\n\
        UID:series\r\n\
        DTSTART:20261123T130000Z\r\n\
        DTEND:20261123T140000Z\r\n\
        RRULE:FREQ=DAILY;COUNT=4\r\n\
        EXDATE:20261125T130000Z\r\n\
        SUMMARY:Daily\r\n\
        END:VEVENT\r\n\
        BEGIN:VEVENT\r\n\
        UID:series\r\n\
        RECURRENCE-ID:20261124T130000Z\r\n\
        DTSTART:20261124T150000Z\r\n\
        DTEND:20261124T160000Z\r\n\
        SUMMARY:Daily\r\n\
        END:VEVENT\r\n\
        END:VCALENDAR\r\n";

    const INSTANCE: &str = r#"{"items":[{"id":"S_20261124T130000Z","recurringEventId":"S","originalStartTime":{"dateTime":"2026-11-24T13:00:00Z"},"etag":"\"2\"","start":{"dateTime":"2026-11-24T13:00:00Z"},"end":{"dateTime":"2026-11-24T14:00:00Z"}}]}"#;

    /// A series imported with a moved occurrence lands on Google whole: the
    /// import, then the instance updated with the override.
    #[test]
    fn a_series_lands_with_its_moved_occurrence() {
        let master = r#"{"id":"S","etag":"\"1\"","iCalUID":"series","recurrence":["RRULE:FREQ=DAILY;COUNT=4"]}"#;
        let (mut client, server) = answering(&[
            ("200 OK", master),
            ("200 OK", INSTANCE),
            (
                "200 OK",
                r#"{"id":"S_20261124T130000Z","recurringEventId":"S","etag":"\"3\""}"#,
            ),
            ("200 OK", master),
            (
                "200 OK",
                r#"{"items":[{"id":"S_20261124T130000Z","recurringEventId":"S","etag":"\"3\""}]}"#,
            ),
        ]);

        let created = client.add_item_stream("c1", SERIES.as_bytes()).unwrap();

        assert_eq!(created.id, "S");
        assert_eq!(created.revision.as_deref(), Some(r#""1" "3""#));
        let requests = server.lines();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.split_once(' ').unwrap().0)
            .collect();
        assert_eq!(
            methods,
            ["POST", "GET", "PUT", "GET", "GET"],
            "{requests:#?}"
        );
        assert!(requests[0].contains("/events/import"), "{}", requests[0]);
        assert!(
            requests[2].contains("/events/S_20261124T130000Z"),
            "{}",
            requests[2]
        );
        let written = server.written(0);
        let update = &written[written.find("PUT ").unwrap()..];
        assert!(update.contains("2026-11-24T15:00:00"), "{update}");
    }

    /// An override in a zoned series names the instance Google lists in
    /// UTC: 10:00 in Paris on 2026-12-21 is the 09:00Z instance.
    #[test]
    fn a_zoned_override_names_the_instance_google_lists_in_utc() {
        let series = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:weekly\r\n\
            DTSTART;TZID=Europe/Paris:20261207T100000\r\n\
            DTEND;TZID=Europe/Paris:20261207T110000\r\n\
            RRULE:FREQ=WEEKLY;COUNT=4\r\n\
            EXDATE;TZID=Europe/Paris:20261214T100000\r\n\
            SUMMARY:Weekly\r\n\
            END:VEVENT\r\n\
            BEGIN:VEVENT\r\n\
            UID:weekly\r\n\
            RECURRENCE-ID;TZID=Europe/Paris:20261221T100000\r\n\
            DTSTART;TZID=Europe/Paris:20261221T140000\r\n\
            DTEND;TZID=Europe/Paris:20261221T150000\r\n\
            SUMMARY:Weekly\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let master = r#"{"id":"S","etag":"\"1\"","iCalUID":"weekly"}"#;
        let instance = r#"{"items":[{"id":"S_20261221T090000Z","recurringEventId":"S","originalStartTime":{"dateTime":"2026-12-21T09:00:00Z"},"etag":"\"2\"","start":{"dateTime":"2026-12-21T09:00:00Z"},"end":{"dateTime":"2026-12-21T10:00:00Z"}}]}"#;
        let (mut client, server) = answering(&[
            ("200 OK", master),
            ("200 OK", instance),
            (
                "200 OK",
                r#"{"id":"S_20261221T090000Z","recurringEventId":"S","etag":"\"3\""}"#,
            ),
            ("200 OK", master),
            ("200 OK", r#"{"items":[]}"#),
        ]);

        let created = client.add_item_stream("c1", series.as_bytes()).unwrap();

        assert_eq!(created.id, "S");
        let requests = server.lines();
        assert!(
            requests[2].starts_with("PUT ") && requests[2].contains("/events/S_20261221T090000Z"),
            "{requests:#?}"
        );
    }

    /// A meeting series is written telling nobody, its attendees added last
    /// with `sendUpdates=all`.
    ///
    /// One taken back for an override that did not land so told nobody,
    /// rather than an invitation and a cancellation.
    #[test]
    fn a_meeting_series_invites_its_attendees_once_whole() {
        let meeting = SERIES.replace(
            "SUMMARY:Daily\r\n",
            "SUMMARY:Daily\r\nORGANIZER:mailto:c1\r\nATTENDEE:mailto:ann@example.org\r\n",
        );
        let master = r#"{"id":"S","etag":"\"1\"","iCalUID":"series","recurrence":["RRULE:FREQ=DAILY;COUNT=4"]}"#;
        let (mut client, server) = answering(&[
            ("200 OK", master),
            ("200 OK", INSTANCE),
            (
                "200 OK",
                r#"{"id":"S_20261124T130000Z","recurringEventId":"S","etag":"\"3\""}"#,
            ),
            ("200 OK", master),
            ("200 OK", master),
            ("200 OK", r#"{"items":[]}"#),
        ]);

        client.add_item_stream("c1", meeting.as_bytes()).unwrap();

        let requests = server.lines();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.split_once(' ').unwrap().0)
            .collect();
        assert_eq!(
            methods[..4],
            ["POST", "GET", "PUT", "PATCH"],
            "{requests:#?}"
        );
        assert!(requests[0].contains("sendUpdates=none"), "{}", requests[0]);
        assert!(requests[2].contains("sendUpdates=none"), "{}", requests[2]);
        assert!(requests[3].contains("sendUpdates=all"), "{}", requests[3]);
        let written = server.written(0);
        let (silent, invite) = written.split_at(written.find("PATCH ").unwrap());
        assert!(!silent.contains("ann@example.org"), "{silent}");
        assert!(invite.contains("ann@example.org"), "{invite}");

        let (mut client, server) = answering(&[
            ("200 OK", r#"{"id":"S","etag":"\"1\""}"#),
            ("200 OK", r#"{"items":[]}"#),
            ("204 No Content", ""),
        ]);

        client
            .add_item_stream("c1", meeting.as_bytes())
            .unwrap_err();

        let last = server.lines().pop().unwrap();
        assert!(last.contains("sendUpdates=none"), "{last}");
        assert!(!server.written(0).contains("ann@example.org"));
    }

    /// An override of an occurrence the series does not have takes the
    /// series back, coded `unsupported`.
    #[test]
    fn a_series_whose_override_finds_no_occurrence_is_taken_back() {
        let (mut client, server) = answering(&[
            ("200 OK", r#"{"id":"S","etag":"\"1\""}"#),
            ("200 OK", r#"{"items":[]}"#),
            ("204 No Content", ""),
        ]);

        let err = client.add_item_stream("c1", SERIES.as_bytes()).unwrap_err();

        let failure = crate::error::Failure::of(&err);
        assert_eq!(failure.code, Some(ErrorCode::Unsupported), "{err:#}");
        let requests = server.lines();
        let last = requests.last().unwrap();
        assert!(
            last.starts_with("DELETE ") && last.contains("/events/S"),
            "{requests:#?}"
        );
    }

    /// A floating time, which Google cannot store, is anchored in the zone
    /// the calendar states.
    ///
    /// The write reports no revision, so the next sync reads it back.
    #[test]
    fn a_floating_time_is_anchored_in_the_calendars_zone() {
        let floating = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:floating\r\n\
            DTSTART:20261126T100000\r\n\
            DTEND:20261126T110000\r\n\
            SUMMARY:Floating\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let (mut client, server) = answering(&[
            ("200 OK", r#"{"id":"c1","timeZone":"Europe/Paris"}"#),
            ("200 OK", r#"{"id":"F","etag":"\"1\""}"#),
        ]);

        let created = client.add_item_stream("c1", floating.as_bytes()).unwrap();

        assert_eq!(created.revision, None);
        let written = server.written(0);
        let import = &written[written.find("POST ").unwrap()..];
        assert!(import.contains("2026-11-26T10:00:00"), "{import}");
        assert!(import.contains("Europe/Paris"), "{import}");
    }

    /// An event asking a Google Meet with no attendee to tell is inserted
    /// telling nobody.
    ///
    /// It was imported, and an import leaves the Meet's request pending.
    #[test]
    fn an_event_asking_a_meet_is_inserted_quietly() {
        let asking = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:meet\r\n\
            DTSTAMP:20260101T000000Z\r\n\
            DTSTART:20261126T100000Z\r\n\
            DTEND:20261126T110000Z\r\n\
            SUMMARY:Meet\r\n\
            X-PIMDIR-ONLINE-MEETING:TRUE\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let (mut client, server) = answering(&[("200 OK", r#"{"id":"M","etag":"\"1\""}"#)]);

        let created = client.add_item_stream("c1", asking.as_bytes()).unwrap();

        assert_eq!(created.revision, None);
        let written = server.written(0);
        let line = written.lines().next().unwrap();
        assert!(
            line.starts_with("POST /calendar/v3/calendars/c1/events?"),
            "{line}"
        );
        assert!(line.contains("sendUpdates=none"), "{line}");
        assert!(line.contains("conferenceDataVersion=1"), "{line}");
        assert!(written.contains("\"iCalUID\":\"meet\""), "{written}");
        assert!(written.contains("hangoutsMeet"), "{written}");
    }

    /// A calendar stating no zone anchors a floating time in the user's.
    #[test]
    fn a_floating_time_is_anchored_in_the_users_zone_without_the_calendars() {
        let floating = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:floating\r\n\
            DTSTART:20261126T100000\r\n\
            DTEND:20261126T110000\r\n\
            SUMMARY:Floating\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let (mut client, server) = answering(&[
            ("200 OK", r#"{"id":"c1"}"#),
            ("200 OK", r#"{"id":"F","etag":"\"1\""}"#),
        ]);
        client.floating_zone = "America/New_York";

        let created = client.add_item_stream("c1", floating.as_bytes()).unwrap();

        assert_eq!(created.revision, None);
        let written = server.written(0);
        let import = &written[written.find("POST ").unwrap()..];
        assert!(import.contains("2026-11-26T10:00:00"), "{import}");
        assert!(import.contains("America/New_York"), "{import}");
    }
}
