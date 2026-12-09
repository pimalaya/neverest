//! # Graph calendars
//!
//! The calendar half of [`GraphClient`]: the user's calendars as
//! collections, events as iCalendar through io-msgraph's `ical` projection.
//!
//! Graph's event delta runs only over a calendar view (a time window), and an
//! event leaving a sliding window would read as deleted everywhere else. So
//! each run lists a calendar's lone events and series masters in full, the
//! master's `changeKey` as revision, removals by absence; a series is one item.
//!
//! Graph has no conditional write for events, so an `If-Match` is checked
//! against the server's revision right before the write. A series is written
//! through its master, then each occurrence it sets apart through its
//! instance; a create whose occurrences do not all land is deleted again.
//!
//! Graph stores no floating time and states no zone for a calendar: one is
//! anchored in the user's zone ([`crate::zone`]) before the write, which then
//! reports no revision, so the next sync reads the event back.
//!
//! The invitation intents go through the event's own actions, `accept`,
//! `tentativelyAccept`, `decline` and `cancel`, Graph sending the iTIP
//! message with the comment.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    mem,
};

use anyhow::{Context, Result, bail};
use io_msgraph::v1::{
    client::MsgraphRun,
    field::MsgraphField,
    rest::users::{
        calendars::list::MsgraphCalendarListParams,
        events::{
            MsgraphAttendee, MsgraphEvent, MsgraphEventType,
            ical::{MSGRAPH_EVENT_ICAL_SELECT, MSGRAPH_EVENT_STASH_EXPAND},
            list::MsgraphEventListParams,
        },
    },
    send::{MSGRAPH_API_BASE, MsgraphNoResponse, MsgraphRequest, user_path},
};
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use log::{debug, trace, warn};
use pimalaya_cli::error::CodedError;
use serde_json::json;
use url::Url;

use super::{GraphClient, chain_not_found, is_not_found};
use crate::{
    calendar::{self, OccurrenceId, Occurrences},
    client::{EnumEntry, Enumeration, WrittenItem},
    collection::Collection,
    error::ErrorCode,
    sync::invitation::{Partstat, Refusal, occurrence_window},
    zone::UTC,
};

/// The `$select` of the enumeration: what tells an event's identity, its
/// kind and its revision.
const LIST_SELECT: &str = "id,changeKey,type,seriesMasterId";

/// The page size requested when listing events.
const PAGE_SIZE: u32 = 500;

/// How far either side of today an open-ended series is searched for
/// exceptions.
const OPEN_SERIES_YEARS: i16 = 5;

/// The longest window Graph lists a series' instances over.
const MAX_WINDOW_YEARS: i16 = 5;

impl GraphClient {
    /// Lists the user's calendars, keyed by id and named by their name.
    pub(super) fn list_calendars(&mut self) -> Result<Vec<Collection>> {
        Ok(self.calendars()?.0)
    }

    /// The id of the user's default calendar (`isDefaultCalendar`), the
    /// one an invitation lands in.
    pub(super) fn default_calendar(&mut self) -> Result<Option<String>> {
        Ok(self.calendars()?.1)
    }

    /// Lists the user's calendars, and names the default one.
    fn calendars(&mut self) -> Result<(Vec<Collection>, Option<String>)> {
        debug!("begin graph calendar listing");

        let params = MsgraphCalendarListParams {
            top: Some(100),
            ..Default::default()
        };
        let mut page = self
            .op(|graph| graph.app.msgraph_calendar_list(&mut graph.session, &params))
            .context("List calendars error")?;

        let mut collections = Vec::new();
        let mut default = None;
        loop {
            for calendar in page.value {
                if calendar.id.is_empty() {
                    continue;
                }
                let is_default = default.is_none() && calendar.is_default_calendar == Some(true);
                if is_default {
                    default = Some(calendar.id.clone());
                }
                let name = calendar
                    .name
                    .as_option()
                    .cloned()
                    .unwrap_or_else(|| calendar.id.clone());
                collections.push(Collection {
                    id: calendar.id,
                    name,
                    total: None,
                    unread: None,
                    role: is_default.then(|| String::from("default")),
                    takes_tasks: None,
                });
            }

            let Some(next) = page.next_link else {
                break;
            };
            page = self
                .op(|graph| graph.page_get(&next, None))
                .context("Follow calendar paging link error")?;
        }

        debug!("end of graph calendar listing");
        trace!("calendars: {}", collections.len());
        Ok((collections, default))
    }

    /// Enumerates a calendar's lone events and series masters, in full.
    pub(super) fn enumerate_calendar(&mut self, calendar: &str) -> Result<Enumeration> {
        debug!("begin graph events listing");
        trace!("calendar: {calendar}");

        let params = MsgraphEventListParams {
            top: Some(PAGE_SIZE),
            select: Some(LIST_SELECT),
            ..Default::default()
        };
        let mut page = self
            .op(|graph| {
                graph
                    .app
                    .msgraph_event_list(&mut graph.session, Some(calendar), &params)
            })
            .with_context(|| format!("List events of {calendar} error"))?;

        let mut events = Vec::new();
        loop {
            events.extend(page.value);

            let Some(next) = page.next_link else {
                break;
            };
            page = self
                .op(|graph| {
                    graph
                        .app
                        .msgraph_event_list_from_link(&mut graph.session, &next)
                })
                .with_context(|| format!("Page events of {calendar} error"))?;
        }

        let items: Vec<EnumEntry> = unique(events)?
            .into_iter()
            .filter(|event| !event.id.is_empty() && event.series_master_id.is_none())
            .map(|event| EnumEntry::bare(event.id, Default::default(), event.change_key))
            .collect();

        debug!("end of graph events listing");
        trace!("events: {}", items.len());
        Ok(Enumeration::round(items, Vec::new()))
    }

