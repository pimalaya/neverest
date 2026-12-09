//! # Microsoft Graph
//!
//! Live plumbing tests against Microsoft Graph: mail, contacts and
//! calendars, on the Pimalaya test mailbox. Ignored by default.
//!
//! As in tests/google.rs, each runs two replicas of one account against one
//! throwaway collection (see tests/common). Graph creates every uploaded
//! message as a draft, so the mail tests seed theirs through the API, then
//! cross flags, a removal and moves, and add only into Drafts.
//!
//! Every resource a run creates is named `neverest-live-<millis>` and deleted
//! however the run ends. Run with the app registration's client secret (the
//! app needs `Mail.ReadWrite`, `Contacts.ReadWrite` and
//! `Calendars.ReadWrite`):
//!
//! ```sh
//! MSGRAPH_TENANT_ID=… MSGRAPH_CLIENT_ID=… MSGRAPH_CLIENT_SECRET=… \
//! cargo test --test msgraph -- --ignored --test-threads=1
//! ```

#![cfg(feature = "msgraph")]

mod common;

use std::{
    thread,
    time::{Duration, Instant},
};

use io_free_hosts::net::proxy::NetProxy;
use io_msgraph::v1::{
    client::{MsgraphRun, MsgraphSession},
    field::MsgraphField,
    rest::users::{
        calendars::MsgraphCalendar,
        contact_folders::MsgraphContactFolder,
        mail_folders::MsgraphMailFolder,
        messages::{MsgraphMessage, list::MsgraphMessageListParams},
    },
};
use io_pimdir::{
    capability::{MAIL_MESSAGE_ADD, PimdirRefusal},
    client::PimdirError,
};

use crate::common::*;

/// How long Graph may take to list what a run wrote.
const LISTED: Duration = Duration::from_secs(60);

/// How long Exchange may take to rewrite an event after a write setting its
/// body (0.5 to 4 seconds seen on 2026-11-24).
const REWRITTEN: Duration = Duration::from_secs(8);

/// Why a Graph source refuses an add outside Drafts, as neverest declares
/// it (src/sync/capability.rs).
const GRAPH_DRAFTS_ONLY: &str = "Drafts only: Graph creates every MIME message as a draft";

/// Why a Graph source files a sent copy nowhere but in Sent Items, as
/// neverest declares it (src/sync/capability.rs).
const GRAPH_SENT_ONLY: &str =
    "Sent Items only: Graph files every sent message there and adds outside Drafts nothing";

/// The messages of the folder `folder` (an id or a well-known name)
/// whose `Message-ID` is `<tag@pimalaya.org>`, as `message` writes it.
///
/// NOTE: each listing connects anew: Graph drops a connection left idle
/// while a sync runs, and the next request then breaks its pipe.
fn messages(token: &str, folder: &str, tag: &str) -> Vec<MsgraphMessage> {
    let filter = format!("internetMessageId eq '<{tag}@pimalaya.org>'");
    let params = MsgraphMessageListParams {
        filter: Some(&filter),
        select: Some("id,isRead,isDraft,internetMessageId"),
        ..Default::default()
    };
    connect(token)
        .call(|app, session| app.msgraph_message_list(session, Some(folder), &params))
        .expect("list the folder")
        .response
        .value
}

/// Waits until the folder `folder` lists `count` messages tagged `tag`,
/// Graph's listing trailing its writes by a moment.
fn wait_count(token: &str, folder: &str, tag: &str, count: usize, what: &str) {
    let deadline = Instant::now() + LISTED;
    loop {
        let listed = messages(token, folder, tag).len();
        if listed == count {
            return;
        }
        if Instant::now() > deadline {
            panic!("{what}: {folder} lists {listed} copies, not {count}");
        }
        thread::sleep(Duration::from_secs(2));
    }
}

/// Deletes every message tagged `tag` in each of `folders`.
fn delete_tagged(token: &str, folders: &[&str], tag: &str) {
    let mut client = connect(token);
    for folder in folders {
        for message in messages(token, folder, tag) {
            if let Err(err) = client
                .app
                .msgraph_message_delete(&mut client.session, &message.id)
            {
                eprintln!("WARNING: leftover message {tag} in {folder}: {err:?}");
            }
        }
    }
}

/// Opens a Graph session on the test mailbox.
fn connect(token: &str) -> Live<MsgraphSession> {
    let mut session = MsgraphSession::new(format!("Bearer {token}").into());
    session.user_id = msgraph_user();
    Live::new(session, NetProxy::System)
}

