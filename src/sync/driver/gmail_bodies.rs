//! # Gmail hydration
//!
//! Hydration of a Gmail source, whose message ids name a message across
//! its labels, over scripted sessions: two messages stating one
//! `Message-ID` keep their own bodies.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicU64},
};

use io_gmail::v1::rest::messages::encode_raw;
use io_pimdir::{
    change::PimdirWriteOp, client::PimdirSourceStore, collection::PimdirScope, object::PimdirHash,
};
use secrecy::SecretString;
use serde_json::json;

use crate::{
    account::{GmailAccount, SourceAccount, SourceAccountBackend},
    client::{Client, Pool},
    config::AccountConfig,
    gmail::{
        client::scripted::{batch_answer, scripted},
        run::GmailRun,
    },
    scripted::{Server, ok},
    sync::driver::{
        Authority, GoneBodies, Noted, Pacing, SourceCtx, hydrate_plans, open_store, phase2_hydrate,
        projection_view, sync_side,
    },
    sync::progress::Progress,
    throttle::Throttle,
};

const INBOX: &str = "gmail/INBOX";
const WORK: &str = "gmail/Work";

/// The store of a Gmail account syncing `INBOX` and `Work`, holding
/// `placements`.
fn store_holding(dir: &Path, placements: Vec<PimdirWriteOp>) -> PimdirSourceStore {
    let mut store = open_store(dir, "gmail", "gmail").unwrap();
    for collection in [INBOX, WORK] {
        store
            .ensure_collection(collection, "message/rfc822")
            .unwrap();
    }
    store.write(placements).unwrap();
    store
}

/// One connection to a scripted Gmail, its API and batch sessions.
fn connection() -> (SourceCtx, Server, Server) {
    let (client, api, batch) = scripted();
    let config: AccountConfig = toml::from_str("gmail.auth.token.raw = \"x\"").unwrap();
    let perms = config.sources().unwrap()["gmail"].permissions();
    let account = SourceAccount {
        backend: SourceAccountBackend::Gmail(GmailAccount {
            token: SecretString::from(String::from("token")),
            user_id: String::from("me"),
            alpn: Vec::new(),
            net: crate::app::net::direct(),
            run: Arc::new(GmailRun::new(Default::default())),
        }),
        #[cfg(feature = "smtp")]
        smtp: None,
        throttle: Arc::new(Throttle::new("gmail")),
        downloaded: Arc::new(AtomicU64::new(0)),
    };
    let ctx = SourceCtx {
        name: String::from("gmail"),
        namespace: String::from("gmail"),
        pool: Pool::of(account, Client::Gmail(Box::new(client))),
        perms,
        authority: Authority::Shared,
        refused: Vec::new(),
        rejected: Vec::new(),
        scope: PimdirScope::unbounded(),
        dry_run: false,
        accept_absences: false,
        capped: false,
        noted: Noted::default(),
    };
    (ctx, api, batch)
}

/// Phase 2 over `collections`, the run's gone bodies `gone`.
fn hydrate(
    store: &mut PimdirSourceStore,
    ctx: &mut SourceCtx,
    collections: &[String],
    gone: &GoneBodies,
) {
    hydrate_reporting(store, ctx, collections, gone, Progress::default());
}

/// [`hydrate`], reporting to `progress`.
fn hydrate_reporting(
    store: &mut PimdirSourceStore,
    ctx: &mut SourceCtx,
    collections: &[String],
    gone: &GoneBodies,
    progress: Progress<'_>,
) {
    let plans = hydrate_plans(store, "gmail", collections, None, gone).unwrap();
    let blobs = store.blob_stage();
    phase2_hydrate(
        "gmail",
        plans,
        &Pacing::default(),
        std::slice::from_mut(ctx),
        std::slice::from_mut(store),
        &blobs,
        Some(collections),
        gone,
        progress,
    )
    .unwrap();
}

/// Each placement of `collection` and the body it holds.
fn bodies(store: &PimdirSourceStore, collection: &str) -> Vec<(String, Option<PimdirHash>)> {
    let mut bodies: Vec<_> = projection_view(store, collection, "gmail")
        .unwrap()
        .into_iter()
        .map(|placement| (placement.handle.0, placement.object))
        .collect();
    bodies.sort();
    bodies
}

fn ids(ids: &[&str]) -> Vec<u8> {
    let messages: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
    ok(json!({ "messages": messages }))
}

/// Two messages stating one `Message-ID` under two labels land their own
/// bodies.
///
/// Gmail's message id is the server object id (pimdir SYNC §4), so no
/// upgrade links one's body to the other (SYNC §6).
#[test]
fn two_messages_of_one_message_id_keep_their_own_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = store_holding(dir.path(), Vec::new());
    let (mut ctx, api, batch) = connection();
    let blobs = store.blob_stage();
    let twin = |id: &str, label: &str| {
        json!({
            "id": id,
            "labelIds": [label],
            "sizeEstimate": 46,
            "payload": {"headers": [
                {"name": "Message-ID", "value": "<twin@example.org>"},
                {"name": "Date", "value": "Mon, 6 Jul 2026 14:00:00 +0200"},
            ]}
        })
    };
    let body = |id: &str| {
        let source = format!("Message-ID: <twin@example.org>\r\n\r\nBody of {id}\r\n");
        json!({ "id": id, "raw": encode_raw(source.as_bytes()) })
    };
    for (collection, id, label) in [(INBOX, "m1", "INBOX"), (WORK, "m2", "Label_1")] {
        api.answer(ok(json!({
            "emailAddress": "user@example.org",
            "historyId": "500"
        })));
        api.answer(ids(&[id]));
        batch.answer(batch_answer(&[(0, "200 OK", twin(id, label))]));
        sync_side(collection, &mut ctx, &mut store, &blobs, false, None).unwrap();
        batch.answer(batch_answer(&[(0, "200 OK", body(id))]));
        let collections = vec![collection.to_string()];
        hydrate(&mut store, &mut ctx, &collections, &GoneBodies::default());
    }

    let (inbox, work) = (bodies(&store, INBOX), bodies(&store, WORK));
    assert!(
        inbox[0].1.is_some() && work[0].1.is_some(),
        "{inbox:?} {work:?}"
    );
    assert_ne!(inbox[0].1, work[0].1, "each its own body");
    assert_eq!(api.left() + batch.left(), 0, "{:?}", batch.lines());
}