    /// Reads one event with everything the projection reads, its stash
    /// expanded.
    fn event(&mut self, id: &str) -> Result<MsgraphEvent> {
        self.op(|graph| {
            graph.app.msgraph_event_get(
                &mut graph.session,
                id,
                Some(MSGRAPH_EVENT_ICAL_SELECT),
                Some(MSGRAPH_EVENT_STASH_EXPAND),
            )
        })
        .with_context(|| format!("Get event {id} error"))
    }

    /// Reads an item: the event, and the exceptions of a series.
    ///
    /// Instances are listed with the projection's `$select`: the default one
    /// leaves out `originalStart`, an exception's `RECURRENCE-ID`. The third
    /// is the floor an open series starting before it was read from.
    fn series(&mut self, id: &str) -> Result<(MsgraphEvent, Vec<MsgraphEvent>, Option<String>)> {
        let master = self.event(id)?;
        if master.event_type != Some(MsgraphEventType::SeriesMaster) {
            return Ok((master, Vec::new(), None));
        }

        let today = Timestamp::now().to_zoned_datetime(TimeZone::UTC).date();
        let Some((windows, clipped)) = series_windows(&master, today) else {
            warn!("series {id} has no readable range, its exceptions are skipped");
            return Ok((master, Vec::new(), None));
        };
        let floor = windows
            .first()
            .filter(|_| clipped)
            .map(|(from, _)| from.clone());

        let params = MsgraphEventListParams {
            top: Some(PAGE_SIZE),
            select: Some(MSGRAPH_EVENT_ICAL_SELECT),
            ..Default::default()
        };

        let mut exceptions = Vec::new();
        for (start, end) in windows {
            let mut page = self
                .op(|graph| {
                    graph.app.msgraph_event_instance_list(
                        &mut graph.session,
                        id,
                        &start,
                        &end,
                        &params,
                    )
                })
                .with_context(|| format!("List instances of {id} error"))?;

            loop {
                exceptions.extend(
                    page.value
                        .into_iter()
                        .filter(|event| event.event_type == Some(MsgraphEventType::Exception)),
                );

                let Some(next) = page.next_link else {
                    break;
                };
                page = self
                    .op(|graph| {
                        graph
                            .app
                            .msgraph_event_list_from_link(&mut graph.session, &next)
                    })
                    .with_context(|| format!("Page instances of {id} error"))?;
            }
        }

        Ok((master, unique(exceptions)?, floor))
    }

    /// Reads one item of `collection` as iCalendar with the revision it
    /// corresponds to, noting an open series read from a later floor.
    fn calendar_item(&mut self, collection: &str, id: &str) -> Result<(String, Option<String>)> {
        let (master, exceptions, floor) = self.series(id)?;
        if let Some(floor) = floor {
            debug!("series {id} starts before {floor}, its exceptions before it are not read");
            self.clips.note(collection, id, &floor);
        }
        let exceptions: Vec<&MsgraphEvent> = exceptions.iter().collect();
        Ok((master.to_ical_series(&exceptions), master.change_key))
    }

    /// Streams the iCalendar objects of an id set of `calendar`.
    ///
    /// Each is committed with its master's `changeKey`; answers the events
    /// Graph answered 404, gone since they were listed.
    pub(super) fn fetch_events<S: Write>(
        &mut self,
        calendar: &str,
        ids: &[&str],
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        let mut gone = Vec::new();
        for id in ids {
            let (ical, revision) = match self.calendar_item(calendar, id) {
                Ok(item) => item,
                Err(err) if chain_not_found(&err) => {
                    debug!("event {id} gone before it was read");
                    gone.push(id.to_string());
                    continue;
                }
                Err(err) => return Err(err),
            };
            let mut sink = open(id).with_context(|| format!("Open body sink for {id} error"))?;
            sink.write_all(ical.as_bytes())
                .with_context(|| format!("Store event {id} error"))?;
            done(id, revision.as_deref(), sink)
                .with_context(|| format!("Commit event {id} error"))?;
        }
        Ok(gone)
    }

    /// Streams one item of `calendar` as an iCalendar object into `sink`,
    /// returning its revision.
    pub(super) fn get_event_stream(
        &mut self,
        calendar: &str,
        id: &str,
        mut sink: impl Write,
    ) -> Result<Option<String>> {
        let (ical, revision) = self.calendar_item(calendar, id)?;
        sink.write_all(ical.as_bytes())
            .with_context(|| format!("Stream event {id} error"))?;
        Ok(revision)
    }