/// The configuration line pointing the `msgraph` table at the test
/// mailbox, whatever domain it syncs.
fn user_line() -> String {
    format!("msgraph.user-id = \"{}\"", msgraph_user())
}

/// A message seeded in a folder reaches both replicas, flags cross, a fresh
/// replica reads them, and a removal deletes it.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_mail_folder_syncs_both_ways() {
    let token = msgraph_token();
    let folder = tag();
    let mut client = connect(&token);
    let folder_id = client
        .app
        .msgraph_mail_folder_create(
            &mut client.session,
            &MsgraphMailFolder {
                display_name: folder.clone(),
                ..Default::default()
            },
        )
        .expect("create the folder")
        .response
        .id;
    client
        .app
        .msgraph_message_create_mime(
            &mut client.session,
            Some(&folder_id),
            message(&folder, &msgraph_user()).as_bytes(),
        )
        .expect("seed the message");

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-mail", &extra, &token);
            let b = Replica::open("msgraph-mail", &extra, &token);

            a.sync_until(&folder, "the seeded message reaches a replica", |a| {
                a.item(&folder, &folder).is_some()
            });
            b.sync_until(&folder, "and the other one", |b| {
                b.item(&folder, &folder).is_some()
            });

            let item = b.item(&folder, &folder).unwrap();
            let mut set = flags(&item);
            set.insert(String::from("\\Seen"));
            set.insert(String::from("\\Flagged"));
            let set: Vec<&str> = set.iter().map(String::as_str).collect();
            b.set_flags(&folder, item.seq, &set);
            b.sync(&folder);

            a.sync_until(&folder, "the flags reach the first replica", |a| {
                a.item(&folder, &folder).is_some_and(|item| {
                    let flags = flags(&item);
                    flags.contains("\\Seen") && flags.contains("\\Flagged")
                })
            });

            let c = Replica::open("msgraph-mail", &extra, &token);
            c.sync(&folder);
            let item = c.item(&folder, &folder).expect("a full round reads it");
            assert!(flags(&item).contains("\\Flagged"), "with its flags");
            assert!(
                c.body(&item).contains("Sent by the neverest live tests."),
                "and its body",
            );

            let seq = a.item(&folder, &folder).unwrap().seq;
            a.remove(&folder, seq);
            a.sync(&folder);

            b.sync_until(&folder, "the removal reaches the other replica", |b| {
                b.item(&folder, &folder).is_none()
            });
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_mail_folder_permanent_delete(session, &folder_id))
            {
                eprintln!("WARNING: leftover folder {folder}: {err:?}");
            }
        },
    );
}

/// A scope widens by its band alone and keeps the folder's delta link.
///
/// Messages a year apart arrive one widening at a time; the account's scope
/// being the widest asked, a run without `--since` follows the link, and a
/// flag set on the oldest on the server reaches the store.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_scope_widens_by_its_band() {
    let token = msgraph_token();
    let folder = tag();
    let mut client = connect(&token);
    let folder_id = client
        .app
        .msgraph_mail_folder_create(
            &mut client.session,
            &MsgraphMailFolder {
                display_name: folder.clone(),
                ..Default::default()
            },
        )
        .expect("create the folder")
        .response
        .id;
    let years = ["2024", "2025", "2026"];
    for year in years {
        let marker = format!("{folder}-{year}");
        let raw = message(&marker, &msgraph_user()).replace(
            "Date: Thu, 01 Jan 2026 00:00:00 +0000",
            &format!("Date: Fri, 01 Mar {year} 10:00:00 +0000"),
        );
        client
            .app
            .msgraph_message_create_mime(&mut client.session, Some(&folder_id), raw.as_bytes())
            .expect("seed a dated message");
    }

    with_cleanup(
        || {
            let extra = format!("{}\nmail.filter.since = \"2024-01-01\"", user_line());
            let replica = Replica::open("msgraph-mail", &extra, &token);
            let stored = |replica: &Replica| -> Vec<&str> {
                years
                    .into_iter()
                    .filter(|year| replica.item(&folder, &format!("{folder}-{year}")).is_some())
                    .collect()
            };

            replica.sync_since(&folder, "2025-12-01");
            assert_eq!(stored(&replica), ["2026"], "the scope lists by Date");
            replica.sync_since(&folder, "2025-01-01");
            assert_eq!(stored(&replica), ["2025", "2026"], "the band below it");
            replica.sync_since(&folder, "2024-01-01");
            assert_eq!(stored(&replica), years, "and the one below that");

            let oldest = format!("{folder}-2024");
            let mut client = connect(&token);
            let id = messages(&token, &folder_id, &oldest)
                .pop()
                .expect("the oldest message")
                .id;
            client
                .app
                .msgraph_message_update(
                    &mut client.session,
                    &id,
                    &MsgraphMessage {
                        is_read: Some(true),
                        ..Default::default()
                    },
                )
                .expect("mark it read");

            replica.sync_until(&folder, "the flag crosses through the link", |replica| {
                replica
                    .item(&folder, &oldest)
                    .is_some_and(|item| flags(&item).contains("\\Seen"))
            });
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_mail_folder_permanent_delete(session, &folder_id))
            {
                eprintln!("WARNING: leftover folder {folder}: {err:?}");
            }
        },
    );
}

