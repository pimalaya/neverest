//! # Gmail client
//!
//! [`GmailClient`] wraps io-gmail's std client behind the adapter surface the
//! sync engine needs, syncing `message/rfc822` over the Gmail REST API.
//!
//! A message carries a set of labels, pimdir's one item in several collections:
//! the user labels plus [`SYSTEM_COLLECTIONS`], named as IMAP shows them, so
//! Gmail meets IMAP on one account. `UNREAD`, `STARRED` and `IMPORTANT` are
//! flags; the categories, partitioning `INBOX`, are left out.
//!
//! A handle is the Gmail message id, stable across labels, so no rekey ever
//! happens. The checkpoint is the mailbox `historyId`: a full round lists the
//! label's ids (plus three id-only flag listings), a delta projects the mailbox
//! history on the label, and an expired history id (404) restarts.
//!
//! A run resuming an open round lists its delta head first (pimdir SYNC §4),
//! the same projection from the round's history id, so arrivals show before it
//! closes; the label's later pages read what the head touched anew.
//!
//! Messages are read through Gmail's HTTP batch endpoint, a batch of a few
//! reads at a time across the source ([`super::batch`]), paced by the units its
//! reads cost; a message read under one label is not read again under another
//! in the same run ([`super::run`]).
//!
//! Pushes are label changes: a delete removes the collection's label (from
//! `INBOX` it archives), a move swaps two, and only a delete from `TRASH` is
//! permanent. A message gone counts as done. An append goes through
//! `messages.import`, its answered id checked before it is trusted.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{Read, Write},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::DateTime;
use io_free::{io::Io, run::Run, vocab::Yields};
use io_gmail::v1::{
    batch::{GmailBatchRequest, GmailBatchResponse, gmail_batch},
    client::{GmailRun as _, GmailSession},
    rest::{
        history::{GmailHistory, GmailHistoryType, list::GmailHistoryListParams},
        labels::{GmailLabel, GmailLabelType},
        messages::{
            GmailInternalDateSource, GmailMessage, GmailMessageFormat,
            batch_modify::gmail_message_batch_modify, decode_raw, encode_raw,
            import::GmailMessageImportParams, list::GmailMessageListParams,
            modify::gmail_message_modify,
        },
    },
    send::{GMAIL_API_BASE, GmailApiError, GmailSendError},
};
use io_http::coroutine::HttpSend;
use io_pimdir::{
    collection::PimdirScope,
    remote::{PimdirEnumerate, PimdirHead, PimdirListing},
    summary::{
        PimdirDerivation,
        mail::{derive_meta, message_id},
    },
};
use log::{debug, trace, warn};
use pimalaya_cli::error::CodedError;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::{
    account::GmailAccount,
    app::net::Exchange,
    client::{
        EnumEntry, Enumeration, Gone, Held, Listed, Renamed, StoredSize, WrittenItem, floor_of,
    },
    collection::Collection,
    error::{ErrorCode, names_the_request},
    flag::{Flag, FlagOp, IanaFlag},
    gmail::{
        batch::{self, Batcher, Read as ReadAs, Sizes},
        run::{GmailRun, Headed, History},
    },
    http::HttpHost,
    sync::invitation::Refusal,
    throttle::{GoogleAnswer, GoogleError, Request, Throttle, google_code, google_send, rfc3339},
};

/// Gmail system label marking an unread message; its absence means seen.
const UNREAD: &str = "UNREAD";
/// Gmail system label backing the shared `\Flagged` flag.
const STARRED: &str = "STARRED";
/// Gmail system label backing the shared `$Important` flag.
const IMPORTANT: &str = "IMPORTANT";
/// Gmail system label of the spam folder, hidden from other listings.
const SPAM: &str = "SPAM";
/// Gmail system label of the trash, hidden from other listings.
const TRASH: &str = "TRASH";

/// The system labels Gmail refuses in any label change, added or removed.
///
/// A message enters them by import alone and leaves them for the trash alone.
const FIXED_LABELS: &[&str] = &["DRAFT", "SENT"];

/// The system labels synced as collections, next to every user label.
const SYSTEM_COLLECTIONS: &[&str] = &["INBOX", "SENT", "DRAFT", SPAM, TRASH];

/// The history records a delta round reads.
const DELTA_HISTORY: &[GmailHistoryType] = &[
    GmailHistoryType::MessageAdded,
    GmailHistoryType::MessageDeleted,
    GmailHistoryType::LabelAdded,
    GmailHistoryType::LabelRemoved,
];

/// The page size of message and history listings, the API maximum.
const PAGE_SIZE: u32 = 500;

/// The ids one page of a round lists (pimdir SYNC §4).
const ROUND_PAGE_SIZE: u32 = 100;

/// How far below a scope the `after:` search reaches: Gmail files a
/// message by its reception, which may differ from its `Date`.
const SCOPE_MARGIN_DAYS: i64 = 2;

/// The most ids one `batchModify` takes.
const BATCH_SIZE: usize = 1000;

/// How many times an import's history is read before giving up on it.
const IMPORT_ATTEMPTS: u32 = 3;

/// The quota units a second the Gmail source holds itself to, across all its
/// connections.
///
/// Gmail meters a user at 250 units a second, a `messages.get` costing 5,
/// batched or not: 200 is 40 reads a second, a margin below the quota. The
/// minute's budget ([`super::run::UNITS_PER_MINUTE`]) binds.
pub const UNITS_PER_SECOND: f64 = 200.0;

/// What one `messages.get` costs, a batch costing it for each read.
pub const MESSAGE_GET_UNITS: u32 = units::MESSAGE_GET;

/// What each Gmail call costs in quota units, as Gmail bills them.
mod units {
    pub const LABEL_GET: u32 = 1;
    pub const LABELS_LIST: u32 = 1;
    pub const LABEL_CREATE: u32 = 5;
    pub const LABEL_DELETE: u32 = 5;
    pub const LABEL_PATCH: u32 = 5;
    pub const PROFILE_GET: u32 = 1;
    pub const MESSAGES_LIST: u32 = 5;
    pub const HISTORY_LIST: u32 = 2;
    pub const MESSAGE_GET: u32 = 5;
    pub const MESSAGE_IMPORT: u32 = 25;
    pub const MESSAGE_SEND: u32 = 100;
    pub const MESSAGE_DELETE: u32 = 10;
    pub const MESSAGE_MODIFY: u32 = 5;
    pub const BATCH_MODIFY: u32 = 50;
}

/// neverest's HTTP host serving Gmail, the API and the batch endpoint on
/// one connection per origin.
pub type GmailHost = HttpHost<GmailSession>;

/// A `messages.send` that failed.
#[derive(Debug)]
pub struct SendRawFailure {
    /// The client error, its status read off it.
    pub error: GmailSendError,
    /// Whether the request went whole and no answer was read whole.
    ///
    /// The message may have been taken. A status or a redirect is an answer;
    /// one that did not parse may be a 2xx, so it counts as none.
    pub unanswered: bool,
}

/// The live Gmail session of one side.
pub struct GmailClient {
    /// The connections to the API and to the batch endpoint, each opened at
    /// its first request and again as the server closes it.
    host: GmailHost,
    /// Label name to label id, refreshed from the label listing when a name
    /// misses.
    labels: HashMap<String, String>,
    /// The source's pacing and back-off, shared by its connections.
    throttle: Arc<Throttle>,
    /// What the source's connections share for the run.
    run: Arc<GmailRun>,
    /// The flag sets of the last label and query a round page read, and when.
    ///
    /// Kept for the run so the next page does not list them again for nothing.
    flag_sets: Option<((String, Option<String>), Instant, FlagSets)>,
}

impl GmailClient {
    /// Reaches the Gmail API, which then takes a bearer token, scoped to the
    /// mailbox owner (`me` or an address).
    ///
    /// A connection to the API is opened and closed here, so a server out
    /// of reach fails before the sync starts.
    pub fn connect(account: &GmailAccount, throttle: Arc<Throttle>) -> Result<Self> {
        let http_auth = format!("Bearer {}", account.token.expose_secret()).into();
        let mut session = GmailSession::new(http_auth);
        session.user_id = account.user_id.clone();
        let mut host = HttpHost::new(account.net.clone(), account.alpn.clone(), session);
        let base = Url::parse(GMAIL_API_BASE).context("Cannot parse the Gmail API base")?;
        host.reach(&base).context("Cannot connect to Gmail")?;

        Ok(Self {
            host,
            labels: HashMap::new(),
            throttle,
            run: Arc::clone(&account.run),
            flag_sets: None,
        })
    }

    /// Runs one Gmail operation costing `units` of quota over the host,
    /// which opens a connection again once the server closed it.
    ///
    /// The source's [`Throttle`] paces it and resends it while Gmail throttles
    /// it (429, 502 to 504, a 403 rate limit), by Google's reason
    /// ([`google_send`]); creations go through [`create`](Self::create).
    fn op<T>(
        &mut self,
        units: u32,
        run: impl FnMut(&mut GmailHost) -> Result<T, GmailSendError>,
    ) -> Result<T, GmailSendError> {
        self.send(Request::Idempotent, units, run)
    }

    /// Runs one Gmail request that creates something (a label, an import).
    ///
    /// Sent again on a refusal Gmail answers before doing anything (429, a rate
    /// limit), never on a 5xx, after which it may exist.
    fn create<T>(
        &mut self,
        units: u32,
        run: impl FnMut(&mut GmailHost) -> Result<T, GmailSendError>,
    ) -> Result<T, GmailSendError> {
        self.send(Request::Create, units, run)
    }

    /// Runs one Gmail request of `request`, as [`op`](Self::op) describes.
    fn send<T>(
        &mut self,
        request: Request,
        units: u32,
        run: impl FnMut(&mut GmailHost) -> Result<T, GmailSendError>,
    ) -> Result<T, GmailSendError> {
        let throttle = Arc::clone(&self.throttle);
        google_send(&mut self.host, &throttle, request, units, run)
    }

    /// Reads `ids` as `read` through batches ([`batch::read_all`]), handing
    /// each to `each` once, `None` for a message gone since it was listed.
    fn read_messages(
        &mut self,
        read: ReadAs,
        ids: &[String],
        sizes: Sizes<'_>,
        each: impl FnMut(String, Option<GmailMessage>) -> Result<()>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let run = Arc::clone(&self.run);
        let mut batcher = LiveBatcher { client: self };
        batch::read_all(&mut batcher, read, ids, &run.batch_size, sizes, each)
    }

    /// The label ids synced as collections: a message carrying two of them
    /// is listed twice.
    fn collection_ids(&self) -> HashSet<String> {
        self.labels.values().cloned().collect()
    }

    /// Lists the user labels and [`SYSTEM_COLLECTIONS`], counted when
    /// `with_counts` at one label get each.
    ///
    /// The name map is refreshed as a side effect.
    pub fn list_collections(&mut self, with_counts: bool) -> Result<Vec<Collection>> {
        let labels = self.list_labels()?;

        let mut collections = Vec::with_capacity(labels.len());
        for label in labels {
            let (total, unread) = if with_counts {
                let label = self
                    .op(units::LABEL_GET, |client| {
                        client.app.gmail_label_get(&mut client.session, &label.id)
                    })
                    .with_context(|| format!("Get label {} error", label.name))?;
                (label.messages_total, label.messages_unread)
            } else {
                (None, None)
            };

            let role = system_role(&label.id).map(String::from);
            collections.push(Collection {
                id: label.name.clone(),
                name: label.name,
                total,
                unread,
                role,
                takes_tasks: None,
            });
        }

        Ok(collections)
    }

    /// The role each system label states, by collection name. A check-only
    /// probe; user labels state none.
    pub fn mailbox_roles(&mut self) -> Result<BTreeMap<String, String>> {
        Ok(self
            .list_labels()?
            .into_iter()
            .filter_map(|label| Some((label.name, system_role(&label.id)?.to_owned())))
            .collect())
    }

    /// Lists the labels synced as collections, refreshing the name map.
    fn list_labels(&mut self) -> Result<Vec<GmailLabel>> {
        let labels: Vec<GmailLabel> = self
            .op(units::LABELS_LIST, |client| {
                client.app.gmail_label_list(&mut client.session)
            })
            .context("List labels error")?
            .labels
            .into_iter()
            .filter(is_collection)
            .collect();

        self.labels = labels
            .iter()
            .map(|label| (label.name.clone(), label.id.clone()))
            .collect();

        trace!("labels: {:?}", self.labels.keys());
        Ok(labels)
    }

    /// Resolves a collection name to its label id, case-insensitively,
    /// refreshing the name map on a miss.
    fn label_id(&mut self, name: &str) -> Result<String> {
        if let Some(id) = lookup_label(&self.labels, name) {
            return Ok(id);
        }
        self.list_labels()?;
        lookup_label(&self.labels, name).with_context(|| format!("Unknown Gmail label {name}"))
    }

    /// Creates the label `name` under `parent`, the top level when `None`,
    /// answering the collection name it is listed under.
    ///
    /// An existing label of that name is answered as is (pimdir Annex B.2
    /// `collection-create`).
    pub fn create_child_label(&mut self, parent: Option<&str>, name: &str) -> Result<String> {
        let label = child_label(parent, name)?;
        self.list_labels()?;
        if let Some((existing, _)) = self
            .labels
            .iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(&label.name))
        {
            return Ok(existing.clone());
        }

