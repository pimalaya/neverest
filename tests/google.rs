//! # Google
//!
//! Live plumbing tests against Google: Gmail, People and Calendar, on the
//! Pimalaya Workspace user. Ignored by default.
//!
//! The protocol crates are tested live on their own and the sync on local
//! servers, so these prove the adapters in between: each runs two replicas
//! of one account against one collection (see tests/common), one pushing
//! what the other pulls through its delta round.
//!
//! Everything a run creates is named `neverest-live-<millis>` and deleted
//! however the run ends. A calendar test works in its own calendar,
//! `pimalaya-live-neverest-<purpose>`, never deleted, since Google caps the
//! calendars a user may create a day.
//!
//! Run with a service account key holding domain-wide delegation:
//!
//! ```sh
//! GOOGLE_SERVICE_ACCOUNT_KEY_FILE=key.json \
//! cargo test --test google -- --ignored --test-threads=1
//! ```

#![cfg(any(feature = "gmail", feature = "gpeople", feature = "gcal"))]

mod common;

use io_free_hosts::net::proxy::NetProxy;

#[cfg(feature = "gcal")]
use io_gcal::v3::{
    client::{GcalRun, GcalSession},
    rest::calendars::GcalCalendar,
};
#[cfg(feature = "gmail")]
use io_gmail::v1::{
    client::{GmailRun, GmailSession},
    rest::{labels::GmailLabel, messages::list::GmailMessageListParams},
};
#[cfg(feature = "gpeople")]
use io_gpeople::v1::{
    client::{GpeopleRun, GpeopleSession},
    rest::people::{GpeoplePersonField, GpeopleReadSourceType},
    send::GpeopleSendError,
};

use crate::common::*;

#[cfg(feature = "gmail")]
const GMAIL_SCOPES: &[&str] = &["https://mail.google.com/"];
#[cfg(feature = "gpeople")]
const CONTACTS_SCOPES: &[&str] = &["https://www.googleapis.com/auth/contacts"];
/// The events and the calendar list the gcal source reads, as the Android
/// app asks them, plus the calendars the tests create when absent.
#[cfg(feature = "gcal")]
const CALENDAR_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
    "https://www.googleapis.com/auth/calendar.calendars",
];

/// A message added to a label crosses, its flags cross back, a fresh replica
/// reads both, and a removal archives it rather than deleting it.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gmail")]
fn a_gmail_label_syncs_both_ways() {
    let token = google_token(GMAIL_SCOPES);
    let connect = || gmail(&token);
    let label = tag();
    let label_id = connect()
        .call(|app, session| {
            let label = GmailLabel {
                name: label.clone(),
                ..Default::default()
            };
            app.gmail_label_create(session, &label)
        })
        .expect("create the label")
        .id;

    let messages = || {
        let query = format!("rfc822msgid:{label}@pimalaya.org");
        let params = GmailMessageListParams {
            q: Some(&query),
            include_spam_trash: true,
            ..Default::default()
        };
        connect()
            .call(|app, session| app.gmail_message_list(session, &params))
            .expect("list the run's messages")
            .messages
    };

    with_cleanup(
        || {
            let a = Replica::open("gmail", "", &token);
            let b = Replica::open("gmail", "", &token);

            a.sync(&label);
            b.sync(&label);

            a.add(&label, &message(&label, "google@pimalaya.org"), &["\\Seen"]);
            a.sync(&label);

            b.sync_until(&label, "the message reaches the other replica", |b| {
                b.item(&label, &label)
                    .is_some_and(|item| flags(&item).contains("\\Seen"))
            });

            let item = b.item(&label, &label).unwrap();
            let mut set = flags(&item);
            set.insert(String::from("\\Flagged"));
            let set: Vec<&str> = set.iter().map(String::as_str).collect();
            b.set_flags(&label, item.seq, &set);
            b.sync(&label);

            a.sync_until(&label, "the star reaches the first replica", |a| {
                a.item(&label, &label)
                    .is_some_and(|item| flags(&item).contains("\\Flagged"))
            });

            let c = Replica::open("gmail", "", &token);
            c.sync(&label);
            let item = c.item(&label, &label).expect("a full round reads it");
            assert!(flags(&item).contains("\\Flagged"), "with its star");
            assert!(
                c.body(&item).contains("Sent by the neverest live tests."),
                "and its body",
            );

            let seq = a.item(&label, &label).unwrap().seq;
            a.remove(&label, seq);
            a.sync(&label);

            b.sync_until(&label, "the removal reaches the other replica", |b| {
                b.item(&label, &label).is_none()
            });
            assert_eq!(
                messages().len(),
                1,
                "a removal drops the label and keeps the message",
            );
        },
        || {
            let mut client = connect();
            for message in messages() {
                if let Err(err) = client
                    .app
                    .gmail_message_delete(&mut client.session, &message.id)
                {
                    eprintln!("WARNING: leftover message {}: {err:?}", message.id);
                }
            }
            if let Err(err) = client
                .app
                .gmail_label_delete(&mut client.session, &label_id)
            {
                eprintln!("WARNING: leftover label {label}: {err:?}");
            }
        },
    );
}