/// A staged move lands once on Graph, whichever of its halves delivers.
///
/// The source relocating it (new id from the target's next listing) or the
/// target copying it (new id from the answer); a second run per bounce shows
/// the store bound the copy. It then goes to Deleted Items, as a trash does.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_move_is_delivered_once() {
    let token = msgraph_token();
    let folder = tag();
    let mut client = connect(&token);
    let folder_id = client
        .app
        .msgraph_mail_folder_create(
            &mut client.session,
            &MsgraphMailFolder {
                display_name: folder.clone(),
                ..Default::default()
            },
        )
        .expect("create the folder")
        .response
        .id;
    client
        .app
        .msgraph_message_create_mime(
            &mut client.session,
            Some("inbox"),
            message(&folder, &msgraph_user()).as_bytes(),
        )
        .expect("seed the message");

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-mail", &extra, &token);
            let trash = "Deleted Items";
            let keys = ["Inbox", folder.as_str(), trash];

            let deadline = Instant::now() + LISTED;
            while a.item("Inbox", &folder).is_none() {
                assert!(
                    Instant::now() < deadline,
                    "the seeded message never arrived"
                );
                a.sync_keys(&keys, &[0]);
            }
            let seq = a.item("Inbox", &folder).unwrap().seq;

            let mut from = ("Inbox", "inbox");
            let mut to = (folder.as_str(), folder_id.as_str());
            for bounce in 1..=4 {
                a.move_to(from.0, seq, to.0);
                a.sync_keys(&keys, &[0]);

                let what = format!("bounce {bounce}");
                wait_count(&token, to.1, &folder, 1, &what);
                wait_count(&token, from.1, &folder, 0, &what);

                a.sync_keys(&keys, &[0]);
                let landed = a.items(to.0, &folder);
                assert_eq!(landed.len(), 1, "{what}: {} holds it once", to.0);
                assert_eq!(landed[0].seq, seq, "{what}: under the same seq");
                assert!(
                    a.items(from.0, &folder).is_empty(),
                    "{what}: {} is empty",
                    from.0
                );
                wait_count(&token, to.1, &folder, 1, &what);

                (from, to) = (to, from);
            }

            a.move_to(from.0, seq, trash);
            a.sync_keys(&keys, &[0]);
            wait_count(&token, "deleteditems", &folder, 1, "trash");
            wait_count(&token, from.1, &folder, 0, "trash");
            a.sync_keys(&keys, &[0]);
            let trashed = a.items(trash, &folder);
            assert_eq!(trashed.len(), 1, "Deleted Items holds it once");
            assert_eq!(trashed[0].seq, seq, "under the same seq");

            let b = Replica::open("msgraph-mail", &extra, &token);
            b.sync_keys(&keys, &[0]);
            assert_eq!(
                b.items(trash, &folder).len(),
                1,
                "a fresh replica reads it once"
            );
            assert!(b.items("Inbox", &folder).is_empty());
            assert!(b.items(&folder, &folder).is_empty());
        },
        || {
            delete_tagged(&token, &["inbox", "deleteditems"], &folder);
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_mail_folder_permanent_delete(session, &folder_id))
            {
                eprintln!("WARNING: leftover folder {folder}: {err:?}");
            }
        },
    );
}