        let created = self
            .create(units::LABEL_CREATE, |client| {
                client.app.gmail_label_create(&mut client.session, &label)
            })
            .with_context(|| format!("Create label {} error", label.name))?;
        let name = created.name.clone();
        self.labels.insert(created.name, created.id);
        Ok(name)
    }

    /// Creates a user label; a system label is never created.
    pub fn create_collection(&mut self, name: &str) -> Result<()> {
        if is_system(name) {
            bail!("Gmail system label {name} cannot be created");
        }

        let label = GmailLabel {
            name: name.to_owned(),
            ..Default::default()
        };
        let label = self
            .create(units::LABEL_CREATE, |client| {
                client.app.gmail_label_create(&mut client.session, &label)
            })
            .with_context(|| format!("Create label {name} error"))?;

        self.labels.insert(label.name, label.id);
        Ok(())
    }

    /// Deletes a user label, its messages keeping their other labels; a
    /// system label is never deleted.
    pub fn delete_collection(&mut self, name: &str) -> Result<()> {
        if is_system(name) {
            bail!("Gmail system label {name} cannot be deleted");
        }

        let id = self.label_id(name)?;
        self.op(units::LABEL_DELETE, |client| {
            client.app.gmail_label_delete(&mut client.session, &id)
        })
        .with_context(|| format!("Delete label {name} error"))?;

        self.labels.retain(|_, label| *label != id);
        Ok(())
    }

    /// Renames the label `label` to `name` under its parent, its nested labels
    /// following, answering what it is then (pimdir Annex B.2).
    ///
    /// Gmail nests by name, so nested labels go one by one, deepest first, a
    /// cut run resuming from the old names; names match ignoring case. Done
    /// already is success; a system label, a taken name or one gone is refused.
    pub fn rename_label(&mut self, label: &str, name: &str) -> Result<Renamed> {
        let refused = |why: String| Err(anyhow::Error::new(Refusal(why)));

        if is_system(label) {
            return refused(format!("Gmail system label {label} keeps its name"));
        }
        let parent = label.rsplit_once('/').map(|(parent, _)| parent);
        let target = child_label(parent, name)?.name;
        let renamed = Renamed {
            id: target.clone(),
            name: target.clone(),
            delimiter: Some('/'),
        };
        if target == label {
            return Ok(renamed);
        }

        self.list_labels()?;
        let held = |labels: &HashMap<String, String>, name: &str| lookup_label(labels, name);
        let under = format!("{label}/");
        let mut nested: Vec<(String, String)> = self
            .labels
            .iter()
            .filter(|(name, _)| name.starts_with(&under))
            .map(|(name, id)| (name.clone(), id.clone()))
            .collect();
        match (held(&self.labels, label), held(&self.labels, &target)) {
            (Some(held), Some(other)) if held != other => {
                return refused(format!("Gmail label {target} already exists"));
            }
            (None, None) if nested.is_empty() => {
                return refused(format!("No Gmail label {label} to rename"));
            }
            _ => {}
        }

        nested.sort_by_key(|(name, _)| std::cmp::Reverse(name.matches('/').count()));
        if let Some(id) = held(&self.labels, label) {
            nested.push((label.to_owned(), id));
        }
        for (old, id) in nested {
            let new = format!("{target}{}", &old[label.len()..]);
            let patch = GmailLabel {
                id,
                name: new.clone(),
                ..Default::default()
            };
            self.op(units::LABEL_PATCH, |client| {
                client.app.gmail_label_patch(&mut client.session, &patch)
            })
            .with_context(|| format!("Rename label {old} to {new} error"))?;
            self.labels.remove(&old);
            self.labels.insert(new, patch.id);
        }

        Ok(renamed)
    }

    /// Deletes the label `label` (pimdir Annex B.2 `collection-delete`).
    ///
    /// Refused with a label nested under it or as a system label; one already
    /// gone is success. Its messages keep their other labels, All Mail at
    /// least: Gmail deletes no labelled message.
    pub fn delete_label(&mut self, label: &str) -> Result<()> {
        if is_system(label) {
            return Err(anyhow::Error::new(Refusal(format!(
                "Gmail system label {label} cannot be deleted"
            ))));
        }
        self.list_labels()?;
        let Some(id) = lookup_label(&self.labels, label) else {
            return Ok(());
        };
        let under = format!("{label}/");
        let mut nested: Vec<&str> = self
            .labels
            .keys()
            .filter(|name| name.starts_with(&under))
            .map(String::as_str)
            .collect();
        if !nested.is_empty() {
            nested.sort();
            return Err(anyhow::Error::new(Refusal(format!(
                "Gmail label {label} holds {}: delete them first",
                nested.join(", ")
            ))));
        }

        self.op(units::LABEL_DELETE, |client| {
            client.app.gmail_label_delete(&mut client.session, &id)
        })
        .with_context(|| format!("Delete label {label} error"))?;
        self.labels.retain(|_, held| *held != id);
        Ok(())
    }

    /// Lists one page of a label (pimdir SYNC §4), no band head: Gmail dates
    /// no label change.
    ///
    /// A delta projects the history since the checkpoint, an expired id
    /// rejecting it; a round lists newest first, [`ROUND_PAGE_SIZE`] ids a page
    /// under `after:` ([`floor_of`]).
    pub fn enumerate(
        &mut self,
        collection: &str,
        request: &PimdirEnumerate,
        held: Held<'_>,
    ) -> Result<Listed> {
        let label = self.label_id(collection)?;

        match &request.listing {
            PimdirListing::Head(head) => match head_start(collection, head) {
                HeadStart::From(start) => self.delta_head(collection, &label, &start, held),
                HeadStart::NoHead => Ok(Listed::NoHead),
                HeadStart::Rejected => Ok(Listed::HeadRejected),
            },
            PimdirListing::Delta(checkpoint) => {
                let Some(start) = decode_checkpoint(&checkpoint.0) else {
                    return Ok(Listed::CursorRejected);
                };
                match self.changes(&label, &start, &held) {
                    Ok(changes) => self
                        .delta_round(collection, &label, changes, held)
                        .map(Listed::Page),
                    Err(err) => history_rejected(
                        err,
                        Listed::CursorRejected,
                        collection,
                        format!("List history of {collection} error"),
                    ),
                }
            }
            PimdirListing::Round { cursor, band } => {
                let token = match cursor {
                    None => None,
                    Some(cursor) => match decode_checkpoint(&cursor.0) {
                        Some(token) => Some(token),
                        None => return Ok(Listed::CursorRejected),
                    },
                };
                let scope = floor_of(&request.scope);
                self.round_page(collection, &label, token, *band, &scope, held)
            }
        }
    }

    /// The head of an open round (pimdir SYNC §4): the label's delta since the
    /// history id `start`, with the history id Gmail holds now.
    ///
    /// What it touched is recorded, so later pages read it anew.
    fn delta_head(
        &mut self,
        collection: &str,
        label: &str,
        start: &str,
        held: Held<'_>,
    ) -> Result<Listed> {
        let at = Instant::now();
        let changes = match self.changes(label, start, &held) {
            Ok(changes) => changes,
            Err(err) => {
                let context = format!("List the head of {collection} error");
                return history_rejected(err, Listed::HeadRejected, collection, context);
            }
        };

        let touched: Vec<String> = changes
            .changed
            .iter()
            .chain(&changes.deleted)
            .cloned()
            .collect();
        let head = self.delta_round(collection, label, changes, held)?;
        self.run.headed(label, at, touched);
        Ok(Listed::Page(head))
    }

    /// One page of a round over `scope`, from its start or from `token`.
    ///
    /// Bound and kept members are flagged from this label's listings, the rest
    /// read; one a head touched is read after the head, one gone left out, and
    /// a narrowed last page hands all the label's ids.
    fn round_page(
        &mut self,
        collection: &str,
        label: &str,
        token: Option<String>,
        band: bool,
        scope: &PimdirScope,
        held: Held<'_>,
    ) -> Result<Listed> {
        debug!("begin gmail round page");
        trace!("collection: {collection}, resumed: {}", token.is_some());

        let checkpoint = match token.is_none() && !band {
            true => Some(
                self.op(units::PROFILE_GET, |client| {
                    client.app.gmail_profile_get(&mut client.session)
                })
                .context("Get Gmail profile error")?
                .history_id
                .context("Gmail profile carries no history id")?
                .into_bytes(),
            ),
            false => None,
        };

        let query = scope_query(scope);
        let label_ids = [label.to_owned()];
        let params = GmailMessageListParams {
            q: query.as_deref(),
            label_ids: &label_ids,
            max_results: Some(ROUND_PAGE_SIZE),
            page_token: token.as_deref(),
            include_spam_trash: label == SPAM || label == TRASH,
        };
        let page = match self.op(units::MESSAGES_LIST, |client| {
            client.app.gmail_message_list(&mut client.session, &params)
        }) {
            Ok(page) => page,
            Err(err) if token.is_some() && is_bad_request(&err) => {
                warn!("gmail page token of {collection} refused, restarting the round");
                return Ok(Listed::CursorRejected);
            }
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context(format!("List messages of {collection} error"))
                );
            }
        };

        let run = Arc::clone(&self.run);
        let head = run.head(label);
        let since = head.as_ref().map(|head| head.at);
        let ids = page.messages.into_iter().map(|message| message.id);
        let Buckets {
            bound,
            kept,
            fresh,
            labels_only,
            unread,
        } = sort_page(ids, &held, &run, head.as_ref());

        let mut items = Vec::with_capacity(bound.len() + kept.len() + unread.len());
        if !bound.is_empty() || !kept.is_empty() {
            let flags = self.flag_sets(label, query.as_deref(), since)?;
            items.extend(flagged_items(bound, kept, &flags));
        }

        let mut left = Vec::new();
        for (id, holds, message) in fresh {
            settle(label, id, holds, &message, &mut items, &mut left);
        }
        let shared = self.collection_ids();
        let mut bytes = 0;
        for (read, ids) in [(ReadAs::Minimal, labels_only), (ReadAs::Metadata, unread)] {
            let at = Instant::now();
            let holds = read == ReadAs::Minimal;
            self.read_messages(read, &ids, &|_| 0, |id, message| {
                let Some(message) = message else {
                    return Ok(());
                };
                if !holds {
                    bytes += serde_json::to_vec(&message).map_or(0, |json| json.len() as u64);
                }
                keep(&run, &shared, &id, &message, !holds, at);
                settle(label, id, holds, &message, &mut items, &mut left);
                Ok(())
            })
            .with_context(|| format!("Read the metadata of {collection} error"))?;
        }
        if !left.is_empty() {
            debug!(
                "{} member(s) of {collection} left the label since it was listed",
                left.len()
            );
            trace!("left: {left:?}");
        }

        let narrowed = query.is_some();
        let next = page.next_page_token.as_deref();
        let enumerated = match enumerates_all(query.as_deref(), next) {
            true => Some(
                self.list_ids(label, None, None)
                    .with_context(|| format!("Enumerate the ids of {collection} error"))?,
            ),
            false => None,
        };

        debug!("end of gmail round page");
        trace!(
            "items: {}, last: {}",
            items.len(),
            page.next_page_token.is_none()
        );

        Ok(Listed::Page(Enumeration {
            items,
            vanished: Vec::new(),
            complete: true,
            cursor: page.next_page_token.map(String::into_bytes),
            checkpoint,
            bytes,
            narrowed,
            enumerated,
            truncated: false,
            errored: Vec::new(),
            out_of_scope: 0,
            date_narrowed: false,
        }))
    }

    /// The flag-like labels of a label's messages under `query`.
    ///
    /// Three id-only listings read once a run rather than one get a message,
    /// and again when read before `since`, the label's head.
    fn flag_sets(
        &mut self,
        label: &str,
        query: Option<&str>,
        since: Option<Instant>,
    ) -> Result<FlagSets> {
        let key = (label.to_owned(), query.map(String::from));
        if let Some((cached, at, sets)) = &self.flag_sets
            && flag_sets_fresh(cached, *at, &key, since)
        {
            return Ok(sets.clone());
        }

        let at = Instant::now();
        let sets = FlagSets {
            unread: self
                .list_ids(label, Some(UNREAD), query)?
                .into_iter()
                .collect(),
            starred: self
                .list_ids(label, Some(STARRED), query)?
                .into_iter()
                .collect(),
            important: self
                .list_ids(label, Some(IMPORTANT), query)?
                .into_iter()
                .collect(),
        };
        self.flag_sets = Some((key, at, sets.clone()));
        Ok(sets)
    }

    /// Lists the ids of a label's messages, narrowed to the ones also
    /// carrying `and` when given and to `query`.
    ///
    /// Spam and trash are listed only from their own label, as Gmail's own
    /// views do.
    fn list_ids(
        &mut self,
        label: &str,
        and: Option<&str>,
        query: Option<&str>,
    ) -> Result<Vec<String>> {
        let label_ids: Vec<String> = [Some(label), and]
            .into_iter()
            .flatten()
            .map(String::from)
            .collect();

        let mut ids = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let params = GmailMessageListParams {
                q: query,
                label_ids: &label_ids,
                max_results: Some(PAGE_SIZE),
                page_token: token.as_deref(),
                include_spam_trash: label == SPAM || label == TRASH,
            };
            let page = self
                .op(units::MESSAGES_LIST, |client| {
                    client.app.gmail_message_list(&mut client.session, &params)
                })
                .with_context(|| format!("List messages of {label_ids:?} error"))?;

            ids.extend(page.messages.into_iter().map(|message| message.id));
            match page.next_page_token {
                Some(next) => token = Some(next),
                None => return Ok(ids),
            }
        }
    }

    /// Reads the history since `start`, paged: the mailbox's whole, or
    /// `label`'s.
    ///
    /// Answers the records and the history id the next round starts from; the
    /// error comes back unwrapped, telling an expired history id (404) apart.
    fn history(
        &mut self,
        label: Option<&str>,
        start: &str,
        types: &[GmailHistoryType],
    ) -> Result<(Vec<GmailHistory>, String), GmailSendError> {
        let mut records = Vec::new();
        let mut checkpoint = start.to_owned();
        let mut token: Option<String> = None;
        loop {
            let params = GmailHistoryListParams {
                start_history_id: start,
                label_id: label,
                history_types: types,
                max_results: Some(PAGE_SIZE),
                page_token: token.as_deref(),
            };
            let page = self.op(units::HISTORY_LIST, |client| {
                client.app.gmail_history_list(&mut client.session, &params)
            })?;

            records.extend(page.history);
            if let Some(id) = page.history_id {
                checkpoint = id;
            }
            match page.next_page_token {
                Some(next) => token = Some(next),
                None => return Ok((records, checkpoint)),
            }
        }
    }

    /// The changes of `label` since `start`, projected from the mailbox
    /// history the run reads once ([`GmailRun::history`]).
    fn changes(
        &mut self,
        label: &str,
        start: &str,
        held: &Held<'_>,
    ) -> Result<Changes, GmailSendError> {
        let run = Arc::clone(&self.run);
        run.history(
            start,
            || {
                debug!("read the gmail history since {start}");
                let at = Instant::now();
                let (records, next) = self.history(None, start, DELTA_HISTORY)?;
                Ok(History::new(start, at, &records, next))
            },
            |history| {
                let (changed, deleted) = history.project(label, start, |id| held.holds(id));
                Changes {
                    changed,
                    deleted,
                    next: history.next.clone(),
                    since: history.at,
                }
            },
        )
    }

    /// The collections of `settled`, by name and checkpoint, whose labels
    /// the history names no change for since, with the mailbox's history id.
    ///
    /// One read from the earliest checkpoint serves them all and the other
    /// deltas ([`GmailRun::history`]); `held` answers which ids a collection
    /// binds. A history unreadable or expired names none.
    pub fn quiet_labels(
        &mut self,
        settled: &[(String, String)],
        mut held: impl FnMut(&str, &[String]) -> Result<HashSet<String>>,
    ) -> Result<Vec<(String, String)>> {
        let Some(start) = settled
            .iter()
            .filter_map(|(_, start)| start.parse::<u64>().ok())
            .min()
        else {
            return Ok(Vec::new());
        };
        let start = start.to_string();
        let mut labels = Vec::with_capacity(settled.len());
        for (collection, checkpoint) in settled {
            labels.push((collection, self.label_id(collection)?, checkpoint));
        }

        let run = Arc::clone(&self.run);
        let quiet = run.history(
            &start,
            || {
                debug!("read the gmail history since {start}");
                let at = Instant::now();
                let (records, next) = self.history(None, &start, DELTA_HISTORY)?;
                Ok::<_, GmailSendError>(History::new(&start, at, &records, next))
            },
            |history| quiet_of(history, &labels, &mut held),
        );

        match quiet {
            Ok(quiet) => quiet,
            Err(err) => {
                debug!("gmail history since {start} unread, every label listed: {err}");
                Ok(Vec::new())
            }
        }
    }

    /// Folds a label's changes into a delta.
    ///
    /// Records are increments, not state, so each changed message is read again
    /// (its labels, or its metadata when unbound): still labelled, it is an
    /// item; otherwise or gone, it vanished.
    fn delta_round(
        &mut self,
        collection: &str,
        label: &str,
        changes: Changes,
        held: Held<'_>,
    ) -> Result<Enumeration> {
        debug!("begin gmail delta round");
        trace!(
            "collection: {collection}, changed: {}, deleted: {}",
            changes.changed.len(),
            changes.deleted.len()
        );

        let run = Arc::clone(&self.run);
        let next = changes.next;
        let mut fold = fold_changes(
            label,
            changes.changed,
            changes.deleted,
            &held,
            &run,
            changes.since,
        );
        let labels_only = std::mem::take(&mut fold.labels_only);
        let metadata = std::mem::take(&mut fold.metadata);

        let shared = self.collection_ids();
        let mut bytes = 0;
        for (read, ids) in [(ReadAs::Minimal, labels_only), (ReadAs::Metadata, metadata)] {
            let at = Instant::now();
            let bound = read == ReadAs::Minimal;
            self.read_messages(read, &ids, &|_| 0, |id, message| {
                if let Some(message) = &message {
                    if !bound {
                        bytes += serde_json::to_vec(message).map_or(0, |json| json.len() as u64);
                    }
                    keep(&run, &shared, &id, message, !bound, at);
                }
                fold.read(label, id, bound, message.as_ref());
                Ok(())
            })
            .with_context(|| format!("Read the changes of {collection} error"))?;
        }

        debug!("end of gmail delta round");
        trace!(
            "items: {}, vanished: {}",
            fold.items.len(),
            fold.vanished.len()
        );

        let mut delta = Enumeration::delta(fold.items, fold.vanished, next.into_bytes());
        delta.bytes = bytes;
        Ok(delta)
    }

    /// What names each of an id set, by batches of metadata reads; a
    /// message gone is left out.
    pub fn fetch_summaries(&mut self, ids: &[&str]) -> Result<Vec<(String, PimdirDerivation)>> {
        let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        let run = Arc::clone(&self.run);
        let shared = self.collection_ids();
        let at = Instant::now();
        let mut summaries = Vec::with_capacity(ids.len());
        self.read_messages(ReadAs::Metadata, &ids, &|_| 0, |id, message| {
            if let Some(message) = message {
                keep(&run, &shared, &id, &message, true, at);
                let meta = message_meta(&message);
                summaries.push((id, meta));
            }
            Ok(())
        })
        .context("Read message metadata error")?;
        Ok(summaries)
    }

    /// Streams the bodies of an id set by batches of raw reads, each written to
    /// its sink as its batch lands, answering the ids gone since listed.
    ///
    /// Sizes come from the run's metadata reads, else the store (`stored`),
    /// else a minimal read; a batch holds about [`batch::RAW_BATCH_BYTES`], one
    /// past [`batch::ALONE_BYTES`] alone.
    pub fn fetch_bodies<S: Write>(
        &mut self,
        ids: &[&str],
        stored: StoredSize<'_>,
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        let (mut sizes, unknown) = plan_sizes(ids, &self.run, stored);

        let mut gone = Vec::new();
        self.read_messages(ReadAs::Minimal, &unknown, &|_| 0, |id, message| {
            match message {
                Some(message) => {
                    sizes.insert(id, message.size_estimate.unwrap_or(0));
                }
                None => gone.push(id),
            }
            Ok(())
        })
        .context("Read message sizes error")?;

        let ids: Vec<String> = ids
            .iter()
            .filter(|id| !gone.iter().any(|gone| gone == **id))
            .map(|id| id.to_string())
            .collect();
        let size = |id: &str| sizes.get(id).copied().unwrap_or(0);
        self.read_messages(ReadAs::Raw, &ids, &size, |id, message| {
            let Some(message) = message else {
                debug!("message {id} gone before its body was read");
                gone.push(id);
                return Ok(());
            };
            let raw = raw_body(&id, message)?;
            let mut sink = open(&id).with_context(|| format!("Open body sink for {id} error"))?;
            sink.write_all(&raw)
                .with_context(|| format!("Store body {id} error"))?;
            drop(raw);
            done(&id, None, sink).with_context(|| format!("Commit body {id} error"))?;
            Ok(())
        })
        .context("Read message bodies error")?;
        Ok(gone)
    }

    /// Streams one message's raw RFC 5322 bytes into `sink`; a message
    /// gone fails with [`Gone`].
    pub fn get_item_stream(&mut self, id: &str, mut sink: impl Write) -> Result<Option<String>> {
        let raw = self.message_raw(id)?;
        sink.write_all(&raw)
            .with_context(|| format!("Stream body {id} error"))?;
        Ok(None)
    }

    /// Fetches the raw RFC 5322 bytes of one message, base64url-decoded.
    fn message_raw(&mut self, id: &str) -> Result<Vec<u8>> {
        let message = match self.op(units::MESSAGE_GET, |client| {
            client
                .app
                .gmail_message_get(&mut client.session, id, GmailMessageFormat::Raw, &[])
        }) {
            Ok(message) => message,
            Err(err) => return Err(raw_read_error(id, err)),
        };
        raw_body(id, message)
    }

    /// Closes the host's connections and reaches the API again.
    ///
    /// A send then never goes out over a connection Gmail closed while it
    /// idled, nor at a server out of reach.
    pub fn fresh_stream(&mut self) -> Result<()> {
        self.host
            .fresh()
            .context("Cannot close the Gmail connections")?;
        let base = Url::parse(GMAIL_API_BASE).context("Cannot parse the Gmail API base")?;
        self.host.reach(&base).context("Cannot connect to Gmail")
    }

    /// Sends raw MIME through `messages.send`, which files the message in
    /// SENT itself, and returns the id Gmail gave it.
    ///
    /// Sent again on a refusal alone ([`create`](Self::create)). Gmail reads
    /// the recipients from the headers, `Bcc` included and stripped. A
    /// failure tells, as a Graph send's, whether it went whole unanswered.
    pub fn send_raw(&mut self, raw: &[u8]) -> Result<String, SendRawFailure> {
        let message = GmailMessage {
            raw: Some(encode_raw(raw)),
            ..Default::default()
        };
        let sent = self.create(units::MESSAGE_SEND, |client| {
            client.forget();
            client.app.gmail_message_send(&mut client.session, &message)
        });
        let error = match sent {
            Ok(sent) => return Ok(sent.id),
            Err(error) => error,
        };
        let unanswered = send_unanswered(&error, &self.host.exchange());
        Err(SendRawFailure { error, unanswered })
    }

    /// Adds the label of `collection` to the message `id`, the one way a
    /// sent message is filed outside SENT, with no second message.
    pub fn label_message(&mut self, id: &str, collection: &str) -> Result<()> {
        let label = self.label_id(collection)?;
        self.modify(&[id], &[label], &[])
            .map(drop)
            .with_context(|| format!("Label message {id} with {collection} error"))
    }

    /// Imports a message into a label with its flags, keeping its own date
    /// and `Message-ID`, and returns the id it really got.
    ///
    /// `import` may answer an id that 404s, so the answer is checked; on a miss
    /// the message is found by `hint`, a derived `Message-ID` compared as it
    /// stands, among what the label's history added since the call.
    pub fn add_item_stream(
        &mut self,
        collection: &str,
        flags: &[Flag],
        mut source: impl Read,
        hint: Option<&str>,
    ) -> Result<WrittenItem> {
        let label = self.label_id(collection)?;

        let mut raw = Vec::new();
        source
            .read_to_end(&mut raw)
            .context("Read message to import error")?;

        let start = self
            .op(units::PROFILE_GET, |client| {
                client.app.gmail_profile_get(&mut client.session)
            })
            .context("Get Gmail profile error")?
            .history_id
            .context("Gmail profile carries no history id")?;

        let (mut label_ids, _) = label_patch(flags, FlagOp::Set);
        label_ids.insert(0, label.clone());
        let message = GmailMessage {
            raw: Some(encode_raw(&raw)),
            label_ids,
            ..Default::default()
        };
        drop(raw);
        let params = GmailMessageImportParams {
            internal_date_source: Some(GmailInternalDateSource::DateHeader),
            deleted: false,
            never_mark_spam: true,
            process_for_calendar: false,
        };
        let answered = self
            .create(units::MESSAGE_IMPORT, |client| {
                client
                    .app
                    .gmail_message_import(&mut client.session, &message, params)
            })
            .with_context(|| format!("Import message into {collection} error"))?
            .id;

        match self.op(units::MESSAGE_GET, |client| {
            client.app.gmail_message_get(
                &mut client.session,
                &answered,
                GmailMessageFormat::Minimal,
                &[],
            )
        }) {
            Ok(_) => {
                return Ok(WrittenItem {
                    id: answered,
                    revision: None,
                });
            }
            Err(err) if is_not_found(&err) => {
                debug!("imported id {answered} not found, searching the history");
            }
            Err(err) => {
                return Err(
                    anyhow::Error::new(err).context(format!("Get message {answered} error"))
                );
            }
        }

        let Some(hint) = hint.filter(|hint| !hint.is_empty()) else {
            bail!(
                "Gmail answered import id {answered}, which does not exist, and the message has no Message-ID to find it by"
            );
        };

        for attempt in 1..=IMPORT_ATTEMPTS {
            let (records, _) = self
                .history(Some(&label), &start, &[GmailHistoryType::MessageAdded])
                .with_context(|| format!("List history of {collection} error"))?;

            for id in history_added(&records) {
                let message = self
                    .op(units::MESSAGE_GET, |client| {
                        client.app.gmail_message_get(
                            &mut client.session,
                            &id,
                            GmailMessageFormat::Metadata,
                            &["Message-ID"],
                        )
                    })
                    .with_context(|| format!("Get message {id} metadata error"))?;
                let stated = message
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.header("Message-ID"))
                    .and_then(message_id);
                if stated.as_deref() == Some(hint) {
                    return Ok(WrittenItem { id, revision: None });
                }
            }

            if attempt < IMPORT_ATTEMPTS {
                thread::sleep(Duration::from_secs(1));
            }
        }

        bail!(
            "Gmail answered import id {answered}, which does not exist, and the history of {collection} shows no message <{hint}>"
        )
    }

    /// Deletes one message from a label by removing that label.
    ///
    /// From `INBOX` it archives, from `TRASH` it deletes for good, from `DRAFT`
    /// and `SENT` it trashes; a message gone already is deleted.
    pub fn delete_item(&mut self, collection: &str, id: &str) -> Result<()> {
        let label = self.label_id(collection)?;

        match delete_action(&label) {
            DeleteAction::Delete => {
                let deleted = self.op(units::MESSAGE_DELETE, |client| {
                    client.app.gmail_message_delete(&mut client.session, id)
                });
                deleted_or_gone(id, deleted)?;
            }
            DeleteAction::Trash => {
                self.modify(&[id], &[TRASH.to_owned()], &[])
                    .map(drop)
                    .with_context(|| format!("Trash message {id} of {collection} error"))?;
            }
            DeleteAction::Remove => {
                self.modify(&[id], &[], &[label])
                    .map(drop)
                    .with_context(|| format!("Remove {collection} from message {id} error"))?;
            }
        }

        Ok(())
    }

    /// Moves messages from one label to another in one modify each batch,
    /// each moved message paired with its id, which a label change keeps.
    ///
    /// Out of `DRAFT` or `SENT` only to `TRASH`, which trashes them, and never
    /// into them: Gmail refuses either label in a change, coded `unsupported`.
    /// A message gone already counts as moved, paired with nothing.
    pub fn move_items(
        &mut self,
        from: &str,
        to: &str,
        ids: &[&str],
    ) -> Result<Vec<(String, String)>> {
        let from_label = self.label_id(from)?;
        let to_label = self.label_id(to)?;
        let Some((add, remove)) = label_move(&from_label, &to_label)? else {
            return Ok(Vec::new());
        };
        let moved = self
            .modify(ids, &add, &remove)
            .with_context(|| match remove.is_empty() {
                true => format!("Trash messages of {from} error"),
                false => format!("Move messages from {from} to {to} error"),
            })?;

        Ok(moved_pairs(moved))
    }

    /// Adds `add` and removes `remove` as `UNREAD`, `STARRED` and `IMPORTANT`
    /// label changes.
    ///
    /// One modify names only the labels they map to; flags with no label drop.
    pub fn update_flags(&mut self, ids: &[&str], add: &[Flag], remove: &[Flag]) -> Result<()> {
        let (labels_add, labels_remove) = flag_patch(add, remove);
        if labels_add.is_empty() && labels_remove.is_empty() {
            return Ok(());
        }

        self.modify(ids, &labels_add, &labels_remove)
            .map(drop)
            .context("Update message flags error")
    }

    /// Adds and removes labels on an id set by chunks ([`gmail_modify`]),
    /// answering the ids it modified, a message gone left out.
    ///
    /// One chunk is one request of the throttle: a chunk of one is paced as
    /// a `modify`, any other as a `batchModify`.
    fn modify(&mut self, ids: &[&str], add: &[String], remove: &[String]) -> Result<Vec<String>> {
        let mut done = Vec::with_capacity(ids.len());

        for chunk in ids.chunks(BATCH_SIZE) {
            let owned: Vec<String> = chunk.iter().map(|id| id.to_string()).collect();
            let units = match chunk {
                [_] => units::MESSAGE_MODIFY,
                _ => units::BATCH_MODIFY,
            };
            let modified = self.op(units, |client| {
                let HttpHost { app, session } = client;
                app.run(|io| {
                    session.run(io, async |http, auth, user| {
                        gmail_modify(http, auth, user, &owned, add, remove).await
                    })
                })
            })?;
            done.extend(modified);
        }

        Ok(done)
    }
}