/// A message sent to oneself over Gmail's IMAP and SMTP lands once in Sent.
///
/// Its copy is asked in Sent, which Gmail's SMTP files itself: the inbox copy
/// stays unread, and Sent holds the message once.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(all(feature = "gmail", feature = "imap", feature = "smtp"))]
fn a_message_sent_to_oneself_over_gmail_smtp_stays_unread() {
    use io_gmail::v1::rest::messages::GmailMessageFormat;

    const SENT: &str = "[Gmail]/Sent Mail";

    let token = google_token(GMAIL_SCOPES);
    let tag = tag();
    let user = GOOGLE_SUBJECT;
    let auth = |protocol: &str| {
        format!(
            "{protocol}.sasl.xoauth2.username = \"{user}\"\n\
             {protocol}.sasl.xoauth2.token.command = \"printenv {TOKEN_VAR}\"\n"
        )
    };
    let lines = format!(
        "imap.server = \"imap.gmail.com\"\n{}\
         imap.collection.filter.include = [\"INBOX\", \"{SENT}\"]\n\
         mail.filter.since = \"1d\"\n\
         smtp.server = \"smtp.gmail.com\"\n{}",
        auth("imap"),
        auth("smtp"),
    );
    let body = format!(
        "From: Neverest <{user}>\r\n\
         To: {user}\r\n\
         Subject: {tag}\r\n\
         Date: {}\r\n\
         Message-ID: <{tag}@pimalaya.org>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         Sent by the neverest live tests.\r\n",
        chrono::Utc::now().to_rfc2822(),
    );
    let connect = || gmail(&token);
    let messages = || {
        let query = format!("rfc822msgid:{tag}@pimalaya.org");
        let params = GmailMessageListParams {
            q: Some(&query),
            include_spam_trash: true,
            ..Default::default()
        };
        let mut client = connect();
        let found = client
            .app
            .gmail_message_list(&mut client.session, &params)
            .expect("list the run's messages");
        found
            .messages
            .iter()
            .map(|message| {
                let headers = ["Date", "Message-ID"];
                client
                    .app
                    .gmail_message_get(
                        &mut client.session,
                        &message.id,
                        GmailMessageFormat::Metadata,
                        &headers,
                    )
                    .expect("get the message")
            })
            .collect::<Vec<_>>()
    };

    with_cleanup(
        || {
            let a = Replica::with_config("imap", &lines, &token);
            a.sync_keys(&["INBOX", SENT], &[0]);

            a.send(SENT, &body, user, Some(SENT));
            a.sync_keys(&["INBOX", SENT], &[0]);
            a.sync_until("INBOX", "the message is delivered", |a| {
                a.item("INBOX", &tag).is_some()
            });
            a.sync_keys(&["INBOX", SENT], &[0]);

            let found = messages();
            for message in &found {
                eprintln!(
                    "{} {:?} {:?}",
                    message.id, message.label_ids, message.payload
                );
            }
            let sent = found
                .iter()
                .filter(|message| message.label_ids.iter().any(|id| id == "SENT"))
                .count();
            assert_eq!(sent, 1, "Sent holds the message once");
            let inbox = found
                .iter()
                .find(|message| message.label_ids.iter().any(|id| id == "INBOX"))
                .expect("the inbox copy");
            assert!(
                inbox.label_ids.iter().any(|id| id == "UNREAD"),
                "the inbox copy stays unread: {:?}",
                inbox.label_ids,
            );
            assert_eq!(a.items(SENT, &tag).len(), 1, "the store binds one copy");
        },
        || {
            let mut client = connect();
            for message in messages() {
                if let Err(err) = client
                    .app
                    .gmail_message_delete(&mut client.session, &message.id)
                {
                    eprintln!("WARNING: leftover message {}: {err:?}", message.id);
                }
            }
        },
    );
}