/// A message added through the store lands in Drafts with its flags.
///
/// It is bound to the id Graph gave it; an add anywhere else is refused at
/// enqueue, `mail.message.add` declared for Drafts alone, and nothing filed.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_add_lands_in_drafts_only() {
    let token = msgraph_token();
    let draft = tag();
    let elsewhere = format!("{draft}-elsewhere");
    let mut client = connect(&token);
    let folder_id = client
        .app
        .msgraph_mail_folder_create(
            &mut client.session,
            &MsgraphMailFolder {
                display_name: draft.clone(),
                ..Default::default()
            },
        )
        .expect("create the folder")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-mail", &extra, &token);
            a.sync_keys(&["Drafts"], &[0]);

            a.add(
                "Drafts",
                &message(&draft, &msgraph_user()),
                &["\\Draft", "\\Seen"],
            );
            a.sync_keys(&["Drafts"], &[0]);
            wait_count(&token, "drafts", &draft, 1, "the add");
            let created = &messages(&token, "drafts", &draft)[0];
            assert_eq!(created.is_draft, Some(true), "Graph files it as a draft");
            assert_eq!(
                created.is_read,
                Some(true),
                "with the flag it was added with"
            );

            let seq = a.item("Drafts", &draft).expect("the added item stays").seq;
            a.sync_keys(&["Drafts"], &[0]);
            let held = a.items("Drafts", &draft);
            assert_eq!(held.len(), 1, "a second run pushes nothing more");
            assert_eq!(held[0].seq, seq);
            wait_count(&token, "drafts", &draft, 1, "the second run");

            let b = Replica::open("msgraph-mail", &extra, &token);
            b.sync_keys(&["Drafts"], &[0]);
            let item = b.item("Drafts", &draft).expect("a fresh replica reads it");
            let set = flags(&item);
            assert!(set.contains("\\Draft") && set.contains("\\Seen"), "{set:?}");

            a.sync_keys(&[&draft], &[0]);
            let refused = a.try_add(&draft, &message(&elsewhere, &msgraph_user()), &[]);
            let expected = PimdirRefusal {
                capability: MAIL_MESSAGE_ADD.to_owned(),
                source: a.source(),
                detail: Some(GRAPH_DRAFTS_ONLY.to_owned()),
            };
            match refused {
                Err(PimdirError::Unsupported(refusal)) => assert_eq!(refusal, expected),
                other => panic!("an add outside Drafts is refused at enqueue: {other:?}"),
            }
            assert!(
                a.item(&draft, &elsewhere).is_none(),
                "the refused add is not queued"
            );
            a.sync_keys(&[&draft], &[0]);
            assert!(
                messages(&token, &folder_id, &elsewhere).is_empty(),
                "nothing is filed outside Drafts"
            );
        },
        || {
            delete_tagged(&token, &["drafts"], &draft);
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_mail_folder_permanent_delete(session, &folder_id))
            {
                eprintln!("WARNING: leftover folder {draft}: {err:?}");
            }
        },
    );
}

/// A send whose copy is asked outside Sent Items is refused at enqueue,
/// `mail.submit.copy` declared `partial` and `none` on any other folder:
/// `sendMail` files in Sent Items alone and Graph adds nothing elsewhere.
///
/// It was taken before, and the copy dropped once the message went out
/// (the live night of 2026-11-23). Nothing is sent here.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_send_copied_outside_sent_items_is_refused_at_enqueue() {
    let token = msgraph_token();
    let folder = tag();
    let folder_id = connect(&token)
        .call(|app, session| {
            app.msgraph_mail_folder_create(
                session,
                &MsgraphMailFolder {
                    display_name: folder.clone(),
                    ..Default::default()
                },
            )
        })
        .expect("create the folder")
        .response
        .id;

    with_cleanup(
        || {
            let a = Replica::open("msgraph-mail", &user_line(), &token);
            a.sync_keys(&[&folder], &[0]);

            let declared = a.check()["backends"][0]["capabilities"].to_string();
            assert!(declared.contains(GRAPH_SENT_ONLY), "{declared}");

            let user = msgraph_user();
            let body = message(&folder, &user);
            let refused = a.try_send(&folder, &body, &user, Some(&folder));
            match refused {
                Err(PimdirError::Unsupported(refusal)) => {
                    assert_eq!(refusal.capability, "mail.submit.copy");
                    assert_eq!(refusal.source, a.source());
                }
                other => panic!("a copy outside Sent Items is refused: {other:?}"),
            }
            assert_eq!(a.queue(), (0, Vec::new()), "nothing is queued");
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_mail_folder_permanent_delete(session, &folder_id))
            {
                eprintln!("WARNING: leftover folder {folder}: {err:?}");
            }
        },
    );
}