/// The batch sender over a live Gmail session ([`Batcher`]).
struct LiveBatcher<'c> {
    client: &'c mut GmailClient,
}

impl Batcher for LiveBatcher<'_> {
    /// One batch to the batch endpoint, through the source's gate (one batch in
    /// flight by default) and paced by the units of all its reads.
    ///
    /// Each read is tagged by its index, whatever its id holds.
    fn batch(
        &mut self,
        ids: &[String],
        read: ReadAs,
    ) -> Result<Vec<GmailBatchResponse<GmailMessage>>> {
        let user = self.client.host.session.user_id.clone();
        let requests = ids
            .iter()
            .enumerate()
            .map(|(n, id)| {
                GmailBatchRequest::message_get(n, &user, id, read.format(), read.headers())
            })
            .collect::<Result<Vec<_>, _>>()
            .context("Build Gmail batch error")?;
        let units = units::MESSAGE_GET.saturating_mul(ids.len() as u32);

        let run = Arc::clone(&self.client.run);
        let pass = run.enter();
        let answers = self
            .client
            .send(Request::Idempotent, units, |client| {
                let HttpHost { app, session } = client;
                app.run(|io| {
                    session.run(io, async |http, auth, _| {
                        gmail_batch::<_, GmailMessage>(http, auth, &requests).await
                    })
                })
            })
            .context("Send Gmail batch error")?;
        drop(pass);

        Ok(answers
            .into_iter()
            .map(|mut answer| {
                if let Some(id) = answer.id.parse::<usize>().ok().and_then(|n| ids.get(n)) {
                    answer.id = id.clone();
                }
                answer
            })
            .collect())
    }

    fn single(&mut self, id: &str, read: ReadAs) -> Result<Option<GmailMessage>> {
        match self.client.op(units::MESSAGE_GET, |client| {
            client
                .app
                .gmail_message_get(&mut client.session, id, read.format(), read.headers())
        }) {
            Ok(message) => Ok(Some(message)),
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(anyhow::Error::new(err).context(format!("Get message {id} error"))),
        }
    }

    fn pause(&mut self, wait: Duration) -> Result<()> {
        let throttle = &self.client.throttle;
        let fits = throttle.waits_in_process(wait);
        let pause = pause_verdict(throttle.blocked(), fits, wait, SystemTime::now());
        if let Pause::GiveUp(until) = pause {
            throttle.give_up(until);
        }
        if let Some(refusal) = pause.refusal() {
            return Err(refusal.into());
        }
        debug!("gmail batch paused {} ms", wait.as_millis());
        thread::sleep(wait);
        Ok(())
    }

    fn give_up(&mut self, until: SystemTime) {
        warn!("gmail throttled, giving up until {}", rfc3339(until));
        self.client.throttle.give_up(until);
    }
}