/// A message sent through `messages.send` with its copy asked in a label
/// other than SENT carries that label: one message, in SENT and the label,
/// and no second one imported.
///
/// The copy was dropped before, the row acknowledged with the label never
/// added (the live night of 2026-11-23).
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gmail")]
fn a_gmail_send_files_its_copy_in_another_label() {
    use io_gmail::v1::rest::messages::GmailMessageFormat;

    let token = google_token(GMAIL_SCOPES);
    let label = tag();
    let user = GOOGLE_SUBJECT;
    let connect = || gmail(&token);
    let label_id = connect()
        .call(|app, session| {
            let label = GmailLabel {
                name: label.clone(),
                ..Default::default()
            };
            app.gmail_label_create(session, &label)
        })
        .expect("create the label")
        .id;
    let body = format!(
        "From: Neverest <{user}>\r\n\
         To: {user}\r\n\
         Subject: {label}\r\n\
         Date: {}\r\n\
         Message-ID: <{label}@pimalaya.org>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         Sent by the neverest live tests.\r\n",
        chrono::Utc::now().to_rfc2822(),
    );
    let messages = || {
        let query = format!("subject:{label}");
        let params = GmailMessageListParams {
            q: Some(&query),
            include_spam_trash: true,
            ..Default::default()
        };
        let mut client = connect();
        let found = client
            .app
            .gmail_message_list(&mut client.session, &params)
            .expect("list the run's messages");
        found
            .messages
            .iter()
            .map(|message| {
                client
                    .app
                    .gmail_message_get(
                        &mut client.session,
                        &message.id,
                        GmailMessageFormat::Minimal,
                        &[],
                    )
                    .expect("get the message")
            })
            .collect::<Vec<_>>()
    };

    with_cleanup(
        || {
            let a = Replica::open("gmail", "", &token);
            a.sync(&label);

            a.send(&label, &body, user, Some(&label));
            let report = a.sync(&label);
            assert_eq!(a.queue(), (0, Vec::new()), "no add queued: {report}");

            let found = messages();
            let sent: Vec<_> = found
                .iter()
                .filter(|message| message.label_ids.iter().any(|id| id == "SENT"))
                .collect();
            assert_eq!(sent.len(), 1, "Gmail files it once: {found:?}");
            assert!(
                sent[0].label_ids.contains(&label_id),
                "the sent message carries the label: {:?}",
                sent[0].label_ids,
            );
            let labelled = found
                .iter()
                .filter(|message| message.label_ids.contains(&label_id))
                .count();
            assert_eq!(labelled, 1, "no second message: {found:?}");

            a.sync_until(&label, "the labelled copy is listed", |a| {
                !a.items(&label, "").is_empty()
            });
            assert_eq!(a.items(&label, "").len(), 1, "the store binds one copy");
        },
        || {
            let mut client = connect();
            for message in messages() {
                if let Err(err) = client
                    .app
                    .gmail_message_delete(&mut client.session, &message.id)
                {
                    eprintln!("WARNING: leftover message {}: {err:?}", message.id);
                }
            }
            if let Err(err) = client
                .app
                .gmail_label_delete(&mut client.session, &label_id)
            {
                eprintln!("WARNING: leftover label {label}: {err:?}");
            }
        },
    );
}