/// A card crosses both ways through a throwaway contact folder.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_contact_folder_syncs_both_ways() {
    let token = msgraph_token();
    let folder = connect(&token)
        .call(|app, session| {
            app.msgraph_contact_folder_create(
                session,
                &MsgraphContactFolder {
                    display_name: tag(),
                    ..Default::default()
                },
            )
        })
        .expect("create the contact folder")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            round_trip("msgraph-contact", &extra, &token, &folder, card);
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_contact_folder_permanent_delete(session, &folder))
            {
                eprintln!("WARNING: leftover contact folder {folder}: {err:?}");
            }
        },
    );
}

/// An event crosses both ways through a throwaway calendar.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_calendar_syncs_both_ways() {
    let token = msgraph_token();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            round_trip("msgraph-calendar", &extra, &token, &calendar, event);
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
        },
    );
}

/// A series deleted right after the run that created it leaves Graph.
///
/// Graph rewrites a series a moment after its create, moving its change key:
/// the delete then met a server edit, which won (pimdir SYNC §5), and the
/// series came back.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_series_deleted_right_after_its_create_is_deleted() {
    let token = msgraph_token();
    let uid = tag();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync(&calendar);

            let series = event(&uid, "series")
                .replace("END:VEVENT", "RRULE:FREQ=WEEKLY;COUNT=4\r\nEND:VEVENT");
            a.add(&calendar, &series, &[]);
            a.sync(&calendar);
            let item = a.item(&calendar, &uid).expect("the series is bound");
            thread::sleep(REWRITTEN);

            a.remove(&calendar, item.seq);
            a.sync(&calendar);

            let path = format!("calendars/{calendar}/events?$select=id,subject");
            let left = graph(&token, "GET", &path, None)["value"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(left.is_empty(), "the series came back: {left:?}");
            assert!(a.item(&calendar, &uid).is_none(), "the store keeps it");
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
        },
    );
}

/// Every calendar of the mailbox syncs, Graph's own (Birthdays, holidays) too.
///
/// Their series have no end, which Graph writes as `0001-01-01`, and a window
/// ending there was refused on every run. A run that cannot read a calendar
/// now exits 4.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn every_graph_calendar_of_the_mailbox_syncs() {
    let token = msgraph_token();
    let extra = user_line();
    let a = Replica::open("msgraph-calendar", &extra, &token);
    a.sync_keys(&[], &[0]);
}

/// A check names the folders Graph knows by their use, whatever their name.
///
/// Drafts among them, the one place Graph creates a message.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_check_names_the_well_known_folders() {
    let token = msgraph_token();
    let report = Replica::open("msgraph-mail", &user_line(), &token).check();
    let collections = report["backends"][0]["collections"]
        .as_array()
        .unwrap_or_else(|| panic!("collections listed: {report}"));
    let mut client = connect(&token);

    for (well_known, role) in [
        ("inbox", "inbox"),
        ("drafts", "drafts"),
        ("sentitems", "sent"),
        ("deleteditems", "trash"),
    ] {
        let name = client
            .app
            .msgraph_mail_folder_get(&mut client.session, well_known)
            .expect("get the well-known folder")
            .response
            .display_name;
        let stated: Vec<&str> = collections
            .iter()
            .filter(|collection| collection["role"] == role)
            .filter_map(|collection| collection["id"].as_str())
            .collect();
        assert_eq!(stated, [name.as_str()], "{role}: {report}");
    }
}

/// The join link of a Teams meeting created on Graph reaches the store.
///
/// A tenant without Teams gives the meeting no link: the test then says it
/// was skipped and proves nothing (the Pimalaya test tenant, 2026-10-04).
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_teams_meeting_carries_its_join_link() {
    let token = msgraph_token();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let created = graph(
                &token,
                "POST",
                &format!("calendars/{calendar}/events"),
                Some(serde_json::json!({
                    "subject": format!("Live Teams {}", tag()),
                    "start": { "dateTime": "2026-11-10T09:00:00", "timeZone": "UTC" },
                    "end": { "dateTime": "2026-11-10T10:00:00", "timeZone": "UTC" },
                    "isOnlineMeeting": true,
                    "onlineMeetingProvider": "teamsForBusiness",
                })),
            );
            let Some(url) = created["onlineMeeting"]["joinUrl"].as_str() else {
                eprintln!("SKIPPED: Graph gave the meeting no join link, the tenant lacks Teams");
                return;
            };

            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync(&calendar);
            let items = a.items(&calendar, "");
            assert_eq!(items.len(), 1, "{items:?}");
            let body = a.body(&items[0]).replace("\r\n ", "");
            assert!(
                body.contains(&format!("CONFERENCE;VALUE=URI;FEATURE=AUDIO,VIDEO:{url}")),
                "{body}"
            );
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
        },
    );
}