/// A label's changes since a checkpoint, projected from the run's history.
struct Changes {
    /// The ids to read again.
    changed: Vec<String>,
    /// The ids deleted for good.
    deleted: Vec<String>,
    /// The checkpoint the next delta starts from.
    next: String,
    /// When the history was read: a message read before is no evidence.
    since: Instant,
}

impl GoogleError for GmailSendError {
    fn answer(&self) -> Option<GoogleAnswer<'_>> {
        match self {
            Self::Api(err) => Some(google_answer(err)),
            _ => None,
        }
    }

    fn throttled(message: String) -> Self {
        Self::Api(Box::new(GmailApiError {
            status: 429,
            message,
            ..Default::default()
        }))
    }
}

/// Whether a Gmail answer in an error chain refused the change as it stands.
///
/// Its status names the request ([`names_the_request`]); a rate limit is told
/// apart by [`crate::error::refusal`].
pub(crate) fn refuses(cause: &(dyn std::error::Error + 'static)) -> bool {
    match cause.downcast_ref::<GmailSendError>() {
        Some(GmailSendError::Api(err)) => names_the_request(err.status),
        _ => false,
    }
}

/// The code of a Gmail refusal in an error chain ([`google_code`]).
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    match cause.downcast_ref::<GmailSendError>()? {
        GmailSendError::Api(err) => google_code(&google_answer(err)),
        _ => None,
    }
}

/// A Gmail error as the throttle reads it.
fn google_answer(err: &GmailApiError) -> GoogleAnswer<'_> {
    GoogleAnswer {
        status: err.status,
        message: &err.message,
        reasons: &err.reasons,
        detail_reasons: &err.detail_reasons,
        google_status: err.google_status.as_deref(),
    }
}

/// A raw read's bytes, its base64 dropped as soon as it is decoded.
fn raw_body(id: &str, mut message: GmailMessage) -> Result<Vec<u8>> {
    let raw = message
        .raw
        .take()
        .with_context(|| format!("Raw message {id} carries no body"))?;
    drop(message);
    decode_raw(&raw).map_err(|err| anyhow!("Decode raw message {id} error: {err}"))
}

/// Keeps a message read at `at` for the rest of the run.
///
/// Whole when it carries another label synced as a collection, which will list
/// it too, else its size alone, for its body read.
fn keep(
    run: &GmailRun,
    shared: &HashSet<String>,
    id: &str,
    message: &GmailMessage,
    metadata: bool,
    at: Instant,
) {
    let collections = message
        .label_ids
        .iter()
        .filter(|label| shared.contains(*label))
        .count();
    if collections > 1 {
        let mut message = message.clone();
        if message.id.is_empty() {
            message.id = id.to_owned();
        }
        run.keep(&message, metadata, at);
    } else if let Some(size) = message.size_estimate {
        run.keep_size(id, size);
    }
}

/// Settles a changed message of a delta: an item of `label` while it still
/// carries the label, named by its binding when `bound`, else vanished.
fn settle(
    label: &str,
    id: String,
    bound: bool,
    message: &GmailMessage,
    items: &mut Vec<EnumEntry>,
    vanished: &mut Vec<String>,
) {
    if !belongs(&message.label_ids, label) {
        vanished.push(id);
    } else if bound {
        let flags = flags_from_labels(&message.label_ids);
        items.push(EnumEntry::bare(id, flags, None));
    } else {
        items.push(named_entry(&id, message));
    }
}

/// Adds `add` and removes `remove` on `ids` of the mailbox of `user`:
/// one `messages.modify` for one message, one `batchModify` for more.
///
/// Answers the ids modified. A message gone already counts as done
/// ([`modify_fallback`]): a modify answered 404 succeeds, and a batch answered
/// 404 is modified again one message at a time.
async fn gmail_modify<V: Yields<HttpSend>>(
    io: Io<V>,
    auth: &SecretString,
    user: &str,
    ids: &[String],
    add: &[String],
    remove: &[String],
) -> Result<Vec<String>, GmailSendError> {
    let mut done = Vec::with_capacity(ids.len());

    if let [id] = ids {
        match gmail_message_modify(io, auth, user, id, add, remove).await {
            Ok(_) => done.push(id.clone()),
            Err(err) => match modify_fallback(&err, false) {
                ModifyFallback::Gone => debug!("message {id} already gone, nothing to modify"),
                ModifyFallback::OneByOne | ModifyFallback::Fail => return Err(err),
            },
        }
        return Ok(done);
    }

    let err = match gmail_message_batch_modify(io, auth, user, ids, add, remove).await {
        Ok(_) => return Ok(ids.to_vec()),
        Err(err) => err,
    };
    if modify_fallback(&err, true) != ModifyFallback::OneByOne {
        return Err(err);
    }

    debug!("batch modify answered 404, modifying its messages one by one");
    for id in ids {
        match gmail_message_modify(io, auth, user, id, add, remove).await {
            Ok(_) => done.push(id.clone()),
            Err(err) => match modify_fallback(&err, false) {
                ModifyFallback::Gone => debug!("message {id} already gone, nothing to modify"),
                ModifyFallback::OneByOne | ModifyFallback::Fail => return Err(err),
            },
        }
    }

    Ok(done)
}

/// The `labels` collections (collection, label id, checkpoint) that `history`
/// names no change for since their checkpoint, with the mailbox's history id.
///
/// A change named for a message the label neither carries nor binds
/// (`held` answers which of the named ids a collection binds) is none.
fn quiet_of(
    history: &History,
    labels: &[(&String, String, &String)],
    mut held: impl FnMut(&str, &[String]) -> Result<HashSet<String>>,
) -> Result<Vec<(String, String)>> {
    let mut quiet = Vec::new();

    for (collection, label, checkpoint) in labels {
        let (changed, deleted) = history.project(label, checkpoint, |_| true);
        let named: Vec<String> = changed.into_iter().chain(deleted).collect();
        let unchanged = named.is_empty() || {
            let bound = held(collection, &named)?;
            let (changed, deleted) = history.project(label, checkpoint, |id| bound.contains(id));
            changed.is_empty() && deleted.is_empty()
        };
        if unchanged {
            quiet.push((collection.to_string(), history.next.clone()));
        }
    }

    Ok(quiet)
}

/// What a refused label change leaves to do ([`modify_fallback`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModifyFallback {
    /// The message is gone: nothing left to change, done without it.
    Gone,
    /// A message of the batch is gone: each is modified alone.
    OneByOne,
    /// Any other refusal fails the change.
    Fail,
}

/// What a label change refused with `err` leaves to do, a `batch` one
/// or one message's.
fn modify_fallback(err: &GmailSendError, batch: bool) -> ModifyFallback {
    match (is_not_found(err), batch) {
        (true, true) => ModifyFallback::OneByOne,
        (true, false) => ModifyFallback::Gone,
        (false, _) => ModifyFallback::Fail,
    }
}

/// How a message leaves a label it is deleted from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeleteAction {
    /// Out of `TRASH`: deleted for good.
    Delete,
    /// Out of `DRAFT` or `SENT`, which Gmail refuses in a label change:
    /// trashed.
    Trash,
    /// Out of any other label: that label removed.
    Remove,
}

/// How a message leaves `label` when deleted from it.
fn delete_action(label: &str) -> DeleteAction {
    if label == TRASH {
        DeleteAction::Delete
    } else if FIXED_LABELS.contains(&label) {
        DeleteAction::Trash
    } else {
        DeleteAction::Remove
    }
}

/// The labels a move from `from` to `to` adds and removes, `None` for a
/// move within one label.
///
/// Out of `DRAFT` or `SENT` only to `TRASH`, adding it alone, and never
/// into them: Gmail refuses either label in a change, coded `unsupported`.
fn label_move(from: &str, to: &str) -> Result<Option<(Vec<String>, Vec<String>)>> {
    if from == to {
        return Ok(None);
    }
    if FIXED_LABELS.contains(&from) && to == TRASH {
        return Ok(Some((vec![to.to_owned()], Vec::new())));
    }
    if let Some(fixed) = [from, to]
        .into_iter()
        .find(|label| FIXED_LABELS.contains(label))
    {
        let message = format!(
            "Gmail moves no message into or out of {fixed}, only imports into it \
             or trashes from it"
        );
        return Err(CodedError::new(ErrorCode::Unsupported, message).into());
    }

    Ok(Some((vec![to.to_owned()], vec![from.to_owned()])))
}

/// The moved messages paired with their ids, which a label change keeps.
fn moved_pairs(moved: Vec<String>) -> Vec<(String, String)> {
    moved.into_iter().map(|id| (id.clone(), id)).collect()
}

/// A delete of message `id` as Gmail answered it: gone already counts as
/// deleted.
fn deleted_or_gone<T>(id: &str, deleted: Result<T, GmailSendError>) -> Result<()> {
    match deleted {
        Ok(_) => Ok(()),
        Err(err) if is_not_found(&err) => {
            debug!("message {id} already gone");
            Ok(())
        }
        Err(err) => Err(anyhow::Error::new(err).context(format!("Delete message {id} error"))),
    }
}

/// The error a raw read of message `id` failed with: [`Gone`] on a 404.
fn raw_read_error(id: &str, err: GmailSendError) -> anyhow::Error {
    match is_not_found(&err) {
        true => anyhow::Error::new(err).context(Gone(id.to_owned())),
        false => anyhow::Error::new(err).context(format!("Get raw message {id} error")),
    }
}

/// Whether a send failing with `err` ended its `exchange` written whole with no
/// answer, so it may have been taken; a status or a redirect answered it.
fn send_unanswered(err: &GmailSendError, exchange: &Exchange) -> bool {
    let answered = matches!(
        err,
        GmailSendError::Api(_) | GmailSendError::UnexpectedRedirect(_)
    );
    !answered && exchange.written
}