/// A card crosses both ways through the one People address book.
///
/// Only a failed run leaves a card behind, and the search index the cleanup
/// reads may lag behind it.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gpeople")]
fn google_contacts_sync_both_ways() {
    let token = google_token(CONTACTS_SCOPES);

    with_cleanup(
        || round_trip("gpeople", "", &token, "contacts", card),
        || {
            let mut client = gpeople(&token);
            let found = patiently(|| {
                client.app.gpeople_contact_search(
                    &mut client.session,
                    "neverest-live",
                    &[GpeoplePersonField::Names],
                    None,
                    &[GpeopleReadSourceType::ReadSourceTypeContact],
                )
            })
            .expect("search the run's cards");
            for person in found.results.into_iter().filter_map(|r| r.person) {
                if let Err(err) = patiently(|| {
                    client
                        .app
                        .gpeople_contact_delete(&mut client.session, &person.resource_name)
                }) {
                    eprintln!("WARNING: leftover card {}: {err:?}", person.resource_name);
                }
            }
        },
    );
}

/// An event crosses both ways through the test's own calendar.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gcal")]
fn a_google_calendar_syncs_both_ways() {
    let token = google_token(CALENDAR_SCOPES);
    let calendar = google_calendar(&token, "sync");
    clear_google_calendar(&token, &calendar);

    with_cleanup(
        || round_trip("gcal", "", &token, &calendar, event),
        || clear_google_calendar(&token, &calendar),
    );
}

/// The id of the long-lived calendar `pimalaya-live-neverest-<purpose>`,
/// created when the calendar list holds none, never deleted.
#[cfg(feature = "gcal")]
fn google_calendar(token: &str, purpose: &str) -> String {
    use io_gcal::v3::rest::calendar_list::list::GcalCalendarListEntryListParams;

    let summary = format!("pimalaya-live-neverest-{purpose}");
    let mut client = gcal(token);

    let mut page = None;
    loop {
        let params = GcalCalendarListEntryListParams {
            page_token: page.as_deref(),
            ..Default::default()
        };
        let list = client
            .app
            .gcal_calendar_list_entry_list(&mut client.session, &params)
            .expect("list the calendars");
        let found = list
            .items
            .into_iter()
            .find(|entry| entry.summary.as_deref() == Some(summary.as_str()));
        if let Some(id) = found.and_then(|entry| entry.id) {
            return id;
        }
        match list.next_page_token {
            Some(token) => page = Some(token),
            None => break,
        }
    }

    client
        .app
        .gcal_calendar_insert(
            &mut client.session,
            &GcalCalendar {
                summary: Some(summary),
                ..Default::default()
            },
        )
        .expect("create the calendar")
        .id
        .expect("the calendar has an id")
}

/// Deletes every event of the test's own `calendar`, the leftovers of an
/// earlier run at the start, the run's own at the end.
#[cfg(feature = "gcal")]
fn clear_google_calendar(token: &str, calendar: &str) {
    use io_gcal::v3::rest::events::{GcalSendUpdates, list::GcalEventListParams};

    let mut client = gcal(token);

    let mut ids = Vec::new();
    let mut page = None;
    loop {
        let params = GcalEventListParams {
            page_token: page.as_deref(),
            ..Default::default()
        };
        let events = client
            .app
            .gcal_event_list(&mut client.session, calendar, &params)
            .expect("list the calendar's events");
        ids.extend(events.items.into_iter().filter_map(|event| event.id));
        match events.next_page_token {
            Some(token) => page = Some(token),
            None => break,
        }
    }

    for id in ids {
        let none = Some(GcalSendUpdates::None);
        if let Err(err) =
            client
                .app
                .gcal_event_delete(&mut client.session, calendar, &id, none, None)
        {
            eprintln!("WARNING: leftover event {id} in {calendar}: {err:?}");
        }
    }
}