/// An event asking `X-PIMDIR-ONLINE-MEETING:TRUE` becomes an online meeting.
///
/// Read back without the request (pimdir STORAGE Annex B.1). With no default
/// provider Graph silently stores `isOnlineMeeting: false` (hence `partial`)
/// and the check skips, as with no join link (no Teams since 2026-10-04).
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_online_meeting_is_created_with_its_event() {
    let token = msgraph_token();
    let uid = tag();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync(&calendar);

            let user = msgraph_user();
            let event = meeting(&uid, "online", &user, &user)
                .replace("END:VEVENT", "X-PIMDIR-ONLINE-MEETING:TRUE\r\nEND:VEVENT");
            a.add_asking(&calendar, &event);
            a.sync_until(&calendar, "the event is read back", |a| {
                a.item(&calendar, &uid)
                    .is_some_and(|item| !a.body(&item).contains("X-PIMDIR-ONLINE-MEETING"))
            });

            let path = format!("calendars/{calendar}/events?$select=isOnlineMeeting,onlineMeeting");
            let created = graph(&token, "GET", &path, None)["value"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert_eq!(created.len(), 1, "{created:?}");

            let providers = graph(
                &token,
                "GET",
                &format!(
                    "calendars/{calendar}?$select=defaultOnlineMeetingProvider,allowedOnlineMeetingProviders"
                ),
                None,
            );
            if matches!(
                providers["defaultOnlineMeetingProvider"].as_str(),
                None | Some("unknown")
            ) {
                eprintln!("SKIPPED: the calendar has no online meeting provider: {providers}");
                return;
            }
            assert_eq!(
                created[0]["isOnlineMeeting"], true,
                "{created:?} {providers}"
            );

            let Some(url) = created[0]["onlineMeeting"]["joinUrl"].as_str() else {
                eprintln!("SKIPPED: Graph gave the meeting no join link, the tenant lacks Teams");
                return;
            };
            let body = a
                .body(&a.item(&calendar, &uid).unwrap())
                .replace("\r\n ", "");
            assert!(
                body.contains(&format!("CONFERENCE;VALUE=URI;FEATURE=AUDIO,VIDEO:{url}")),
                "{body}"
            );
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
            delete_messages_about(&token, &uid);
        },
    );
}

/// A one-hour event `marker`, organised by `organizer` and attended by
/// `attendee`.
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

/// An address of the test tenant that holds no mailbox, so whatever is
/// sent there bounces back inside the tenant.
fn tenant_stranger(tag: &str) -> String {
    let domain = msgraph_user()
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_owned())
        .expect("the test mailbox is an address");
    format!("{tag}@{domain}")
}