    /// Creates an event from an iCalendar object in a calendar, then the
    /// occurrences a series sets apart, then the series' attendees.
    ///
    /// One read back without its UID (under Graph's own `iCalUId`) would be a
    /// second event for every other source: it is deleted again and the write
    /// refused, as is a series whose occurrences do not all land.
    pub(super) fn add_event(&mut self, calendar: &str, source: impl Read) -> Result<WrittenItem> {
        let (ical, anchored) = anchor(read_bytes(source)?, calendar, self.floating_zone)?;
        let occurrences = Occurrences::read(&ical)?;
        occurrences.refuse_ranges("Microsoft Graph")?;
        let mut event = MsgraphEvent::create_from_ical(&ical)?;
        let attendees = match occurrences.is_empty() {
            true => MsgraphField::Unset,
            false => mem::take(&mut event.attendees),
        };
        let uid = event.stashed_uid();

        let created = self
            .create(|graph| {
                graph
                    .app
                    .msgraph_event_create(&mut graph.session, Some(calendar), &event)
            })
            .with_context(|| format!("Create event in {calendar} error"))?;
        let stored = self.event(&created.id)?;

        if uid.is_some() && stored.stashed_uid() != uid {
            if let Err(err) = self.op(|graph| {
                graph
                    .app
                    .msgraph_event_delete(&mut graph.session, &created.id)
            }) {
                warn!(
                    "cannot delete event {} that lost its UID: {err}",
                    created.id
                );
            }
            bail!(
                "Graph did not keep the UID of the event created in {calendar}, \
                 so it would read back as another event"
            );
        }

        let mut revision = stored.change_key.clone();
        if !occurrences.is_empty() {
            if let Err(err) = self.write_occurrences(&stored, &occurrences, &[]) {
                if let Err(undo) = self.op(|graph| {
                    graph
                        .app
                        .msgraph_event_delete(&mut graph.session, &stored.id)
                }) {
                    warn!("cannot delete series {} again: {undo}", stored.id);
                }
                return Err(err.context(format!(
                    "Graph took the series created in {calendar} without its \
                     occurrences, so it was deleted again"
                )));
            }
            if let MsgraphField::Set(attendees) = attendees
                && !attendees.is_empty()
                && let Err(err) = self.invite(&stored.id, attendees)
            {
                if let Err(undo) = self.op(|graph| {
                    graph
                        .app
                        .msgraph_event_delete(&mut graph.session, &stored.id)
                }) {
                    warn!("cannot delete series {} again: {undo}", stored.id);
                }
                return Err(err.context(format!(
                    "Graph took the series created in {calendar} without its \
                     attendees, so it was deleted again"
                )));
            }
            revision = self.event(&stored.id).ok().and_then(|read| read.change_key);
        }

        Ok(WrittenItem {
            id: stored.id,
            revision: revision.filter(|_| !asks_meeting(&event) && !anchored),
        })
    }

    /// Replaces a series master from an iCalendar object, then the occurrences
    /// it sets apart through their instances.
    ///
    /// Only what changed against the server copy is sent, that copy serving
    /// the `If-Match` check too. A moved start or rule drops Graph's
    /// cancellations, which are then sent again.
    pub(super) fn update_event(
        &mut self,
        id: &str,
        source: impl Read,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        let (ical, anchored) = anchor(read_bytes(source)?, id, self.floating_zone)?;
        let occurrences = Occurrences::read(&ical)?;
        occurrences.refuse_ranges("Microsoft Graph")?;
        let (current, exceptions, _) = self.series(id)?;
        check_revision(id, &current, if_match)?;

        let exceptions: Vec<&MsgraphEvent> = exceptions.iter().collect();
        let base = current.to_ical_series(&exceptions);
        let patch = MsgraphEvent::update_from_ical(&ical, base.as_bytes())?;

        let updated = self
            .op(|graph| {
                graph
                    .app
                    .msgraph_event_update(&mut graph.session, id, &patch)
            })
            .with_context(|| format!("Update event {id} error"))?;

        let mut revision = updated.change_key;
        if !occurrences.is_empty() {
            let held = match patch.start.is_unset() && patch.recurrence.is_unset() {
                true => Occurrences::read(base.as_bytes())?.excluded,
                false => Vec::new(),
            };
            let master = self.event(id)?;
            self.write_occurrences(&master, &occurrences, &held)?;
            revision = self.event(id).ok().and_then(|read| read.change_key);
        }

        Ok(revision.filter(|_| !asks_meeting(&patch) && !anchored))
    }

    /// Adds `attendees` to series `id`, Graph telling them of the series and
    /// of each occurrence it sets apart.
    fn invite(&mut self, id: &str, attendees: Vec<MsgraphAttendee>) -> Result<()> {
        let patch = MsgraphEvent {
            attendees: MsgraphField::Set(attendees),
            ..Default::default()
        };
        self.op(|graph| {
            graph
                .app
                .msgraph_event_update(&mut graph.session, id, &patch)
        })
        .with_context(|| format!("Invite the attendees of series {id} error"))?;
        Ok(())
    }

    /// Writes the occurrences `master` sets apart through their instances.
    ///
    /// One cancelled is deleted, unless in `held` (Graph cancelled it
    /// already); one overridden is patched ([`instance_patch`]). An override
    /// of an occurrence the series lacks is refused, coded `unsupported`.
    fn write_occurrences(
        &mut self,
        master: &MsgraphEvent,
        occurrences: &Occurrences,
        held: &[OccurrenceId],
    ) -> Result<()> {
        let id = &master.id;

        for recurrence_id in &occurrences.excluded {
            if held.iter().any(|held| held.value == recurrence_id.value) {
                continue;
            }
            if let Some(instance) = self.instance(master, recurrence_id)? {
                self.cancel_instance(id, &instance.id, recurrence_id)?;
            }
        }

        for occurrence in &occurrences.overrides {
            let recurrence_id = &occurrence.recurrence_id;
            let instance = match self.instance(master, recurrence_id)? {
                Some(instance) => instance,
                None if occurrence.cancelled => continue,
                None => {
                    let message = format!(
                        "Microsoft Graph has no occurrence {recurrence_id} of series {id} \
                         to override"
                    );
                    return Err(CodedError::new(ErrorCode::Unsupported, message).into());
                }
            };

            if occurrence.cancelled {
                self.cancel_instance(id, &instance.id, recurrence_id)?;
                continue;
            }

            let series = occurrences.master.as_deref();
            let Some(patch) = instance_patch(&instance, &occurrence.document, series)? else {
                continue;
            };
            self.op(|graph| {
                graph
                    .app
                    .msgraph_event_update(&mut graph.session, &instance.id, &patch)
            })
            .with_context(|| format!("Override occurrence {recurrence_id} of {id} error"))?;
        }

        Ok(())
    }