/// The Workspace user the invitations go to: the delegated subject itself,
/// so nothing leaves the Pimalaya domain.
#[cfg(feature = "gcal")]
fn google_subject() -> String {
    std::env::var("GOOGLE_SERVICE_ACCOUNT_SUBJECT")
        .unwrap_or_else(|_| String::from("google@pimalaya.org"))
}

/// A one-hour event `marker`, organised by `organizer` and attended by
/// `attendee`, both left to the server's own scheduling.
#[cfg(feature = "gcal")]
fn meeting(uid: &str, marker: &str, organizer: &str, attendee: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//pimalaya//neverest live tests//EN\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         DTSTAMP:20260101T000000Z\r\n\
         DTSTART:20261110T090000Z\r\n\
         DTEND:20261110T100000Z\r\n\
         SUMMARY:Live {marker} {uid}\r\n\
         ORGANIZER:mailto:{organizer}\r\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{attendee}\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n",
    )
}

/// The test's own calendar for `purpose`, emptied before and after the run.
///
/// After, every copy of the run's events goes too, the invitation's copy on
/// the attendee's primary calendar included, however the run ends.
#[cfg(feature = "gcal")]
fn with_google_calendar(token: &str, purpose: &str, uid: &str, body: impl FnOnce(&str)) {
    use io_gcal::v3::rest::events::list::GcalEventListParams;

    let connect = || gcal(token);
    let calendar = google_calendar(token, purpose);
    clear_google_calendar(token, &calendar);

    with_cleanup(
        || body(&calendar),
        || {
            clear_google_calendar(token, &calendar);
            let mut client = connect();
            let params = GcalEventListParams {
                ical_uid: Some(uid),
                ..Default::default()
            };
            if let Ok(copies) = client
                .app
                .gcal_event_list(&mut client.session, "primary", &params)
            {
                for event in copies.items {
                    let Some(id) = event.id else { continue };
                    if let Err(err) = client.app.gcal_event_delete(
                        &mut client.session,
                        "primary",
                        &id,
                        None,
                        None,
                    ) {
                        eprintln!("WARNING: leftover invitation {id}: {err:?}");
                    }
                }
            }
            #[cfg(feature = "gmail")]
            delete_mail_about(uid);
        },
    );
}

/// Deletes the notices a run's invitations left in the Workspace user's
/// mailbox: the invitations, the replies and the cancellations naming `uid`.
///
/// Delivery lags behind the calendar, so the search runs a few times, some
/// seconds apart.
#[cfg(all(feature = "gcal", feature = "gmail"))]
fn delete_mail_about(uid: &str) {
    use std::{thread, time::Duration};

    let token = google_token(GMAIL_SCOPES);
    let mut client = gmail(&token);
    for _ in 0..3 {
        thread::sleep(Duration::from_secs(10));
        let params = GmailMessageListParams {
            q: Some(uid),
            include_spam_trash: true,
            ..Default::default()
        };
        let Ok(found) = client.app.gmail_message_list(&mut client.session, &params) else {
            continue;
        };
        for message in found.messages {
            if let Err(err) = client
                .app
                .gmail_message_delete(&mut client.session, &message.id)
            {
                eprintln!("WARNING: leftover notice {}: {err:?}", message.id);
            }
        }
    }
}