/// Runs one raw Graph request against the test mailbox.
fn graph(
    token: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> serde_json::Value {
    use io_free::run::Run;
    use io_msgraph::v1::send::{MSGRAPH_API_BASE, MsgraphRequest, msgraph_send, user_path};
    use url::Url;

    let mut client = connect(token);
    let url = Url::parse(MSGRAPH_API_BASE)
        .unwrap()
        .join(&format!("{}/{path}", user_path(&msgraph_user()).unwrap()))
        .unwrap();
    let body = body
        .map(|body| body.to_string().into_bytes())
        .unwrap_or_default();
    let content = (!body.is_empty()).then_some("application/json");
    let auth = client.session.http_auth.clone();
    let request = MsgraphRequest::with_method(&auth, method, url, content, body);
    let Live { app, session } = &mut client;
    let sent = app.run(|io| {
        session.run(io, async |http, _, _| {
            msgraph_send::<_, serde_json::Value>(http, request).await
        })
    });
    sent.expect("run the Graph request").response
}

/// The events of the mailbox holding `uid`.
fn events_with_uid(token: &str, uid: &str) -> Vec<serde_json::Value> {
    let path = format!(
        "events?$filter=iCalUId%20eq%20'{uid}'&$select=id,isOrganizer,responseStatus,isCancelled"
    );
    graph(token, "GET", &path, None)["value"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// A meeting added through the store invites its attendee, a reply to it is
/// refused since the account organises it, and a cancel removes it.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_meeting_is_cancelled() {
    let token = msgraph_token();
    let uid = tag();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync(&calendar);

            let attendee = tenant_stranger(&uid);
            a.add(
                &calendar,
                &meeting(&uid, "meeting", &msgraph_user(), &attendee),
                &[],
            );
            a.sync_until(&calendar, "the meeting is bound", |a| {
                a.item(&calendar, &uid).is_some()
            });
            let seq = a.item(&calendar, &uid).unwrap().seq;

            a.intent(
                &calendar,
                "calendar-reply",
                serde_json::json!({ "v": 1, "source": a.source(), "seq": seq, "partstat": "DECLINED" }),
            );
            let intents = a.sync_parked_intents(&calendar);
            assert_eq!(intents.len(), 1, "{intents:?}");
            assert_eq!(
                intents[0]["parked"], true,
                "Graph refuses the organizer's reply"
            );

            a.intent(
                &calendar,
                "calendar-cancel",
                serde_json::json!({
                    "v": 1,
                    "source": a.source(),
                    "seq": seq,
                    "comment": "Cancelled by the neverest live tests",
                }),
            );
            let intents = a.sync_intents_emptied(&calendar);
            assert_eq!(intents.len(), 1, "{intents:?}");
            assert!(intents[0]["error"].is_null(), "{intents:?}");
            assert_eq!(a.queue().0, 0, "the cancel is acknowledged");

            a.sync_until_emptied(&calendar, "the cancelled meeting leaves the store", |a| {
                a.item(&calendar, &uid).is_none()
            });
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
            delete_messages_about(&token, &uid);
        },
    );
}

/// A meeting edited right after creation reaches Graph, then stays cancelled.
///
/// Exchange restamps a meeting once invitations go, so the edit's first push
/// (new `DTSTAMP`, raised `SEQUENCE`) parks and the next run merges it, where
/// it once parked for good and the pending edit undid the cancellation.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_meeting_edited_right_after_creation_is_pushed_then_cancelled() {
    let token = msgraph_token();
    let uid = tag();
    let calendar = connect(&token)
        .call(|app, session| {
            app.msgraph_calendar_create(
                session,
                &MsgraphCalendar {
                    name: MsgraphField::Set(tag()),
                    ..Default::default()
                },
            )
        })
        .expect("create the calendar")
        .response
        .id;

    with_cleanup(
        || {
            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync(&calendar);

            let attendee = tenant_stranger(&uid);
            a.add(
                &calendar,
                &meeting(&uid, "meeting", &msgraph_user(), &attendee),
                &[],
            );
            a.sync_until(&calendar, "the meeting is bound", |a| {
                a.item(&calendar, &uid).is_some()
            });

            let item = a.item(&calendar, &uid).unwrap();
            let edited = a
                .body(&item)
                .replace("SUMMARY:Live meeting", "SUMMARY:Live edited")
                .replace("BEGIN:VEVENT\r\n", "BEGIN:VEVENT\r\nSEQUENCE:1\r\n");
            let edited = edited
                .lines()
                .map(|line| match line.starts_with("DTSTAMP:") {
                    true => "DTSTAMP:20261004T120000Z",
                    false => line,
                })
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n";
            a.update(&calendar, item.seq, &edited);

            let subject = |token: &str| {
                let path = format!("calendars/{calendar}/events?$select=subject");
                graph(token, "GET", &path, None)["value"][0]["subject"]
                    .as_str()
                    .map(str::to_owned)
            };
            a.sync_until(&calendar, "the edit reaches Graph", |_| {
                subject(&token).is_some_and(|subject| subject.contains("Live edited"))
            });

            let seq = a.item(&calendar, &uid).unwrap().seq;
            a.intent(
                &calendar,
                "calendar-cancel",
                serde_json::json!({
                    "v": 1,
                    "source": a.source(),
                    "seq": seq,
                    "comment": "Cancelled by the neverest live tests",
                }),
            );
            let intents = a.sync_intents_emptied(&calendar);
            assert!(intents[0]["error"].is_null(), "{intents:?}");
            a.sync_until_emptied(&calendar, "the cancelled meeting leaves the store", |a| {
                a.item(&calendar, &uid).is_none()
            });

            a.sync(&calendar);
            a.sync(&calendar);
            let path = format!("calendars/{calendar}/events?$select=subject,isCancelled");
            let live: Vec<_> = graph(&token, "GET", &path, None)["value"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|event| event["isCancelled"] != true)
                .collect();
            assert!(live.is_empty(), "the cancelled meeting came back: {live:?}");
            assert!(a.item(&calendar, &uid).is_none());
        },
        || {
            if let Err(err) = connect(&token)
                .call(|app, session| app.msgraph_calendar_permanent_delete(session, &calendar))
            {
                eprintln!("WARNING: leftover calendar {calendar}: {err:?}");
            }
            delete_messages_about(&token, &uid);
        },
    );
}