    /// Deletes the instance of series `id` an occurrence cancels; one gone
    /// already counts as deleted.
    fn cancel_instance(
        &mut self,
        id: &str,
        instance: &str,
        recurrence_id: &OccurrenceId,
    ) -> Result<()> {
        match self.op(|graph| graph.app.msgraph_event_delete(&mut graph.session, instance)) {
            Err(err) if is_not_found(&err) => Ok(()),
            deleted => {
                deleted
                    .with_context(|| format!("Cancel occurrence {recurrence_id} of {id} error"))?;
                Ok(())
            }
        }
    }

    /// The id of the instance of series `id` that a `RECURRENCE-ID` value
    /// names in the form of the series' `DTSTART`. None found refuses.
    pub fn occurrence_event(&mut self, id: &str, recurrence_id: &str) -> Result<String> {
        let recurrence_id = &OccurrenceId::bare(recurrence_id);
        let master = self.event(id)?;
        if master.event_type != Some(MsgraphEventType::SeriesMaster) {
            return Err(anyhow::Error::new(Refusal(format!(
                "Event {id} is not a series, it has no occurrence {recurrence_id}"
            ))));
        }
        if occurrence_window(&recurrence_id.value).is_none() {
            return Err(anyhow::Error::new(Refusal(format!(
                "{recurrence_id} names no occurrence"
            ))));
        }

        match self.instance(&master, recurrence_id)? {
            Some(instance) => Ok(instance.id),
            None => Err(anyhow::Error::new(Refusal(format!(
                "Series {id} has no occurrence {recurrence_id}"
            )))),
        }
    }

    /// The instance of series `master` whose original start `recurrence_id`
    /// names, among those Graph lists two days either side of its date.
    ///
    /// It matches by the same instant, else by the value the projection
    /// writes for it (the wall time in the series' zone, or a date).
    fn instance(
        &mut self,
        master: &MsgraphEvent,
        recurrence_id: &OccurrenceId,
    ) -> Result<Option<MsgraphEvent>> {
        let id = &master.id;
        if master.event_type != Some(MsgraphEventType::SeriesMaster) {
            return Ok(None);
        }
        let Some((start, end)) = occurrence_window(&recurrence_id.value) else {
            return Ok(None);
        };

        let params = MsgraphEventListParams {
            top: Some(PAGE_SIZE),
            select: Some(MSGRAPH_EVENT_ICAL_SELECT),
            ..Default::default()
        };
        let mut page = self
            .op(|graph| {
                graph
                    .app
                    .msgraph_event_instance_list(&mut graph.session, id, &start, &end, &params)
            })
            .with_context(|| format!("List instances of {id} error"))?;

        loop {
            let found = page.value.into_iter().find(|instance| {
                instance.original_start.as_deref().is_some_and(|original| {
                    original
                        .parse()
                        .is_ok_and(|original| recurrence_id.starts_at(original, None))
                        || master.recurrence_id_of(original).as_deref()
                            == Some(recurrence_id.value.as_str())
                })
            });
            if found.is_some() {
                return Ok(found);
            }

            let Some(next) = page.next_link else {
                return Ok(None);
            };
            page = self
                .op(|graph| {
                    graph
                        .app
                        .msgraph_event_list_from_link(&mut graph.session, &next)
                })
                .with_context(|| format!("Page instances of {id} error"))?;
        }
    }

    /// Answers an invitation, Graph sending the reply to the organizer with
    /// `comment` (pimdir STORAGE Annex B.2 `calendar.reply`).
    ///
    /// Graph refuses it (400) on an event the account organises.
    pub fn reply_event(
        &mut self,
        id: &str,
        partstat: Partstat,
        comment: Option<&str>,
    ) -> Result<()> {
        let verb = match partstat {
            Partstat::Accepted => "accept",
            Partstat::Tentative => "tentativelyAccept",
            Partstat::Declined => "decline",
        };
        let body = json!({
            "comment": comment.unwrap_or_default(),
            "sendResponse": true,
        });

        self.event_action(id, verb, &body)
            .with_context(|| format!("Reply to event {id} error"))
    }

    /// Cancels a meeting the account organises (pimdir STORAGE Annex B.2
    /// `calendar.cancel`), Graph telling the attendees with `comment`.
    ///
    /// Graph refuses it (400) on an event the account does not organise.
    pub fn cancel_event(&mut self, id: &str, comment: Option<&str>) -> Result<()> {
        let body = json!({ "comment": comment.unwrap_or_default() });

        self.event_action(id, "cancel", &body)
            .with_context(|| format!("Cancel event {id} error"))
    }

    /// Posts one of an event's actions, which answer 202 with no body.
    fn event_action(&mut self, id: &str, verb: &str, body: &serde_json::Value) -> Result<()> {
        let user = user_path(&self.host.session.user_id)?;
        let path = format!("{user}/events/{id}/{verb}");
        let url = Url::parse(MSGRAPH_API_BASE)
            .and_then(|base| base.join(&path))
            .context("Cannot build the event action URL")?;

        self.create(|graph| {
            let request = MsgraphRequest::post_json(&graph.session.http_auth, url.clone(), body)?;
            graph.raw::<MsgraphNoResponse>(request)
        })?;
        Ok(())
    }