/// A meeting added through the store keeps its UID and invites its attendee.
///
/// A reply to it is refused since the account organises it, and a cancel
/// removes it.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gcal")]
fn a_google_meeting_is_invited_to_and_cancelled() {
    use io_gcal::v3::rest::events::list::GcalEventListParams;

    let token = google_token(CALENDAR_SCOPES);
    let uid = tag();
    let subject = google_subject();

    with_google_calendar(&token, "meeting", &uid, |calendar| {
        let a = Replica::open("gcal", "", &token);
        a.sync(calendar);

        a.add(calendar, &meeting(&uid, "meeting", &subject, &subject), &[]);
        a.sync(calendar);

        let mut client = gcal(&token);
        let params = GcalEventListParams {
            ical_uid: Some(&uid),
            ..Default::default()
        };
        let created = client
            .app
            .gcal_event_list(&mut client.session, calendar, &params)
            .expect("list the meeting")
            .items;
        assert_eq!(created.len(), 1, "one event holds the UID");
        let event = &created[0];
        assert_eq!(event.ical_uid.as_deref(), Some(uid.as_str()));
        assert_eq!(
            event.organizer.as_ref().and_then(|o| o.is_self),
            Some(true),
            "inserted, so Google organises it and invites, not imported",
        );
        assert!(
            event
                .attendees
                .iter()
                .any(|attendee| attendee.email.as_deref() == Some(subject.as_str())),
            "with its attendee",
        );

        a.sync_until(calendar, "the meeting is bound", |a| {
            a.item(calendar, &uid).is_some()
        });
        let seq = a.item(calendar, &uid).unwrap().seq;

        a.intent(
            calendar,
            "calendar-reply",
            serde_json::json!({ "v": 1, "source": a.source(), "seq": seq, "partstat": "ACCEPTED" }),
        );
        let intents = a.sync_parked_intents(calendar);
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert_eq!(
            intents[0]["parked"], true,
            "the organizer has nothing to reply to"
        );

        a.intent(
            calendar,
            "calendar-cancel",
            serde_json::json!({ "v": 1, "source": a.source(), "seq": seq, "comment": "Cancelled by the neverest live tests" }),
        );
        let intents = a.sync_intents(calendar);
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert!(intents[0]["error"].is_null(), "{intents:?}");
        assert_eq!(a.queue().0, 0, "the cancel is acknowledged");

        a.sync_until(calendar, "the cancelled meeting leaves the store", |a| {
            a.item(calendar, &uid).is_none()
        });
    });
}

/// An event asking `X-PIMDIR-ONLINE-MEETING:TRUE` gets a Google Meet, a
/// meeting with attendees and an event with none alike.
///
/// The store reads it back as a `CONFERENCE`, the request property gone
/// (pimdir STORAGE Annex B.1). The event with no attendee was imported,
/// and an import leaves Meet's create request pending for ever.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gcal")]
fn a_google_meet_is_created_with_its_event() {
    use io_gcal::v3::rest::events::list::GcalEventListParams;

    let token = google_token(CALENDAR_SCOPES);
    let base = tag();
    let uid = format!("{base}-meet");
    let lone = format!("{base}-lone");
    let subject = google_subject();

    with_google_calendar(&token, "meet", &uid, |calendar| {
        let a = Replica::open("gcal", "", &token);
        a.sync(calendar);

        let asking = "X-PIMDIR-ONLINE-MEETING:TRUE\r\nEND:VEVENT";
        let scheduled = meeting(&uid, "meet", &subject, &subject).replace("END:VEVENT", asking);
        a.add_asking(calendar, &scheduled);
        a.add_asking(
            calendar,
            &event(&lone, "lone meet").replace("END:VEVENT", asking),
        );
        a.sync(calendar);

        let mut client = gcal(&token);
        for uid in [&uid, &lone] {
            let params = GcalEventListParams {
                ical_uid: Some(uid),
                ..Default::default()
            };
            let created = client
                .app
                .gcal_event_list(&mut client.session, calendar, &params)
                .expect("list the meeting")
                .items;
            assert_eq!(created.len(), 1, "one event holds the UID {uid}");
            let conference = created[0]
                .conference_data
                .as_ref()
                .unwrap_or_else(|| panic!("Google attached a conference to {uid}"));
            assert!(
                conference.create_request.is_some() || !conference.entry_points.is_empty(),
                "{conference:?}"
            );
        }

        a.sync_until(calendar, "the Meet links reach the store", |a| {
            [&uid, &lone].iter().all(|uid| {
                a.item(calendar, uid)
                    .map(|item| a.body(&item).replace("\r\n ", ""))
                    .is_some_and(|body| body.contains("CONFERENCE;VALUE=URI;FEATURE=AUDIO,VIDEO"))
            })
        });
        for uid in [&uid, &lone] {
            let body = a.body(&a.item(calendar, uid).unwrap());
            assert!(!body.contains("X-PIMDIR-ONLINE-MEETING"), "{body}");
        }
    });
}