/// An invitation received by mail is answered: Graph accepts it and the
/// answer is on the event.
///
/// The test tenant holds one mailbox, so the invitation is an iMIP message
/// it sends itself, organised by an address of the tenant holding none.
#[test]
#[ignore = "live: needs the app registration's client secret"]
fn a_graph_invitation_is_answered() {
    use std::{thread, time::Duration};

    let token = msgraph_token();
    let uid = tag();
    let me = msgraph_user();
    let organizer = tenant_stranger(&uid);
    let ics = meeting(&uid, "invitation", &organizer, &me)
        .replace("VERSION:2.0\r\n", "VERSION:2.0\r\nMETHOD:REQUEST\r\n");
    let mime = format!(
        "From: {me}\r\n\
         To: {me}\r\n\
         Subject: {uid}\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/calendar; charset=utf-8; method=REQUEST\r\n\
         \r\n\
         {ics}"
    );

    with_cleanup(
        || {
            connect(&token)
                .call(|app, session| app.msgraph_mail_send_mime(session, mime.as_bytes()))
                .expect("send the invitation");

            let mut found = Vec::new();
            for _ in 0..30 {
                found = events_with_uid(&token, &uid);
                if !found.is_empty() {
                    break;
                }
                thread::sleep(Duration::from_secs(3));
            }
            assert_eq!(found.len(), 1, "Exchange files the invitation once");
            assert_eq!(found[0]["isOrganizer"], false);

            let calendar = graph(&token, "GET", "calendar?$select=id", None)["id"]
                .as_str()
                .expect("the default calendar has an id")
                .to_owned();
            let extra = user_line();
            let a = Replica::open("msgraph-calendar", &extra, &token);
            a.sync_until(&calendar, "the invitation reaches the store", |a| {
                a.item(&calendar, &uid).is_some()
            });
            let seq = a.item(&calendar, &uid).unwrap().seq;

            a.intent(
                &calendar,
                "calendar-reply",
                serde_json::json!({
                    "v": 1,
                    "source": a.source(),
                    "seq": seq,
                    "partstat": "ACCEPTED",
                    "comment": "Sent by the neverest live tests",
                }),
            );
            let intents = a.sync_intents(&calendar);
            assert_eq!(intents.len(), 1, "{intents:?}");
            assert!(intents[0]["error"].is_null(), "{intents:?}");
            assert_eq!(a.queue(), (0, Vec::new()), "the reply is acknowledged");

            let answered = events_with_uid(&token, &uid);
            assert_eq!(answered[0]["responseStatus"]["response"], "accepted");
        },
        || {
            for event in events_with_uid(&token, &uid) {
                let Some(id) = event["id"].as_str() else {
                    continue;
                };
                if let Err(err) =
                    connect(&token).call(|app, session| app.msgraph_event_delete(session, id))
                {
                    eprintln!("WARNING: leftover invitation {id}: {err:?}");
                }
            }
            delete_messages_about(&token, &uid);
        },
    );
}

/// Deletes the messages a run's invitations left in the test mailbox: the
/// sent copies, the requests, the replies and the bounces naming `uid`.
///
/// A bounce and the search index both lag behind the send, so the search
/// runs a few times, some seconds apart.
fn delete_messages_about(token: &str, uid: &str) {
    use std::{thread, time::Duration};

    let path = format!("messages?$search=%22{uid}%22&$select=id&$top=100");
    for _ in 0..3 {
        thread::sleep(Duration::from_secs(10));
        let messages = graph(token, "GET", &path, None)["value"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for message in messages {
            let Some(id) = message["id"].as_str() else {
                continue;
            };
            if let Err(err) =
                connect(token).call(|app, session| app.msgraph_message_delete(session, id))
            {
                eprintln!("WARNING: leftover message {id}: {err:?}");
            }
        }
    }
}