/// What a batched read asked to wait does ([`pause_verdict`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pause {
    /// Sleeps the wait out.
    Sleep,
    /// The source gave up until then already.
    Blocked(SystemTime),
    /// The wait is past the longest: the source gives up until then.
    GiveUp(SystemTime),
}

impl Pause {
    /// The refusal a read given up fails with, coded `rate-limited`.
    fn refusal(self) -> Option<CodedError<ErrorCode>> {
        let message = match self {
            Self::Sleep => return None,
            Self::Blocked(until) => format!(
                "Gmail gave up after being throttled, until {}",
                rfc3339(until)
            ),
            Self::GiveUp(until) => format!("Gmail throttled, giving up until {}", rfc3339(until)),
        };
        Some(CodedError::new(ErrorCode::RateLimited, message))
    }
}

/// What a wait of `wait` asked at `now` does, the source `blocked` until
/// then or not, the wait `fits` the longest one or not.
fn pause_verdict(
    blocked: Option<SystemTime>,
    fits: bool,
    wait: Duration,
    now: SystemTime,
) -> Pause {
    match (blocked, fits) {
        (Some(until), _) => Pause::Blocked(until),
        (None, false) => Pause::GiveUp(now + wait),
        (None, true) => Pause::Sleep,
    }
}

/// Where a head starts ([`head_start`]).
#[derive(Debug, Eq, PartialEq)]
enum HeadStart {
    /// From this history id.
    From(String),
    /// Nowhere: Gmail lists no band head.
    NoHead,
    /// Nowhere: a head from no history id restarts the round.
    Rejected,
}

/// Where `head`, of `collection`, starts.
fn head_start(collection: &str, head: &PimdirHead) -> HeadStart {
    let checkpoint = match head {
        PimdirHead::Band { .. } => return HeadStart::NoHead,
        PimdirHead::Delta(checkpoint) => checkpoint,
    };
    match decode_checkpoint(&checkpoint.0) {
        Some(start) => HeadStart::From(start),
        None => {
            warn!("gmail head of {collection} asked from no history id, restarting the round");
            HeadStart::Rejected
        }
    }
}

/// A failed history read of `collection`: `rejected` if the history expired
/// (404), restarting the round, else `err` said by `context`.
fn history_rejected(
    err: GmailSendError,
    rejected: Listed,
    collection: &str,
    context: String,
) -> Result<Listed> {
    if is_not_found(&err) {
        warn!("gmail history of {collection} expired, restarting the round");
        return Ok(rejected);
    }
    Err(anyhow::Error::new(err).context(context))
}

/// A round page's members sorted by what each needs ([`sort_page`]).
#[derive(Debug, Default)]
struct Buckets {
    /// Bound members no head touched, flagged from the label's listings.
    bound: Vec<String>,
    /// Unbound members no head touched that the run read, named by it.
    kept: Vec<(String, GmailMessage)>,
    /// Members a head touched that the run read since: settled by that
    /// read, bound or not.
    fresh: Vec<(String, bool, GmailMessage)>,
    /// Bound members a head touched, their labels to read again.
    labels_only: Vec<String>,
    /// Unbound members to read.
    unread: Vec<String>,
}

/// Sorts the members `ids` of a round page by what each needs, as `held`
/// binds them, `run` read them and the label's `head` touched them.
///
/// A member the head touched is never taken as it stood before it.
fn sort_page(
    ids: impl IntoIterator<Item = String>,
    held: &Held<'_>,
    run: &GmailRun,
    head: Option<&Headed>,
) -> Buckets {
    let since = head.map(|head| head.at);
    let touched = |id: &str| head.is_some_and(|head| head.touched.contains(id));
    let mut buckets = Buckets::default();

    for id in ids {
        let holds = held.holds(&id);
        if !touched(&id) {
            if holds {
                buckets.bound.push(id);
            } else if let Some(message) = run.seen(&id, true, None) {
                buckets.kept.push((id, message));
            } else {
                buckets.unread.push(id);
            }
        } else if let Some(message) = run.seen(&id, !holds, since) {
            buckets.fresh.push((id, holds, message));
        } else if holds {
            buckets.labels_only.push(id);
        } else {
            buckets.unread.push(id);
        }
    }

    buckets
}

/// The items of the `bound` and `kept` members of a page, flagged from
/// the label's own `flags` listings, whatever the run read.
fn flagged_items(
    bound: Vec<String>,
    kept: Vec<(String, GmailMessage)>,
    flags: &FlagSets,
) -> Vec<EnumEntry> {
    let bound = bound.into_iter().map(|id| {
        let flags = flags.of(&id);
        EnumEntry::bare(id, flags, None)
    });
    let kept = kept.into_iter().map(|(id, message)| {
        let mut entry = named_entry(&id, &message);
        entry.flags = flags.of(&id);
        entry
    });

    bound.chain(kept).collect()
}

/// Whether a round's last page hands every id of the label: a page of a
/// `query` narrowed listing with no `next` page token.
fn enumerates_all(query: Option<&str>, next: Option<&str>) -> bool {
    query.is_some() && next.is_none()
}

/// Whether the flag sets `cached` for a label and query, read `at`, serve the
/// listing of `key`: the same, read at or after `since`, the label's head.
fn flag_sets_fresh(
    cached: &(String, Option<String>),
    at: Instant,
    key: &(String, Option<String>),
    since: Option<Instant>,
) -> bool {
    cached == key && since.is_none_or(|since| at >= since)
}

/// A label's changes folding into a delta ([`fold_changes`]).
#[derive(Debug, Default)]
struct ChangeFold {
    /// The changed members still in the label.
    items: Vec<EnumEntry>,
    /// The members gone from the label.
    vanished: Vec<String>,
    /// The bound members to read the labels of.
    labels_only: Vec<String>,
    /// The unbound members to read the metadata of.
    metadata: Vec<String>,
}

impl ChangeFold {
    /// Folds the read of `id`, `bound` or not: an item while it carries
    /// `label`, else vanished, as when gone.
    fn read(&mut self, label: &str, id: String, bound: bool, message: Option<&GmailMessage>) {
        match message {
            Some(message) => settle(
                label,
                id,
                bound,
                message,
                &mut self.items,
                &mut self.vanished,
            ),
            None => self.vanished.push(id),
        }
    }
}

/// Folds the `changed` and `deleted` members of `label` since `since`.
///
/// Records are increments, not state: a changed member the run read since
/// settles from that read, the others are left to read again, their labels
/// when `held` binds them, else their metadata.
fn fold_changes(
    label: &str,
    changed: Vec<String>,
    deleted: Vec<String>,
    held: &Held<'_>,
    run: &GmailRun,
    since: Instant,
) -> ChangeFold {
    let mut fold = ChangeFold {
        vanished: deleted,
        ..Default::default()
    };

    for id in changed {
        let bound = held.holds(&id);
        match run.seen(&id, !bound, Some(since)) {
            Some(message) => fold.read(label, id, bound, Some(&message)),
            None if bound => fold.labels_only.push(id),
            None => fold.metadata.push(id),
        }
    }

    fold
}

/// The known sizes of messages `ids` before their body reads, from the run's
/// reads else the store (`stored`), and the unknown ids, to read minimal first.
fn plan_sizes(
    ids: &[&str],
    run: &GmailRun,
    stored: StoredSize<'_>,
) -> (HashMap<String, u64>, Vec<String>) {
    let mut sizes = HashMap::with_capacity(ids.len());
    let mut unknown = Vec::new();

    for id in ids {
        match run
            .take_size(id)
            .or_else(|| stored(id).filter(|size| *size > 0))
        {
            Some(size) => {
                sizes.insert(id.to_string(), size);
            }
            None => unknown.push(id.to_string()),
        }
    }

    (sizes, unknown)
}

/// The labels a flag push adds and removes: `add` and `remove` mapped to
/// `UNREAD`, `STARRED` and `IMPORTANT`, flags with no label dropped.
fn flag_patch(add: &[Flag], remove: &[Flag]) -> (Vec<String>, Vec<String>) {
    let (mut labels_add, mut labels_remove) = label_patch(add, FlagOp::Add);
    let (more_add, more_remove) = label_patch(remove, FlagOp::Remove);
    labels_add.extend(more_add);
    labels_remove.extend(more_remove);
    (labels_add, labels_remove)
}

/// Whether a client error is a missing resource (HTTP 404): an expired
/// history id, or a message that does not exist.
fn is_not_found(err: &GmailSendError) -> bool {
    err.status() == Some(404)
}

/// Whether Gmail refused a request as malformed (HTTP 400), which is how it
/// answers a page token it no longer takes.
fn is_bad_request(err: &GmailSendError) -> bool {
    err.status() == Some(400)
}

/// The flag-like labels of a label's messages, as id sets.
#[derive(Clone, Debug, Default)]
struct FlagSets {
    unread: BTreeSet<String>,
    starred: BTreeSet<String>,
    important: BTreeSet<String>,
}

impl FlagSets {
    /// The shared flag set of message `id`.
    fn of(&self, id: &str) -> BTreeSet<Flag> {
        flags(
            self.unread.contains(id),
            self.starred.contains(id),
            self.important.contains(id),
        )
    }
}

/// A listed message named by its metadata.
fn named_entry(id: &str, message: &GmailMessage) -> EnumEntry {
    EnumEntry {
        id: id.to_owned(),
        flags: flags_from_labels(&message.label_ids),
        revision: None,
        meta: Some(message_meta(message)),
    }
}

/// The search narrowing a listing to a scope's floor.
///
/// `after:` [`SCOPE_MARGIN_DAYS`] below `since`, in epoch seconds read as an
/// instant, never `before:`, which reads the arrival ([`floor_of`]): a superset
/// of the scope by `Date`.
fn scope_query(scope: &PimdirScope) -> Option<String> {
    let since = DateTime::parse_from_rfc3339(scope.since.as_deref()?).ok()?;
    let at = since.checked_sub_signed(chrono::Duration::days(SCOPE_MARGIN_DAYS))?;
    Some(format!("after:{}", at.timestamp()))
}

/// Whether a label is synced as a collection: every user label, and the
/// [`SYSTEM_COLLECTIONS`].
fn is_collection(label: &GmailLabel) -> bool {
    match label.label_type {
        Some(GmailLabelType::User) => !label.id.is_empty() && !label.name.is_empty(),
        _ => is_system(&label.id),
    }
}

/// The role a system label states, by its id.
fn system_role(id: &str) -> Option<&'static str> {
    match id {
        "INBOX" => Some("inbox"),
        "SENT" => Some("sent"),
        "DRAFT" => Some("drafts"),
        SPAM => Some("junk"),
        TRASH => Some("trash"),
        _ => None,
    }
}

/// The label a `collection-create` asks Gmail for: `name` under `parent`.
///
/// Gmail nests a label by its name (`Parent/Child`); a system label takes no
/// child, and a name holding `/` would nest by itself.
fn child_label(parent: Option<&str>, name: &str) -> Result<GmailLabel> {
    if name.trim().is_empty() || name.contains('/') {
        return Err(anyhow::Error::new(Refusal(format!(
            "A Gmail label name is not blank and holds no /: {name}"
        ))));
    }
    let name = match parent {
        Some(parent) if is_system(parent) => {
            return Err(anyhow::Error::new(Refusal(format!(
                "Gmail system label {parent} takes no child label"
            ))));
        }
        Some(parent) => format!("{parent}/{name}"),
        None if is_system(name) => {
            return Err(anyhow::Error::new(Refusal(format!(
                "Gmail system label {name} cannot be created"
            ))));
        }
        None => name.to_owned(),
    };

    Ok(GmailLabel {
        name,
        ..Default::default()
    })
}

/// Whether a collection name is one of the [`SYSTEM_COLLECTIONS`], whose
/// name is their id.
fn is_system(name: &str) -> bool {
    SYSTEM_COLLECTIONS.contains(&name)
}

/// Finds a label id by collection name, case-insensitively, as Gmail
/// refuses two labels differing by case.
fn lookup_label(labels: &HashMap<String, String>, name: &str) -> Option<String> {
    labels
        .iter()
        .find(|(label, _)| label.eq_ignore_ascii_case(name))
        .map(|(_, id)| id.clone())
}

/// Whether a message carrying `label_ids` is a member of `label`'s collection.
///
/// A spam or trashed message is one of `SPAM` or `TRASH` only, as the listings
/// exclude it everywhere else.
fn belongs(label_ids: &[String], label: &str) -> bool {
    let has = |id: &str| label_ids.iter().any(|l| l == id);
    has(label) && (label == SPAM || label == TRASH || !(has(SPAM) || has(TRASH)))
}