    /// Deletes an event, the whole series for a master, conditionally on
    /// `if_match`; one gone from the server already counts as deleted.
    pub(super) fn delete_event(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        match self.delete_event_once(id, if_match) {
            Err(err) if chain_not_found(&err) => {
                debug!("event {id} gone from the server already, its delete counts as done");
                Ok(())
            }
            deleted => deleted,
        }
    }

    fn delete_event_once(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        if if_match.is_some() {
            let current = self.event(id)?;
            check_revision(id, &current, if_match)?;
        }

        self.op(|graph| graph.app.msgraph_event_delete(&mut graph.session, id))
            .with_context(|| format!("Delete event {id} error"))?;
        Ok(())
    }
}

/// Drops the events a page boundary repeated, Graph overlapping
/// consecutive `nextLink` pages; one id read at two revisions is an error.
fn unique(events: Vec<MsgraphEvent>) -> Result<Vec<MsgraphEvent>> {
    let mut seen = BTreeMap::new();
    let mut unique = Vec::with_capacity(events.len());

    for event in events {
        match seen.get(&event.id) {
            None => {
                seen.insert(event.id.clone(), event.change_key.clone());
                unique.push(event);
            }
            Some(change_key) if *change_key == event.change_key => {}
            Some(_) => bail!(
                "Event {} listed twice at different revisions by Graph",
                event.id
            ),
        }
    }

    Ok(unique)
}