/// An invitation the calendar attends is answered: the reply reaches
/// Google and its `PARTSTAT` comes back with the next sync.
///
/// The organizer is the Workspace user and the attendee the test's own
/// calendar, so the reply stays in the domain.
#[test]
#[ignore = "live: needs a Google service account key"]
#[cfg(feature = "gcal")]
fn a_google_invitation_is_answered() {
    use io_gcal::v3::rest::events::{GcalEvent, import::GcalEventImportParams};

    let token = google_token(CALENDAR_SCOPES);
    let uid = tag();
    let subject = google_subject();

    with_google_calendar(&token, "invitation", &uid, |calendar| {
        let invitation = meeting(&uid, "invitation", &subject, calendar);
        let event = GcalEvent::from_ical(invitation.as_bytes()).expect("project the invitation");
        gcal(&token)
            .call(|app, session| {
                let params = GcalEventImportParams::default();
                app.gcal_event_import(session, calendar, &event, &params)
            })
            .expect("import the invitation");

        let a = Replica::open("gcal", "", &token);
        a.sync_until(calendar, "the invitation reaches the store", |a| {
            a.item(calendar, &uid).is_some()
        });
        let seq = a.item(calendar, &uid).unwrap().seq;

        a.intent(
            calendar,
            "calendar-reply",
            serde_json::json!({
                "v": 1,
                "source": a.source(),
                "seq": seq,
                "partstat": "TENTATIVE",
                "comment": "Sent by the neverest live tests",
            }),
        );
        let intents = a.sync_intents(calendar);
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert!(intents[0]["error"].is_null(), "{intents:?}");
        assert_eq!(a.queue(), (0, Vec::new()), "the reply is acknowledged");

        a.sync_until(calendar, "the answer comes back", |a| {
            a.item(calendar, &uid)
                .is_some_and(|item| a.body(&item).contains("PARTSTAT=TENTATIVE"))
        });
    });
}

/// Sends a cleanup's own People request, again after a 429.
///
/// It runs outside neverest's throttle, and Google's per-minute quota on
/// contact reads, which the syncs may have spent, lifts within a minute.
#[cfg(feature = "gpeople")]
fn patiently<T>(
    mut send: impl FnMut() -> Result<T, GpeopleSendError>,
) -> Result<T, GpeopleSendError> {
    let mut tries = 0;
    loop {
        match send() {
            Err(GpeopleSendError::Api(err)) if err.status == 429 && tries < 3 => {
                tries += 1;
                eprintln!("People throttled the cleanup, sending it again in 61s");
                std::thread::sleep(std::time::Duration::from_secs(61));
            }
            result => return result,
        }
    }
}

/// A Gmail session sending `token` as a bearer.
#[cfg(feature = "gmail")]
fn gmail(token: &str) -> Live<GmailSession> {
    Live::new(GmailSession::new(bearer(token)), NetProxy::System)
}

/// A Calendar session sending `token` as a bearer.
#[cfg(feature = "gcal")]
fn gcal(token: &str) -> Live<GcalSession> {
    Live::new(GcalSession::new(bearer(token)), NetProxy::System)
}

/// A People session sending `token` as a bearer, connecting directly.
#[cfg(feature = "gpeople")]
fn gpeople(token: &str) -> Live<GpeopleSession> {
    Live::new(GpeopleSession::new(bearer(token)), NetProxy::None)
}

/// The whole `Authorization` value of a bearer `token`.
fn bearer(token: &str) -> secrecy::SecretString {
    format!("Bearer {token}").into()
}