/// The ids a history reports added, in order, without duplicates.
fn history_added(records: &[GmailHistory]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    records
        .iter()
        .flat_map(|record| &record.messages_added)
        .map(|added| added.message.id.clone())
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// The shared flag set of a message from its flag-like labels.
fn flags(unread: bool, starred: bool, important: bool) -> BTreeSet<Flag> {
    let mut flags = BTreeSet::new();
    if !unread {
        flags.insert(Flag::from_iana(IanaFlag::Seen));
    }
    if starred {
        flags.insert(Flag::from_iana(IanaFlag::Flagged));
    }
    if important {
        flags.insert(Flag::from_iana(IanaFlag::Important));
    }
    flags
}

/// Derives the shared flag set from a message's label ids.
fn flags_from_labels(label_ids: &[String]) -> BTreeSet<Flag> {
    let has = |label: &str| label_ids.iter().any(|id| id == label);
    flags(has(UNREAD), has(STARRED), has(IMPORTANT))
}

/// Translates a flag-store operation into Gmail `(addLabelIds,
/// removeLabelIds)`.
///
/// `\Seen` maps to the absence of `UNREAD`, so its polarity is inverted.
/// Every other flag is dropped: drafts and spam are collections here, and a
/// custom keyword turned label would file the message in a new collection.
fn label_patch(flags: &[Flag], op: FlagOp) -> (Vec<String>, Vec<String>) {
    let mut add = Vec::new();
    let mut remove = Vec::new();

    match op {
        FlagOp::Add | FlagOp::Remove => {
            let adding = matches!(op, FlagOp::Add);
            for (label, inverted) in flags.iter().filter_map(label_of) {
                if adding ^ inverted {
                    &mut add
                } else {
                    &mut remove
                }
                .push(label.to_owned());
            }
        }
        FlagOp::Set => {
            let has = |iana: IanaFlag| flags.iter().any(|flag| flag.iana() == Some(iana));
            for (wanted, label, inverted) in [
                (has(IanaFlag::Seen), UNREAD, true),
                (has(IanaFlag::Flagged), STARRED, false),
                (has(IanaFlag::Important), IMPORTANT, false),
            ] {
                if wanted ^ inverted {
                    &mut add
                } else {
                    &mut remove
                }
                .push(label.to_owned());
            }
        }
    }

    (add, remove)
}

/// Maps a shared flag to its Gmail `(label, inverted)` pair, or `None` when
/// the flag has no Gmail label.
fn label_of(flag: &Flag) -> Option<(&'static str, bool)> {
    match flag.iana() {
        Some(IanaFlag::Seen) => Some((UNREAD, true)),
        Some(IanaFlag::Flagged) => Some((STARRED, false)),
        Some(IanaFlag::Important) => Some((IMPORTANT, false)),
        _ => None,
    }
}

/// What names a message read as metadata (pimdir STORAGE Annex A.1).
///
/// The headers a summary reads are laid out as their header block, each from
/// its first entry, unfolded, and read by io-pimdir's body derivation, so both
/// tiers agree. Size and attachment mark are Gmail's, restated at `Full`.
fn message_meta(message: &GmailMessage) -> PimdirDerivation {
    let mut header = String::new();
    for name in batch::SUMMARY_HEADERS {
        let stated = message.payload.as_ref().and_then(|p| p.header(name));
        if let Some(value) = stated {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    header.push_str("\r\n");

    let size = message.size_estimate.filter(|size| *size > 0);
    derive_meta(header.as_bytes(), size, None)
}

/// Decodes checkpoint bytes back into a history id; `None` for an absent,
/// empty or non-UTF-8 checkpoint, which forces a full round.
fn decode_checkpoint(bytes: &[u8]) -> Option<String> {
    let id = std::str::from_utf8(bytes).ok()?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// A Gmail client over scripted sessions, for the tests here and the
/// driver's.
#[cfg(test)]
pub(crate) mod scripted {
    use crate::{gmail::client::*, scripted::Server};

    /// A batch answer, its parts tagged by the index of their read.
    pub(crate) fn batch_answer(parts: &[(usize, &str, serde_json::Value)]) -> Vec<u8> {
        let mut body = String::new();
        for (n, status, json) in parts {
            body.push_str("--b\r\nContent-Type: application/http\r\n");
            body.push_str(&format!("Content-ID: <response-{n}>\r\n\r\n"));
            body.push_str(&format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\r\n{json}\r\n"
            ));
        }
        body.push_str("--b--\r\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: multipart/mixed; boundary=b\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// A Gmail host over the scripted `server`, for the mailbox `me`.
    pub(crate) fn host(server: Server) -> GmailHost {
        let context = GmailSession::new(SecretString::from("Bearer token"));
        HttpHost::scripted(server, context)
    }

    /// A client over two scripted wires, the API's and the batch
    /// endpoint's, knowing the labels `INBOX` and `Work` (`Label_1`).
    pub(crate) fn scripted() -> (GmailClient, Server, Server) {
        let api = Server::new(vec![Vec::new()]);
        let batch = Server::new(vec![Vec::new()]);
        let routes = Server::routed([
            ("gmail.googleapis.com", api.clone()),
            ("www.googleapis.com", batch.clone()),
        ]);
        let client = GmailClient {
            host: host(routes),
            labels: HashMap::from([
                (String::from("INBOX"), String::from("INBOX")),
                (String::from("Work"), String::from("Label_1")),
                (String::from("TRASH"), String::from("TRASH")),
                (String::from("DRAFT"), String::from("DRAFT")),
                (String::from("SENT"), String::from("SENT")),
            ]),
            throttle: Arc::new(Throttle::new("gmail")),
            run: Arc::new(GmailRun::new(Default::default())),
            flag_sets: None,
        };
        (client, api, batch)
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::pin, slice};

    use io_free::{
        buffer::ReadBufferNone,
        pump::{Pump, PumpState},
    };
    use io_gmail::v1::{
        rest::messages::delete::gmail_message_delete,
        send::{GmailApiError, GmailSendError},
    };
    use io_http::{
        coroutine::{Http, HttpOutput, HttpSendError, HttpYield},
        rfc9110::{response::HttpResponse, status::HttpStatusCode},
    };
    use io_net::NetError;
    use io_pimdir::{collection::PimdirCheckpoint, summary::PimdirSummary};
    use serde_json::json;

    use crate::{
        app::net::{Asked, record},
        error::{Failure, refusal},
        gmail::{
            client::*,
            run::{GmailSettings, History},
        },
        kind::mail::vectors::VECTORS,
    };

    /// The vocabulary token the coroutines run with.
    const IO: Io<Http> = Io::new();

    /// Runs `coroutine`, answering each request with the next of `replies`;
    /// gives its output and each request's method and path, all replies asked.
    fn script<F: Future>(coroutine: F, replies: Vec<HttpResponse>) -> (F::Output, Vec<String>) {
        let coroutine = pin!(coroutine);
        let mut pump = Pump::<Http, _, _>::new(coroutine, ReadBufferNone::default());
        let mut replies = replies.into_iter();
        let mut asked = Vec::new();

        let output = loop {
            match pump.resume() {
                PumpState::Yielded { request, answer } => {
                    let HttpYield::Send(params) = request else {
                        panic!("a send, not another request");
                    };
                    let request = params.request;
                    asked.push(format!("{} {}", request.method, request.url.path()));
                    let reply = replies.next().expect("a reply for each request");
                    answer.reply(HttpOutput::Send(Ok(reply)));
                }
                PumpState::Complete(output) => break output,
            }
        };

        assert_eq!(replies.count(), 0, "every reply asked");
        (output, asked)
    }

    /// A response of `status` carrying the JSON `body`.
    fn response(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status: HttpStatusCode(status),
            version: "HTTP/1.1".into(),
            headers: vec![(
                String::from("content-type"),
                String::from("application/json"),
            )],
            body: body.as_bytes().to_vec(),
        }
    }

    /// The error Gmail answers a request with, `status` carrying `body`, as
    /// io-gmail reads it off the response.
    fn refused(status: u16, body: &str) -> GmailSendError {
        let auth = SecretString::from("Bearer token");
        let deleted = gmail_message_delete(IO, &auth, "me", "m1");
        let (deleted, _) = script(deleted, vec![response(status, body)]);
        deleted.unwrap_err()
    }

    const GONE: &str = r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;

    #[test]
    fn a_created_label_nests_under_its_parent_by_name() {
        assert_eq!(child_label(None, "Archives").unwrap().name, "Archives");
        assert_eq!(
            child_label(Some("Projects"), "2026").unwrap().name,
            "Projects/2026"
        );

        let refused = |parent: Option<&str>, name: &str| {
            child_label(parent, name)
                .unwrap_err()
                .chain()
                .any(|cause| cause.is::<Refusal>())
        };
        assert!(refused(Some("INBOX"), "Sub"));
        assert!(refused(None, "TRASH"));
        assert!(refused(None, "a/b"));
        assert!(refused(None, " "));
    }

    #[test]
    fn system_labels_state_their_role_user_labels_none() {
        assert_eq!(system_role("INBOX"), Some("inbox"));
        assert_eq!(system_role("DRAFT"), Some("drafts"));
        assert_eq!(system_role("SPAM"), Some("junk"));
        assert_eq!(system_role("Label_12"), None);
    }

    fn labels(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn user_labels_and_five_system_labels_are_collections() {
        let listed: Vec<GmailLabel> = serde_json::from_str(
            r#"[
                {"id": "INBOX", "name": "INBOX", "type": "system"},
                {"id": "TRASH", "name": "TRASH", "type": "system"},
                {"id": "UNREAD", "name": "UNREAD", "type": "system"},
                {"id": "STARRED", "name": "STARRED", "type": "system"},
                {"id": "CATEGORY_SOCIAL", "name": "CATEGORY_SOCIAL", "type": "system"},
                {"id": "CHAT", "name": "CHAT", "type": "system"},
                {"id": "Label_1", "name": "Parent/Child", "type": "user"}
            ]"#,
        )
        .unwrap();

        let kept: Vec<&str> = listed
            .iter()
            .filter(|label| is_collection(label))
            .map(|label| label.name.as_str())
            .collect();
        assert_eq!(kept, ["INBOX", "TRASH", "Parent/Child"]);

        let map = HashMap::from([(String::from("Parent/Child"), String::from("Label_1"))]);
        assert_eq!(
            lookup_label(&map, "parent/child").as_deref(),
            Some("Label_1")
        );
        assert_eq!(lookup_label(&map, "Missing"), None);
    }

    #[test]
    fn flag_labels_map_to_iana_flags() {
        assert_eq!(
            flags_from_labels(&labels(&["INBOX", "STARRED", "IMPORTANT"])),
            BTreeSet::from([
                Flag::from_iana(IanaFlag::Seen),
                Flag::from_iana(IanaFlag::Flagged),
                Flag::from_iana(IanaFlag::Important),
            ])
        );
        assert!(flags_from_labels(&labels(&["INBOX", "UNREAD", "DRAFT"])).is_empty());
    }

    #[test]
    fn a_label_patch_inverts_seen_and_drops_the_rest() {
        let seen = Flag::from_iana(IanaFlag::Seen);
        let flagged = Flag::from_iana(IanaFlag::Flagged);
        let draft = Flag::from_iana(IanaFlag::Draft);
        let custom = Flag::from_raw("$Work");

        assert_eq!(
            label_patch(&[seen.clone(), draft.clone(), custom.clone()], FlagOp::Add),
            (vec![], labels(&["UNREAD"]))
        );
        assert_eq!(
            label_patch(&[seen.clone(), flagged.clone()], FlagOp::Remove),
            (labels(&["UNREAD"]), labels(&["STARRED"]))
        );
        assert_eq!(
            label_patch(&[flagged, draft, custom], FlagOp::Set),
            (labels(&["UNREAD", "STARRED"]), labels(&["IMPORTANT"]))
        );
    }

    #[test]
    fn spam_and_trash_belong_to_their_own_label_only() {
        assert!(belongs(&labels(&["INBOX", "UNREAD"]), "INBOX"));
        assert!(!belongs(&labels(&["SENT"]), "INBOX"));
        assert!(!belongs(&labels(&["Label_1", "TRASH"]), "Label_1"));
        assert!(belongs(&labels(&["Label_1", "TRASH"]), "TRASH"));
        assert!(belongs(&labels(&["SPAM"]), "SPAM"));
    }

    #[test]
    fn a_history_names_the_messages_it_added_once() {
        let records: Vec<GmailHistory> = serde_json::from_str(
            r#"[
                {"id": "1", "messagesAdded": [{"message": {"id": "a"}}]},
                {"id": "2", "labelsAdded": [{"message": {"id": "b"}, "labelIds": ["STARRED"]}]},
                {"id": "3", "labelsRemoved": [{"message": {"id": "a"}, "labelIds": ["UNREAD"]}]},
                {"id": "4", "messagesAdded": [{"message": {"id": "c"}}]},
                {"id": "5", "messagesDeleted": [{"message": {"id": "c"}}]}
            ]"#,
        )
        .unwrap();

        assert_eq!(history_added(&records), ["a", "c"]);
    }

    #[test]
    fn a_metadata_get_folds_into_a_summary() {
        let message: GmailMessage = serde_json::from_str(
            r#"{
                "id": "18c",
                "labelIds": ["INBOX", "UNREAD"],
                "sizeEstimate": 2048,
                "payload": {"headers": [
                    {"name": "Message-ID", "value": "<m1@example.org>"},
                    {"name": "In-Reply-To", "value": "<m0@example.org>"},
                    {"name": "Subject", "value": "=?UTF-8?Q?Caf=C3=A9?="},
                    {"name": "From", "value": "Alice <alice@example.org>"},
                    {"name": "To", "value": "bob@example.org, carol@example.org"},
                    {"name": "Date", "value": "Mon, 6 Jul 2026 14:00:00 +0200"}
                ]}
            }"#,
        )
        .unwrap();

        let entry = named_entry("18c", &message);
        let Some(PimdirSummary::Mail(summary)) = entry.meta.and_then(|meta| meta.summary) else {
            panic!("expected a mail summary");
        };
        assert_eq!(summary.message_id.as_deref(), Some("m1@example.org"));
        assert_eq!(summary.in_reply_to, ["m0@example.org"]);
        assert_eq!(summary.subject, "Café");
        assert_eq!(summary.from[0].name.as_deref(), Some("Alice"));
        assert_eq!(summary.from[0].address, "alice@example.org");
        assert_eq!(summary.to.len(), 2);
        assert_eq!(summary.date.as_deref(), Some("2026-07-06T12:00:00Z"));
        assert!(entry.flags.is_empty());
        assert_eq!(summary.size, Some(2048));
    }

    /// A message is named off its metadata headers as its body would name it
    /// (pimdir STORAGE Annex A.1, vectors/summaries.json).
    ///
    /// A commented `Message-ID`, a folded `Subject` and a field stated twice
    /// among them.
    #[test]
    fn a_metadata_get_is_keyed_as_the_vectors_state() {
        for vector in &VECTORS {
            let headers: Vec<serde_json::Value> = vector
                .fields()
                .into_iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            let message: GmailMessage = serde_json::from_value(json!({
                "id": "18c",
                "labelIds": ["INBOX"],
                "sizeEstimate": vector.body.len(),
                "payload": { "headers": headers },
            }))
            .unwrap();

            let entry = named_entry("18c", &message);
            vector.assert_named(&entry.meta.unwrap());
        }
    }

    #[test]
    fn only_a_404_counts_as_not_found() {
        let expired = GmailSendError::Api(Box::new(GmailApiError {
            status: 404,
            message: "Requested entity was not found.".into(),
            ..Default::default()
        }));
        assert!(is_not_found(&expired));

        let denied = GmailSendError::Api(Box::new(GmailApiError {
            status: 403,
            message: "no".into(),
            ..Default::default()
        }));
        assert!(!is_not_found(&denied));
        let reset = std::io::Error::other("reset");
        let reset = GmailSendError::Send(HttpSendError::Net(NetError::failed(reset)));
        assert!(!is_not_found(&reset));
    }

    #[test]
    fn checkpoint_decodes_a_history_id() {
        assert_eq!(decode_checkpoint(b"12345").as_deref(), Some("12345"));
        assert_eq!(decode_checkpoint(&[]), None);
        assert_eq!(decode_checkpoint(&[0xff, 0xfe]), None);
    }

    /// A listed message is named by its metadata.
    ///
    /// The `Date` header, never Gmail's `internalDate`, the flags of its
    /// labels, and the attachment mark from the top-level `Content-Type`, both
    /// ways.
    #[test]
    fn a_listed_message_is_named_by_its_metadata() {
        let message: GmailMessage = serde_json::from_str(
            r#"{
                "id": "18c",
                "labelIds": ["INBOX", "STARRED"],
                "internalDate": "1791331200000",
                "sizeEstimate": 4096,
                "payload": {"headers": [
                    {"name": "Message-ID", "value": "<m1@example.org>"},
                    {"name": "Date", "value": "Wed, 1 Jan 2020 10:00:00 +0000"},
                    {"name": "Content-Type", "value": "multipart/mixed; boundary=\"x\""}
                ]}
            }"#,
        )
        .unwrap();

        let entry = named_entry("18c", &message);
        assert!(entry.flags.contains(&Flag::from_iana(IanaFlag::Seen)));
        assert!(entry.flags.contains(&Flag::from_iana(IanaFlag::Flagged)));
        let meta = entry.meta.expect("named in the listing");
        assert_eq!(meta.link_id.as_str(), "m1@example.org");
        assert_eq!(
            meta.sort_key.as_str(),
            "2020-01-01T10:00:00Z",
            "the Date header, not the day Gmail received it"
        );
        let Some(io_pimdir::summary::PimdirSummary::Mail(summary)) = meta.summary else {
            panic!("a mail summary");
        };
        assert_eq!(summary.attachment, Some(true));
        assert_eq!(summary.size, Some(4096));

        let plain: GmailMessage = serde_json::from_str(
            r#"{"id": "18d", "payload": {"headers": [
                {"name": "Content-Type", "value": "text/plain; charset=utf-8"}
            ]}}"#,
        )
        .unwrap();
        let meta = named_entry("18d", &plain).meta.unwrap();
        let Some(io_pimdir::summary::PimdirSummary::Mail(summary)) = meta.summary else {
            panic!("a mail summary");
        };
        assert_eq!(summary.attachment, Some(false));
        assert_eq!(summary.date, None);
    }

    /// The search reaches two days below the scope and never caps a band.
    ///
    /// Epoch seconds are instants, Gmail's own midnights being Pacific;
    /// `before:` reads the arrival, which may lie long after the `Date`.
    #[test]
    fn a_scope_narrows_the_listing_with_a_margin() {
        assert_eq!(scope_query(&PimdirScope::unbounded()), None);
        assert_eq!(
            scope_query(&PimdirScope::since("2026-10-03T00:00:00Z")).as_deref(),
            Some("after:1790812800"),
            "2026-10-01T00:00:00Z"
        );
        let band = PimdirScope {
            since: Some(String::from("2026-10-03T00:00:00Z")),
            until: Some(String::from("2026-10-05T00:00:00Z")),
        };
        assert_eq!(scope_query(&band).as_deref(), Some("after:1790812800"));
        let below = PimdirScope {
            since: None,
            until: Some(String::from("2026-10-05T00:00:00Z")),
        };
        assert_eq!(scope_query(&below), None);
    }

    /// A page token Gmail no longer takes is answered 400.
    #[test]
    fn only_a_400_counts_as_a_refused_page_token() {
        let api = |status| {
            GmailSendError::Api(Box::new(GmailApiError {
                status,
                message: String::from("Invalid pageToken"),
                ..Default::default()
            }))
        };
        assert!(is_bad_request(&api(400)));
        assert!(!is_bad_request(&api(404)));
    }

    fn metadata(id: &str, labels: &[&str]) -> serde_json::Value {
        json!({
            "id": id,
            "labelIds": labels,
            "sizeEstimate": 1000,
            "payload": {"headers": [
                {"name": "Message-ID", "value": format!("<{id}@example.org>")},
                {"name": "Date", "value": "Mon, 6 Jul 2026 14:00:00 +0200"},
            ]}
        })
    }

    fn held<'a>(handles: &'a HashSet<String>) -> Held<'a> {
        Held {
            handles,
            checkpoint: None,
            coverage: None,
        }
    }

    fn message(value: serde_json::Value) -> GmailMessage {
        serde_json::from_value(value).unwrap()
    }

    fn run() -> GmailRun {
        GmailRun::new(GmailSettings::default())
    }

    /// A message under two labels is read once a run.
    ///
    /// The second label's page names it from what the first read, its flags
    /// from its own flag listings (another client read it since).
    #[test]
    fn a_message_under_two_labels_is_read_once() {
        let run = run();
        let shared = HashSet::from([String::from("INBOX"), String::from("Label_1")]);
        let m1 = message(metadata("m1", &["INBOX", "Label_1", "UNREAD"]));
        let m2 = message(metadata("m2", &["INBOX"]));
        keep(&run, &shared, "m1", &m1, true, Instant::now());
        keep(&run, &shared, "m2", &m2, true, Instant::now());
        let none = HashSet::new();

        let page = sort_page([String::from("m1")], &held(&none), &run, None);

        assert!(page.unread.is_empty(), "nothing read again");
        let flags = FlagSets {
            starred: BTreeSet::from([String::from("m1")]),
            ..Default::default()
        };
        let [entry] = &flagged_items(page.bound, page.kept, &flags)[..] else {
            panic!("one member");
        };
        assert!(entry.meta.is_some(), "named");
        assert_eq!(
            entry.flags,
            BTreeSet::from([
                Flag::from_iana(IanaFlag::Seen),
                Flag::from_iana(IanaFlag::Flagged)
            ]),
            "the flags of this listing, not of the first read"
        );
        let page = sort_page([String::from("m2")], &held(&none), &run, None);
        assert_eq!(page.unread, ["m2"], "a message of one label is not kept");
    }

    /// A band round narrowed by `after:` hands every id of the label on its
    /// last page, as a scoped round does (pimdir SYNC §4, §5).
    ///
    /// A narrowed round handing none finds no member absent, so a delete in the
    /// band would go unseen (pimdir vectors 160, 161).
    #[test]
    fn a_band_round_hands_the_label_s_ids_on_its_last_page() {
        let band = PimdirScope {
            since: Some(String::from("2026-01-01T00:00:00Z")),
            until: Some(String::from("2026-10-16T00:00:00Z")),
        };
        let query = scope_query(&floor_of(&band));

        assert!(query.is_some(), "narrowed");
        assert!(enumerates_all(query.as_deref(), None));
        assert!(!enumerates_all(query.as_deref(), Some("t2")), "not yet");
        assert!(
            !enumerates_all(None, None),
            "an unbounded round finds absences"
        );
        let scoped = scope_query(&floor_of(&PimdirScope::since("2026-09-01T00:00:00Z")));
        assert!(
            enumerates_all(scoped.as_deref(), None),
            "a scoped round too"
        );
    }

    /// A delete Gmail refuses for rights is coded `permission-denied`, a
    /// refused request left uncoded; one gone already is deleted.
    #[test]
    fn a_refused_delete_is_coded_by_its_status() {
        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission","errors":[{"reason":"insufficientPermissions"}]}}"#;
        let invalid = r#"{"error":{"code":400,"message":"Invalid id value","errors":[{"reason":"invalidArgument"}]}}"#;
        let cases = [
            (403, denied, Some(ErrorCode::PermissionDenied)),
            (400, invalid, None),
        ];

        for (status, body, code) in cases {
            let deleted = Err::<(), _>(refused(status, body));
            let err = deleted_or_gone("m1", deleted).unwrap_err();

            let failure = Failure::of(&err);
            assert_eq!(failure.code, code, "{status}: {err:#}");
            assert_eq!(failure.error, "Delete message m1 error", "{err:#}");
        }
        deleted_or_gone("m1", Err::<(), _>(refused(404, GONE))).unwrap();
    }

    /// A write Gmail answers with a status naming the request is refused.
    ///
    /// A 400 or a 403 for rights is refused as it stands; a stale base (409,
    /// 412) and a rate limit (a 403 naming one) stay rejected (pimdir SYNC
    /// §4).
    #[test]
    fn a_write_refused_as_it_stands_is_told_by_its_status() {
        let invalid = r#"{"error":{"code":400,"message":"Invalid id value","errors":[{"reason":"invalidArgument"}]}}"#;
        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission","errors":[{"reason":"insufficientPermissions"}]}}"#;
        let conflict =
            r#"{"error":{"code":409,"message":"Conflict","errors":[{"reason":"conflict"}]}}"#;
        let stale = r#"{"error":{"code":412,"message":"Precondition Failed","errors":[{"reason":"conditionNotMet"}]}}"#;
        let daily = r#"{"error":{"code":403,"message":"Daily Limit Exceeded","errors":[{"reason":"dailyLimitExceeded"}]}}"#;
        let cases = [
            (400, invalid, true),
            (403, denied, true),
            (409, conflict, false),
            (412, stale, false),
            (403, daily, false),
        ];

        for (status, body, refuses) in cases {
            let err = deleted_or_gone("m1", Err::<(), _>(refused(status, body))).unwrap_err();

            let reason = refusal(&err);
            assert_eq!(reason.is_some(), refuses, "{status} {body}: {err:#}");
        }
    }

    /// The record of a send that reused a connection, then met `then`
    /// (`Some(0)` the end, `None` a failed read).
    fn sent(then: Option<Option<usize>>) -> Exchange {
        let mut exchange = Exchange::default();
        let mut wrote = false;
        record(&mut exchange, &mut wrote, Asked::Write, Some(512));
        if let Some(filled) = then {
            record(&mut exchange, &mut wrote, Asked::Read, filled);
        }
        exchange
    }

    /// A send written whole, then cut off unanswered, may have been taken:
    /// told unanswered, whatever cut it.
    #[test]
    fn a_send_written_whole_and_not_answered_whole_is_unanswered() {
        let eof = GmailSendError::Send(HttpSendError::Net(NetError::Eof));
        let timed_out = GmailSendError::Send(HttpSendError::Net(NetError::TimedOut));
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let reset = GmailSendError::Send(HttpSendError::Net(NetError::failed(reset)));

        for (err, then) in [
            (eof, Some(Some(0))),
            (reset, Some(None)),
            (timed_out, Some(None)),
        ] {
            let exchange = sent(then);
            assert!(exchange.written, "{exchange:?}");
            assert!(send_unanswered(&err, &exchange), "{err:?}");
        }

        let cut = sent(Some(Some(14)));
        let err = GmailSendError::Send(HttpSendError::Net(NetError::Eof));
        assert!(send_unanswered(&err, &cut), "an answer cut short");
    }

    /// A send whose request could not be written went nowhere; a status
    /// answers a send written whole.
    #[test]
    fn a_send_not_written_whole_is_answered_as_never_sent() {
        let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let broken = GmailSendError::Send(HttpSendError::Net(NetError::failed(broken)));
        assert!(!send_unanswered(&broken, &sent(None)), "no read asked");

        let invalid = r#"{"error":{"code":400,"message":"Recipient address required","errors":[{"reason":"invalidArgument"}]}}"#;
        let answered = refused(400, invalid);
        assert!(!send_unanswered(&answered, &sent(Some(Some(200)))));
    }

    /// A send refused before any request went nowhere, whatever the
    /// exchange before it wrote: the record is forgotten before each send.
    #[test]
    fn a_send_refused_before_any_request_is_answered_as_never_sent() {
        let refused = GmailSendError::InvalidRequest(String::from("header"));

        assert!(!send_unanswered(&refused, &Exchange::default()));
    }

    /// An expired history restarts a round, a head rejected; any other
    /// failure stays one.
    #[test]
    fn an_expired_history_rejects_the_checkpoint() {
        let context = String::from("List history of INBOX error");
        let listed = history_rejected(refused(404, GONE), Listed::CursorRejected, "INBOX", context);
        assert!(matches!(listed, Ok(Listed::CursorRejected)), "{listed:?}");

        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission"}}"#;
        let context = String::from("List history of INBOX error");
        let err = history_rejected(
            refused(403, denied),
            Listed::CursorRejected,
            "INBOX",
            context,
        )
        .unwrap_err();
        assert_eq!(format!("{err}"), "List history of INBOX error");
    }

    /// A delta head lists what changed in the label since the round's history
    /// id, as a delta does.
    ///
    /// An arrival named by its metadata, a deletion stated at once, and the
    /// history id Gmail holds now.
    #[test]
    fn a_head_lists_the_label_since_the_round_began() {
        let run = run();
        let m1 = HashSet::from([String::from("m1")]);
        let changed = vec![String::from("m9")];
        let deleted = vec![String::from("m1")];

        let mut fold = fold_changes("INBOX", changed, deleted, &held(&m1), &run, Instant::now());
        assert_eq!(fold.metadata, ["m9"], "an arrival unbound, read whole");
        assert!(fold.labels_only.is_empty());
        let m9 = message(metadata("m9", &["INBOX", "UNREAD"]));
        fold.read("INBOX", String::from("m9"), false, Some(&m9));
        let head = Enumeration::delta(fold.items, fold.vanished, b"120".to_vec());

        let ids: Vec<&str> = head.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["m9"]);
        assert!(head.items[0].meta.is_some(), "named by its metadata");
        assert_eq!(head.vanished, ["m1"]);
        assert_eq!(head.checkpoint.as_deref(), Some(&b"120"[..]));
        assert!(!head.complete, "a head is no round page");
        assert!(head.cursor.is_none(), "and moves no cursor");
    }

    /// A head from a history id Gmail no longer holds is rejected, so the
    /// round restarts; Gmail lists no band head.
    #[test]
    fn an_expired_history_rejects_the_head() {
        let head = |from: &str| PimdirHead::Delta(PimdirCheckpoint(from.as_bytes().to_vec()));
        let start = head_start("INBOX", &head("100"));
        assert_eq!(start, HeadStart::From(String::from("100")));

        let context = String::from("List the head of INBOX error");
        let listed = history_rejected(refused(404, GONE), Listed::HeadRejected, "INBOX", context);
        assert!(matches!(listed, Ok(Listed::HeadRejected)), "{listed:?}");

        let start = head_start("INBOX", &head(""));
        assert_eq!(start, HeadStart::Rejected, "no history id");

        let band = PimdirHead::Band {
            since: String::from("2026-10-13T00:00:00Z"),
        };
        assert_eq!(head_start("INBOX", &band), HeadStart::NoHead);
    }

    /// A page after a head never lists a member as it stood before the head.
    ///
    /// What it touched is read again unless read since (m3, read again by
    /// it), its labels deciding; m1 and m4, off the label but still in the
    /// page token's list, are left out.
    #[test]
    fn a_page_after_a_head_reads_what_it_touched_anew() {
        let run = run();
        let held_ids = HashSet::from([String::from("m1"), String::from("m2")]);
        let before = Instant::now();
        let at = before + Duration::from_millis(1);
        let m3 = message(metadata("m3", &["INBOX", "Label_1"]));
        run.keep(&m3, true, before);
        let touched = ["m1", "m3", "m4"].map(String::from);
        let head = Headed {
            at,
            touched: HashSet::from(touched),
        };

        let page = sort_page(
            ["m1", "m2", "m3", "m4"].map(String::from),
            &held(&held_ids),
            &run,
            Some(&head),
        );
        assert_eq!(page.bound, ["m2"]);
        assert_eq!(page.labels_only, ["m1"]);
        assert_eq!(page.unread, ["m3", "m4"], "m3's read predates the head");

        run.keep(&m3, true, at + Duration::from_millis(1));
        let page = sort_page(
            ["m3"].map(String::from),
            &held(&held_ids),
            &run,
            Some(&head),
        );
        let [(id, bound, read)] = &page.fresh[..] else {
            panic!("m3 read since the head: {page:?}");
        };
        assert_eq!((id.as_str(), *bound), ("m3", false));

        let mut items = Vec::new();
        let mut left = Vec::new();
        settle("INBOX", id.clone(), false, read, &mut items, &mut left);
        let m1 = message(json!({ "id": "m1", "labelIds": ["STARRED"] }));
        settle(
            "INBOX",
            String::from("m1"),
            true,
            &m1,
            &mut items,
            &mut left,
        );
        let m4 = message(metadata("m4", &["Label_1"]));
        settle(
            "INBOX",
            String::from("m4"),
            false,
            &m4,
            &mut items,
            &mut left,
        );
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["m3"], "as the head read it");
        assert_eq!(left, ["m1", "m4"]);
    }

    /// The flag sets a page read before the label's head are read again
    /// by the next page.
    #[test]
    fn flag_sets_read_before_a_head_are_read_again() {
        let key = (String::from("INBOX"), None);
        let read = Instant::now();
        let head = read + Duration::from_millis(1);

        assert!(flag_sets_fresh(&key, read, &key, None));
        assert!(flag_sets_fresh(&key, head, &key, Some(head)));
        assert!(
            !flag_sets_fresh(&key, read, &key, Some(head)),
            "read before the head"
        );
        let other = (String::from("Label_1"), None);
        assert!(!flag_sets_fresh(&key, head, &other, None), "another label");
        let narrowed = (String::from("INBOX"), Some(String::from("after:1")));
        assert!(
            !flag_sets_fresh(&key, head, &narrowed, None),
            "another query"
        );
    }

    /// Body reads take their sizes from the run's reads, else the store's
    /// records; the rest is asked first, a size of 0 recorded as none.
    #[test]
    fn bodies_come_by_batches_sized_by_what_the_run_read() {
        let run = run();
        run.keep_size("m1", 100);
        run.keep_size("m2", 300);
        let stored = |id: &str| match id {
            "m1" | "m2" => Some(999),
            "m3" => Some(200),
            "m4" => Some(0),
            _ => None,
        };

        let (sizes, unknown) = plan_sizes(&["m1", "m2", "m3", "m4", "m5"], &run, &stored);

        let sizes: BTreeMap<String, u64> = sizes.into_iter().collect();
        let known = [("m1", 100), ("m2", 300), ("m3", 200)];
        let known = known.map(|(id, size)| (String::from(id), size));
        assert_eq!(
            sizes,
            BTreeMap::from(known),
            "the run first, then the store"
        );
        assert_eq!(unknown, ["m4", "m5"]);
    }

    /// A resumed hydration plans its batches by the sizes the store
    /// records: no minimal read asks for them first.
    #[test]
    fn the_sizes_the_store_records_spare_a_minimal_read() {
        let stored = |id: &str| match id {
            "m1" => Some(100),
            "m2" => Some(200),
            _ => None,
        };

        let (sizes, unknown) = plan_sizes(&["m1", "m2"], &run(), &stored);

        assert_eq!(sizes.len(), 2);
        assert!(unknown.is_empty(), "no minimal read");
    }

    /// A size the store records past what a batch holds is planned as recorded,
    /// so its message is read alone ([`batch::ALONE_BYTES`]), not asking Gmail.
    #[test]
    fn a_large_size_the_store_records_reads_its_message_alone() {
        let stored = |id: &str| match id {
            "big" => Some(batch::ALONE_BYTES + 1),
            _ => Some(10),
        };

        let (sizes, unknown) = plan_sizes(&["big", "small"], &run(), &stored);

        assert_eq!(sizes["big"], batch::ALONE_BYTES + 1);
        assert!(unknown.is_empty());
    }

    /// A batched read refused past the waits is coded `rate-limited`: a source
    /// given up already, or a wait over the longest, giving it up until then.
    #[test]
    fn a_batched_read_refused_past_the_waits_is_coded() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let wait = Duration::from_secs(90);

        assert_eq!(pause_verdict(None, true, wait, now), Pause::Sleep);
        assert!(Pause::Sleep.refusal().is_none());
        let until = now + Duration::from_secs(600);
        let blocked = pause_verdict(Some(until), true, wait, now);
        assert_eq!(blocked, Pause::Blocked(until));
        let given_up = pause_verdict(None, false, wait, now);
        assert_eq!(given_up, Pause::GiveUp(now + wait));

        for pause in [blocked, given_up] {
            let err = anyhow::Error::from(pause.refusal().unwrap());
            assert_eq!(
                Failure::of(&err).code,
                Some(ErrorCode::RateLimited),
                "{err:#}"
            );
        }
    }

    /// A message read alone and answered 404 is gone, not an error.
    #[test]
    fn a_message_gone_alone_is_gone() {
        let err = raw_read_error("m9", refused(404, GONE));
        assert!(Gone::is(&err), "{err:#}");

        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission"}}"#;
        let err = raw_read_error("m9", refused(403, denied));
        assert!(!Gone::is(&err), "another refusal is no gone: {err:#}");
    }

    /// A push removing `\Flagged` from a message listed seen and flagged names
    /// only `STARRED` (pimdir SYNC §4).
    ///
    /// Another client marking it unread or important after the listing keeps it
    /// so.
    #[test]
    fn a_flag_push_names_only_the_labels_it_changes() {
        let flagged = Flag::from_iana(IanaFlag::Flagged);
        let seen = Flag::from_iana(IanaFlag::Seen);

        assert_eq!(
            flag_patch(&[], slice::from_ref(&flagged)),
            (vec![], vec![String::from(STARRED)])
        );
        let (add, remove) = flag_patch(&[seen], &[flagged]);
        assert!(add.is_empty(), "{add:?}");
        assert_eq!(remove, [UNREAD, STARRED].map(String::from));
    }

    /// A label change on a message gone already has nothing left to do.
    ///
    /// A batch modify answered 404 is done again one by one, each message
    /// answered under its own id, the one gone left out; any other refusal
    /// fails it.
    #[test]
    fn a_write_on_a_message_gone_converges() {
        let auth = SecretString::from("Bearer token");
        let add = [String::from("Label_1")];
        let remove = [String::from("INBOX")];

        let one = [String::from("m1")];
        let modified = gmail_modify(IO, &auth, "me", &one, &add, &remove);
        let (modified, asked) = script(modified, vec![response(404, GONE)]);
        assert!(modified.unwrap().is_empty(), "gone, nothing left to do");
        assert_eq!(asked, ["POST /gmail/v1/users/me/messages/m1/modify"]);

        let ids = ["m2", "m3"].map(String::from);
        let modified = gmail_modify(IO, &auth, "me", &ids, &add, &remove);
        let landed = r#"{"id":"m2","labelIds":["Label_1"]}"#;
        let replies = vec![
            response(404, GONE),
            response(200, landed),
            response(404, GONE),
        ];
        let (modified, asked) = script(modified, replies);
        assert_eq!(
            moved_pairs(modified.unwrap()),
            [(String::from("m2"), String::from("m2"))]
        );
        assert_eq!(
            asked,
            [
                "POST /gmail/v1/users/me/messages/batchModify",
                "POST /gmail/v1/users/me/messages/m2/modify",
                "POST /gmail/v1/users/me/messages/m3/modify",
            ]
        );

        let modified = gmail_modify(IO, &auth, "me", &ids, &add, &remove);
        let (modified, asked) = script(modified, vec![response(204, "")]);
        assert_eq!(modified.unwrap(), ids, "a batch landed modifies all");
        assert_eq!(asked.len(), 1);

        let denied = r#"{"error":{"code":403,"message":"Insufficient Permission"}}"#;
        let modified = gmail_modify(IO, &auth, "me", &ids, &add, &remove);
        let (modified, asked) = script(modified, vec![response(403, denied)]);
        assert!(modified.is_err(), "any other refusal fails");
        assert_eq!(asked.len(), 1, "and is not tried one by one");
    }

    /// A 404 leaves a message's change done and a batch's to do one by one;
    /// any other refusal fails either.
    #[test]
    fn a_modify_answered_gone_falls_back_by_what_it_changed() {
        let gone = refused(404, GONE);
        let denied = refused(
            403,
            r#"{"error":{"code":403,"message":"Insufficient Permission"}}"#,
        );

        assert_eq!(modify_fallback(&gone, false), ModifyFallback::Gone);
        assert_eq!(modify_fallback(&gone, true), ModifyFallback::OneByOne);
        assert_eq!(modify_fallback(&denied, false), ModifyFallback::Fail);
        assert_eq!(modify_fallback(&denied, true), ModifyFallback::Fail);
    }

    /// A history naming nothing leaves every label quiet, at the history id the
    /// mailbox stands at.
    ///
    /// A star on Work's message keeps Work listed and the inbox, which neither
    /// labels nor binds it, quiet.
    #[test]
    fn quiet_labels_are_those_their_history_names_nothing_for() {
        let (inbox, work, at) = (
            String::from("gmail/INBOX"),
            String::from("gmail/Work"),
            String::from("500"),
        );
        let labels = [
            (&inbox, String::from("INBOX"), &at),
            (&work, String::from("Label_1"), &at),
        ];
        let bound = |collection: &str, _: &[String]| -> Result<HashSet<String>> {
            Ok(match collection == "gmail/Work" {
                true => HashSet::from([String::from("m2")]),
                false => HashSet::from([String::from("m1")]),
            })
        };

        let empty = History::new("500", Instant::now(), &[], String::from("520"));
        let quiet = quiet_of(&empty, &labels, bound).unwrap();
        let both = [
            (inbox.clone(), String::from("520")),
            (work.clone(), String::from("520")),
        ];
        assert_eq!(quiet, both);

        let records: Vec<GmailHistory> = serde_json::from_value(json!([{
            "id": "510",
            "labelsAdded": [{
                "message": { "id": "m2", "labelIds": ["Label_1", "STARRED"] },
                "labelIds": ["STARRED"]
            }]
        }]))
        .unwrap();
        let starred = History::new("500", Instant::now(), &records, String::from("520"));
        let quiet = quiet_of(&starred, &labels, bound).unwrap();
        assert_eq!(quiet, [(inbox, String::from("520"))]);
    }

    /// Gmail refuses `DRAFT` and `SENT` in any label change (`Invalid label`,
    /// 400, checked live on 2026-11-17).
    ///
    /// A delete from either trashes the message, naming `TRASH` alone; a move
    /// into or out of either but to the trash is refused before any request.
    #[test]
    fn drafts_and_sent_are_left_for_the_trash_alone() {
        assert_eq!(delete_action("DRAFT"), DeleteAction::Trash);
        assert_eq!(delete_action("SENT"), DeleteAction::Trash);
        assert_eq!(delete_action("TRASH"), DeleteAction::Delete);
        assert_eq!(delete_action("Label_1"), DeleteAction::Remove);

        let trashed = label_move("DRAFT", "TRASH").unwrap();
        assert_eq!(trashed, Some((vec![String::from(TRASH)], vec![])));
        let moved = label_move("INBOX", "Label_1").unwrap();
        let moved_labels = (vec![String::from("Label_1")], vec![String::from("INBOX")]);
        assert_eq!(moved, Some(moved_labels));
        assert_eq!(label_move("INBOX", "INBOX").unwrap(), None);

        for (from, to) in [("INBOX", "SENT"), ("SENT", "INBOX"), ("DRAFT", "INBOX")] {
            let err = label_move(from, to).unwrap_err();
            let failure = Failure::of(&err);
            assert_eq!(
                failure.code,
                Some(ErrorCode::Unsupported),
                "{from} to {to}: {err:#}"
            );
        }
    }
}