/// The windows a series' exceptions are read in (none past Graph's five
/// years), and whether an open one starts before the first: clipped.
///
/// An open-ended series is read within [`OPEN_SERIES_YEARS`] of `today`: one
/// born in 1604 (Outlook's year for a birthday without one) would take
/// dozens of requests for nothing.
fn series_windows(master: &MsgraphEvent, today: Date) -> Option<(Vec<(String, String)>, bool)> {
    let (start, end) = master.recurrence.as_option()?.bounds()?;
    let (start, end, clipped) = match end {
        Some(end) => (start, end.checked_add(1.day()).ok()?, false),
        None => {
            let years = OPEN_SERIES_YEARS.years();
            let floor = today.checked_sub(years).ok()?;
            let end = today.checked_add(years).ok()?;
            (start.max(floor), end, start < floor)
        }
    };

    let instant = |date: Date| -> Option<String> {
        let timestamp: Timestamp = date.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp();
        Some(timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
    };

    let mut windows = Vec::new();
    let mut from = start;
    while from < end {
        let longest = from
            .checked_add(MAX_WINDOW_YEARS.years())
            .ok()?
            .checked_sub(1.day())
            .ok()?;
        let to = longest.min(end);
        windows.push((instant(from)?, instant(to)?));
        from = to;
    }

    Some((windows, clipped))
}

/// Refuses a write when the event moved on Graph since `if_match`.
fn check_revision(id: &str, current: &MsgraphEvent, if_match: Option<&str>) -> Result<()> {
    match if_match {
        Some(expected) if current.change_key.as_deref() != Some(expected) => {
            bail!("Event {id} changed on Graph since the last sync, the next run picks the edit up")
        }
        _ => Ok(()),
    }
}

/// Whether the written event asks for an online meeting
/// (`X-PIMDIR-ONLINE-MEETING`, pimdir STORAGE Annex B.1).
///
/// Its write then reports no revision: the next sync reads the event back,
/// the meeting's `CONFERENCE` in and the request property out.
fn asks_meeting(event: &MsgraphEvent) -> bool {
    event.is_online_meeting.as_option() == Some(&true)
}

/// The patch taking `instance` to the occurrence `document` holds, `None`
/// when it holds nothing new.
///
/// An occurrence diffs against `master` (its times against the instance): the
/// listed instance shows Graph's own free/busy, sensitivity and importance,
/// which a diff against it would clear. An exception diffs against itself.
fn instance_patch(
    instance: &MsgraphEvent,
    document: &[u8],
    master: Option<&[u8]>,
) -> Result<Option<MsgraphEvent>> {
    let listed = instance.to_ical();
    let held = MsgraphEvent::instance_update_from_ical(document, listed.as_bytes())?;
    let master = match master {
        Some(master) if instance.event_type != Some(MsgraphEventType::Exception) => master,
        _ => return Ok(held),
    };

    let mut patch = MsgraphEvent::instance_update_from_ical(document, master)?.unwrap_or_default();
    let held = held.unwrap_or_default();
    patch.start = held.start;
    patch.end = held.end;
    patch.is_all_day = held.is_all_day;

    Ok((patch != MsgraphEvent::default()).then_some(patch))
}

/// `ical` with its floating times anchored in `zone`, the user's, and whether
/// it held any; `what` names the write in the log.
fn anchor(ical: Vec<u8>, what: &str, zone: &str) -> Result<(Vec<u8>, bool)> {
    if !calendar::has_floating(&ical)? {
        return Ok((ical, false));
    }

    warn!("{what} holds a floating time, which Graph cannot store: anchored in {zone}");
    let zone = (zone != UTC).then_some(zone);
    Ok((calendar::anchor_floating(&ical, zone)?, true))
}

/// Reads a whole body.
fn read_bytes(mut source: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    source
        .read_to_end(&mut bytes)
        .context("Read the iCalendar object to push to Graph error")?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use io_msgraph::v1::{
        field::MsgraphField,
        rest::users::events::{
            MsgraphPatternedRecurrence, MsgraphRecurrenceRange, MsgraphRecurrenceRangeType,
        },
    };

    use super::*;
    use crate::{
        error::Failure,
        msgraph::client::GraphKind,
        scripted::{Server, Step},
    };

    /// A calendar session over a scripted server of one connection.
    fn session(script: Vec<Step>) -> (GraphClient, Server) {
        GraphClient::scripted_as(GraphKind::Calendar, vec![script], &[])
    }

    /// A daily series of four from 2026-11-23 at 13:00 UTC, the third
    /// occurrence excluded and the second moved to 15:00.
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

    /// The series master as Graph reads it back, at `change_key`.
    fn master(change_key: &str) -> Step {
        Step::ok(json!({
            "id": "S",
            "changeKey": change_key,
            "type": "seriesMaster",
            "subject": "Daily",
            "start": { "dateTime": "2026-11-23T13:00:00.0000000", "timeZone": "UTC" },
            "end": { "dateTime": "2026-11-23T14:00:00.0000000", "timeZone": "UTC" },
            "recurrence": {
                "pattern": { "type": "daily", "interval": 1 },
                "range": { "type": "numbered", "startDate": "2026-11-23", "numberOfOccurrences": 4 },
            },
            "singleValueExtendedProperties": [{
                "id": "String {c8e5e5cf-3f6c-4f0a-9d4e-52f1e7b2a9d3} Name pimalaya-ical",
                "value": "UID:series",
            }],
        }))
    }

    /// The instances of the series listed around one date: the occurrence
    /// that started at `original`, if any.
    fn instances(original: Option<(&str, &str)>) -> Step {
        let value: Vec<serde_json::Value> = original
            .into_iter()
            .map(|(id, original)| {
                json!({
                    "id": id,
                    "type": "occurrence",
                    "seriesMasterId": "S",
                    "originalStart": original,
                    "subject": "Daily",
                    "start": { "dateTime": original.trim_end_matches('Z'), "timeZone": "UTC" },
                    "end": { "dateTime": "2026-11-24T14:00:00", "timeZone": "UTC" },
                })
            })
            .collect();
        Step::ok(json!({ "value": value }))
    }

    fn no_content() -> Step {
        Step::Reply(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec())
    }

    /// A series created with an excluded and a moved occurrence lands on
    /// Graph whole: the excluded instance deleted, the moved one patched.
    #[test]
    fn a_series_lands_with_its_excluded_and_its_moved_occurrence() {
        let (mut client, server) = session(vec![
            Step::json(201, &json!({ "id": "S", "changeKey": "c0" })),
            master("c1"),
            instances(Some(("I25", "2026-11-25T13:00:00Z"))),
            no_content(),
            instances(Some(("I24", "2026-11-24T13:00:00Z"))),
            Step::ok(json!({ "id": "I24" })),
            master("c2"),
        ]);

        let written = client.add_event("cal", SERIES.as_bytes()).unwrap();

        assert_eq!(written.id, "S");
        assert_eq!(written.revision.as_deref(), Some("c2"));
        let requests = server.requests().remove(0);
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request.split_once(' ').unwrap().0)
            .collect();
        assert_eq!(
            methods,
            ["POST", "GET", "GET", "DELETE", "GET", "PATCH", "GET"],
            "{requests:#?}"
        );
        assert!(requests[3].ends_with("/me/events/I25"), "{}", requests[3]);
        assert!(requests[5].ends_with("/me/events/I24"), "{}", requests[5]);
        let written = server.written(0);
        let patch = &written[written.rfind("PATCH ").unwrap()..];
        assert!(patch.contains("2026-11-24T15:00:00"), "{patch}");
    }

    /// An override renaming an occurrence patches its subject alone, never
    /// clearing the importance, sensitivity and free/busy the instance shows.
    #[test]
    fn an_override_patches_what_it_changes_against_its_series() {
        let renamed = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:series\r\n\
            DTSTART:20261123T130000Z\r\n\
            DTEND:20261123T140000Z\r\n\
            RRULE:FREQ=DAILY;COUNT=4\r\n\
            SUMMARY:Daily\r\n\
            END:VEVENT\r\n\
            BEGIN:VEVENT\r\n\
            UID:series\r\n\
            RECURRENCE-ID:20261124T130000Z\r\n\
            DTSTART:20261124T130000Z\r\n\
            DTEND:20261124T140000Z\r\n\
            SUMMARY:Daily, renamed\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let instance = Step::ok(json!({ "value": [{
            "id": "I24",
            "type": "occurrence",
            "seriesMasterId": "S",
            "originalStart": "2026-11-24T13:00:00Z",
            "subject": "Daily",
            "start": { "dateTime": "2026-11-24T13:00:00", "timeZone": "UTC" },
            "end": { "dateTime": "2026-11-24T14:00:00", "timeZone": "UTC" },
            "importance": "high",
            "sensitivity": "private",
            "showAs": "free",
        }] }));
        let (mut client, server) = session(vec![
            Step::json(201, &json!({ "id": "S", "changeKey": "c0" })),
            master("c1"),
            instance,
            Step::ok(json!({ "id": "I24" })),
            master("c2"),
        ]);

        client.add_event("cal", renamed.as_bytes()).unwrap();

        let written = server.written(0);
        let patch = &written[written.rfind("PATCH ").unwrap()..];
        let patch = &patch[..patch.find("GET ").unwrap()];
        assert!(patch.contains("Daily, renamed"), "{patch}");
        for key in ["importance", "sensitivity", "showAs", "start", "end"] {
            assert!(!patch.contains(&format!("\"{key}\"")), "{key}: {patch}");
        }
    }

    /// An override of an occurrence the series lacks takes the series back:
    /// refused, coded `unsupported`, kept for the next run, not half-written.
    #[test]
    fn a_series_whose_override_finds_no_occurrence_is_taken_back() {
        let (mut client, server) = session(vec![
            Step::json(201, &json!({ "id": "S", "changeKey": "c0" })),
            master("c1"),
            instances(Some(("I25", "2026-11-25T13:00:00Z"))),
            no_content(),
            instances(None),
            no_content(),
        ]);

        let err = client.add_event("cal", SERIES.as_bytes()).unwrap_err();

        let failure = Failure::of(&err);
        assert_eq!(failure.code, Some(ErrorCode::Unsupported), "{err:#}");
        assert!(format!("{err:#}").contains("20261124T130000Z"), "{err:#}");
        let requests = server.requests().remove(0);
        assert!(
            requests.last().unwrap().ends_with("/me/events/S"),
            "{requests:#?}"
        );
        assert!(requests.last().unwrap().starts_with("DELETE "));
    }

    /// A meeting series gets its attendees last, once its occurrences landed:
    /// Graph mails them on any write carrying them, so the create sends none.
    ///
    /// A series taken back for an occurrence that did not land so told nobody.
    #[test]
    fn a_meeting_series_invites_its_attendees_once_whole() {
        let meeting = SERIES.replace(
            "SUMMARY:Daily\r\nEND:VEVENT\r\nBEGIN:VEVENT",
            "SUMMARY:Daily\r\nORGANIZER:mailto:me@example.org\r\n\
             ATTENDEE;CN=Ann:mailto:ann@example.org\r\nEND:VEVENT\r\nBEGIN:VEVENT",
        );
        let landing = vec![
            Step::json(201, &json!({ "id": "S", "changeKey": "c0" })),
            master("c1"),
            instances(Some(("I25", "2026-11-25T13:00:00Z"))),
            no_content(),
            instances(Some(("I24", "2026-11-24T13:00:00Z"))),
            Step::ok(json!({ "id": "I24" })),
            Step::ok(json!({ "id": "S" })),
            master("c2"),
        ];
        let (mut client, server) = session(landing);

        client.add_event("cal", meeting.as_bytes()).unwrap();

        let written = server.written(0);
        let create = &written[..written.find("GET ").unwrap()];
        assert!(!create.contains("ann@example.org"), "{create}");
        let invite = &written[written.rfind("PATCH ").unwrap()..];
        assert!(invite.contains("/me/events/S"), "{invite}");
        assert!(invite.contains("ann@example.org"), "{invite}");

        let (mut client, server) = session(vec![
            Step::json(201, &json!({ "id": "S", "changeKey": "c0" })),
            master("c1"),
            instances(Some(("I25", "2026-11-25T13:00:00Z"))),
            no_content(),
            instances(None),
            no_content(),
        ]);

        client.add_event("cal", meeting.as_bytes()).unwrap_err();

        let written = server.written(0);
        assert!(!written.contains("ann@example.org"), "{written}");
    }

    /// A floating time is anchored in the user's zone (10:00 stays 10:00 where
    /// they read it) and the write reports no revision, read back next sync.
    #[test]
    fn a_floating_time_is_anchored_in_the_users_zone() {
        let floating = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:floating\r\n\
            DTSTART:20261126T100000\r\n\
            DTEND:20261126T110000\r\n\
            SUMMARY:Floating\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        for zone in ["Europe/Paris", UTC] {
            let (mut client, server) = session(vec![
                Step::json(201, &json!({ "id": "F", "changeKey": "c0" })),
                Step::ok(json!({
                    "id": "F",
                    "changeKey": "c1",
                    "singleValueExtendedProperties": [{
                        "id": "String {c8e5e5cf-3f6c-4f0a-9d4e-52f1e7b2a9d3} Name pimalaya-ical",
                        "value": "UID:floating",
                    }],
                })),
            ]);
            client.floating_zone = zone;

            let written = client.add_event("cal", floating.as_bytes()).unwrap();

            assert_eq!(written.revision, None);
            let written = server.written(0);
            let create = &written[..written.find("GET ").unwrap()];
            assert!(create.contains("2026-11-26T10:00:00"), "{create}");
            let stated = format!("\"timeZone\":\"{zone}\"");
            assert!(create.contains(&stated), "{create}");
        }
    }

    /// An event without a `DESCRIPTION` is created with no body, which
    /// Exchange would rewrite a moment later.
    ///
    /// One with a description keeps it.
    #[test]
    fn an_event_without_description_is_created_with_no_body() {
        let plain = "BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:plain\r\n\
            DTSTART:20261126T100000Z\r\n\
            DTEND:20261126T110000Z\r\n\
            SUMMARY:Plain\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let described = plain.replace(
            "SUMMARY:Plain\r\n",
            "SUMMARY:Plain\r\nDESCRIPTION:Notes\r\n",
        );

        for (ical, body) in [(plain.to_owned(), false), (described, true)] {
            let (mut client, server) = session(vec![
                Step::json(201, &json!({ "id": "P", "changeKey": "c0" })),
                Step::ok(json!({
                    "id": "P",
                    "changeKey": "c0",
                    "singleValueExtendedProperties": [{
                        "id": "String {c8e5e5cf-3f6c-4f0a-9d4e-52f1e7b2a9d3} Name pimalaya-ical",
                        "value": "UID:plain",
                    }],
                })),
            ]);

            let written = client.add_event("cal", ical.as_bytes()).unwrap();

            assert_eq!(written.revision.as_deref(), Some("c0"));
            let written = server.written(0);
            let create = &written[..written.find("GET ").unwrap()];
            assert_eq!(create.contains("\"body\""), body, "{create}");
        }
    }

    /// A yearly all-day series master with no end, from `start`.
    fn open_series(start: Date) -> Step {
        let day = start.strftime("%Y-%m-%d").to_string();
        Step::ok(json!({
            "id": "S",
            "changeKey": "c1",
            "type": "seriesMaster",
            "subject": "Birthday",
            "isAllDay": true,
            "start": { "dateTime": format!("{day}T00:00:00.0000000"), "timeZone": "UTC" },
            "end": { "dateTime": format!("{day}T00:00:00.0000000"), "timeZone": "UTC" },
            "recurrence": {
                "pattern": {
                    "type": "absoluteYearly",
                    "interval": 1,
                    "month": start.month(),
                    "dayOfMonth": start.day(),
                },
                "range": { "type": "noEnd", "startDate": day, "endDate": "0001-01-01" },
            },
        }))
    }

    /// An open series older than its window is served, noted read from the
    /// window's floor; one starting inside it is noted nowhere.
    #[test]
    fn an_open_series_older_than_its_window_is_noted_read_from_its_floor() {
        let today = Timestamp::now().to_zoned_datetime(TimeZone::UTC).date();
        let floor = today.checked_sub(OPEN_SERIES_YEARS.years()).unwrap();
        let empty = || Step::ok(json!({ "value": [] }));

        let born: Date = "1604-03-12".parse().unwrap();
        let (mut client, server) = session(vec![open_series(born), empty(), empty(), empty()]);
        let mut body = Vec::new();

        let revision = client.get_item_stream("cal", "S", &mut body).unwrap();

        assert_eq!(revision.as_deref(), Some("c1"));
        assert!(String::from_utf8(body).unwrap().contains("RRULE:"));
        let requests = server.requests().remove(0);
        let floor = floor.strftime("%Y-%m-%d").to_string();
        let asked = format!("startDateTime={floor}T00%3A00%3A00Z");
        assert!(requests[1].contains(&asked), "{requests:#?}");
        let floor = format!("{floor}T00:00:00Z");
        let noted = (String::from("cal"), String::from("S"), floor);
        assert_eq!(client.clips.noted(), [noted]);

        let born = today.checked_sub(1.year()).unwrap();
        let (mut client, _server) = session(vec![open_series(born), empty(), empty()]);

        client.get_item_stream("cal", "S", Vec::new()).unwrap();

        assert_eq!(client.clips.noted(), []);
    }

    fn event(id: &str, change_key: &str) -> MsgraphEvent {
        MsgraphEvent {
            id: id.into(),
            change_key: Some(change_key.into()),
            ..Default::default()
        }
    }

    #[test]
    fn series_windows_span_the_range_within_what_graph_allows() {
        let series = |range_type, start: &str, end: &str| MsgraphEvent {
            recurrence: MsgraphField::Set(MsgraphPatternedRecurrence {
                range: MsgraphRecurrenceRange {
                    range_type: Some(range_type),
                    start_date: Some(start.into()),
                    end_date: Some(end.into()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let today: Date = "2026-10-04".parse().unwrap();
        let windows = |range_type, start, end| {
            let (windows, clipped) =
                series_windows(&series(range_type, start, end), today).unwrap();
            let open = range_type == MsgraphRecurrenceRangeType::NoEnd;
            assert_eq!(clipped, open && start < "2021-10-04", "{start}");
            windows
        };
        let pair = |from: &str, to: &str| (format!("{from}T00:00:00Z"), format!("{to}T00:00:00Z"));

        assert_eq!(
            windows(
                MsgraphRecurrenceRangeType::EndDate,
                "2026-08-14",
                "2026-09-30"
            ),
            [pair("2026-08-14", "2026-10-01")]
        );
        assert_eq!(
            windows(
                MsgraphRecurrenceRangeType::EndDate,
                "2020-01-01",
                "2031-12-31"
            ),
            [
                pair("2020-01-01", "2024-12-31"),
                pair("2024-12-31", "2029-12-30"),
                pair("2029-12-30", "2032-01-01"),
            ]
        );
        assert_eq!(
            windows(
                MsgraphRecurrenceRangeType::NoEnd,
                "1604-03-12",
                "0001-01-01"
            ),
            [
                pair("2021-10-04", "2026-10-03"),
                pair("2026-10-03", "2031-10-02"),
                pair("2031-10-02", "2031-10-04"),
            ]
        );
        assert_eq!(
            windows(
                MsgraphRecurrenceRangeType::NoEnd,
                "2026-08-14",
                "0001-01-01"
            ),
            [
                pair("2026-08-14", "2031-08-13"),
                pair("2031-08-13", "2031-10-04")
            ]
        );
    }

    #[test]
    fn an_event_repeated_across_pages_lists_once() {
        let events = vec![event("A", "1"), event("B", "1"), event("B", "1")];
        let ids: Vec<String> = unique(events)
            .unwrap()
            .into_iter()
            .map(|event| event.id)
            .collect();

        assert_eq!(ids, ["A", "B"]);
    }

    #[test]
    fn an_event_repeated_at_another_revision_is_refused() {
        assert!(unique(vec![event("A", "1"), event("A", "2")]).is_err());
    }

    #[test]
    fn a_write_against_a_moved_event_is_refused() {
        let current = MsgraphEvent {
            change_key: Some("v2".into()),
            ..Default::default()
        };

        assert!(check_revision("e1", &current, Some("v2")).is_ok());
        assert!(check_revision("e1", &current, Some("v1")).is_err());
    }
}
