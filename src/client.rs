//! # Client seam
//!
//! The dispatching sync client and its per-side construction: [`Client`]
//! is a thin enum over the compiled-in backends, exposing the narrow
//! surface the sync engine needs and forwarding to each adapter.
//!
//! The seam is kind-neutral, speaking collections and items rather than
//! mailboxes and messages, which is what lets one DAV adapter serve
//! contacts and calendar alike; each adapter keeps its protocol vocabulary
//! behind it. [`Client::media_type`] reports which kind a backend syncs.
//!
//! The enumeration cursor is opaque here: each backend encodes its own
//! incremental-sync state into the checkpoint bytes the engine stores, and
//! member handles are strings (an IMAP UID in decimal, a Graph message id,
//! a DAV href, a Gmail message id). JMAP configs parse but do not open yet.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io::{Read, Write},
};

use anyhow::{Result, bail};
use io_pimdir::{
    collection::PimdirScope,
    remote::{PimdirEnumerate, PimdirHeads},
    summary::PimdirDerivation,
};

#[cfg(any(feature = "carddav", feature = "caldav"))]
use crate::dav::client::DavClient;
#[cfg(feature = "gcal")]
use crate::gcal::client::GcalClient;
#[cfg(feature = "gmail")]
use crate::gmail::client::GmailClient;
#[cfg(feature = "gpeople")]
use crate::gpeople::client::GpeopleClient;
#[cfg(feature = "imap")]
use crate::imap::client::ImapClient;
#[cfg(feature = "msgraph")]
use crate::msgraph::client::{GraphClient, GraphKind};
use crate::{
    account::{SourceAccount, SourceAccountBackend},
    collection::Collection,
    flag::Flag,
    kind::LinkId,
    sync::invitation::Refusal,
};

/// Whether a listing can count members excluded by Neverest's local `Date` check.
///
/// A provider-side filter on `Date` may already have hidden members before the
/// connector returns its page. In that case the number excluded locally is
/// necessarily incomplete and must be reported as not countable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutOfScopeCountability {
    /// The connector's listing is broad enough to count locally excluded items.
    #[default]
    Countable,
    /// The provider filtered by `Date` before returning the listing.
    NotCountable,
}

/// One page of a backend-neutral enumeration (pimdir SYNC §4).
///
/// `complete` tells a round's page (absence across its pages means removed
/// in scope) from a delta's (`vanished` names the removals). Every entry
/// carries what names it, unless the store holds it or its body names it.
#[derive(Debug, Default)]
pub struct Enumeration {
    /// The members the page answered with, in the server's own order.
    pub items: Vec<EnumEntry>,
    /// The handles the backend states removed, applied whatever the scope.
    pub vanished: Vec<String>,
    /// Whether the page belongs to a round rather than a delta.
    pub complete: bool,
    /// The resume cursor, on every page of a round but the last.
    pub cursor: Option<Vec<u8>>,
    /// The next sync's checkpoint, in the backend's own encoding.
    ///
    /// On the page the backend gives it: a delta's, a round's first (IMAP
    /// `HIGHESTMODSEQ`, Gmail's `historyId`) or its last (a Graph delta link).
    pub checkpoint: Option<Vec<u8>>,
    /// The octets of meta the page carried (headers, summaries), for the
    /// source's download count.
    pub bytes: u64,
    /// Whether a date filter narrowed the round's listing, on its every page.
    ///
    /// IMAP `SENTSINCE`, Gmail `after:`, Graph `sentDateTime` miss undated
    /// and misdated members, so the round finds absent only what its
    /// enumeration lacks (pimdir SYNC §4, §5).
    pub narrowed: bool,
    /// Handles the connector itself excluded after applying the local `Date` check.
    ///
    /// These are reported by the common sync layer without exposing them as
    /// in-scope items. A provider-side date filter may still make the full
    /// count unknowable; see `out_of_scope_countability`.
    pub out_of_scope: Vec<String>,
    /// Whether members dropped by the local `Date` check can be counted exactly.
    ///
    /// Gmail's `after:` and Graph/IMAP arrival heads are countable; IMAP
    /// `SENTSINCE` and Graph `sentDateTime` band rounds are not.
    pub out_of_scope_countability: OutOfScopeCountability,
    /// Every handle the collection holds, read unnarrowed, on the last page
    /// of a narrowed round, a band's included.
    ///
    /// The round finds absent whatever in its scope it lacks, and nothing
    /// when none is handed (pimdir SYNC §4, §5).
    pub enumerated: Option<Vec<String>>,
    /// Whether the server cut the listing short, so the members past the
    /// cut were never seen.
    pub truncated: bool,
    /// The members the server listed with an error (a DAV 403 or 5xx row),
    /// each its handle and status: neither present nor removed.
    pub errored: Vec<(String, Option<u16>)>,
}

/// The scope a connector filtering on another date than `Date` (Gmail,
/// Graph) lists under: `scope`'s floor alone, never a ceiling (SYNC §5).
///
/// A message is dated before its submission and arrival, often long before,
/// never long after: a ceiling on those dates misses a member its `Date`
/// puts below it, which the narrowed round finds absent on a live server.
#[cfg(any(feature = "gmail", feature = "msgraph"))]
pub fn floor_of(scope: &PimdirScope) -> PimdirScope {
    PimdirScope {
        since: scope.since.clone(),
        until: None,
    }
}

#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
impl Enumeration {
    /// A round of one page: every member, and the checkpoint.
    pub fn round(items: Vec<EnumEntry>, checkpoint: Vec<u8>) -> Self {
        Self {
            items,
            complete: true,
            checkpoint: Some(checkpoint),
            ..Default::default()
        }
    }

    /// A delta: what changed, what was removed, and the next checkpoint.
    pub fn delta(items: Vec<EnumEntry>, vanished: Vec<String>, checkpoint: Vec<u8>) -> Self {
        Self {
            items,
            vanished,
            checkpoint: Some(checkpoint),
            ..Default::default()
        }
    }
}

/// What a backend answered an enumeration with.
#[derive(Debug)]
#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
pub enum Listed {
    /// One page of the listing asked for.
    Page(Enumeration),
    /// The backend refused the resume cursor or the checkpoint.
    ///
    /// An expired Graph link, a Gmail page token: the engine restarts the
    /// round, or opens one where a delta's checkpoint was refused.
    CursorRejected,
    /// The connector lists no head of the kind asked for (pimdir SYNC §5):
    /// the engine resumes the round.
    NoHead,
    /// The source refused the head's position: the engine restarts the
    /// round over the run's scope (an expired Gmail history id).
    HeadRejected,
    /// The source renumbered every member since the store bound them.
    ///
    /// An IMAP `UIDVALIDITY` bump: the enumeration fails and the collection
    /// is rekeyed before it is listed again (pimdir SYNC §4, §8).
    Rekey,
}

/// What the store already binds of a collection, which a mail listing reads
/// no meta for: a message, immutable, bound once is never named again.
#[derive(Clone, Copy)]
#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
pub struct Held<'a> {
    /// The handles this source binds in the collection.
    pub handles: &'a HashSet<String>,
    /// The checkpoint the store holds.
    ///
    /// It tells a backend whose handles can be reassigned (an IMAP
    /// `UIDVALIDITY`) whether they still name what they named.
    pub checkpoint: Option<&'a [u8]>,
    /// The scope of the source's last closed round.
    ///
    /// It tells a Graph mail source whether a delta link stored before it
    /// tagged its links was made under a `$filter`.
    pub coverage: Option<&'a PimdirScope>,
}

#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
impl Held<'_> {
    /// Whether the store binds `handle`.
    pub fn holds(&self, handle: &str) -> bool {
        self.handles.contains(handle)
    }
}

/// One enumerated member: its handle, current flags and what names it.
///
/// A backend with no flag concept reports an empty set, which the engine
/// reads as known-empty and never as unknown.
#[derive(Debug)]
pub struct EnumEntry {
    /// The member's handle on its own backend: an IMAP UID, a DAV href.
    pub id: String,
    /// The flags the backend currently reports on it.
    pub flags: BTreeSet<Flag>,
    /// The current content revision (a DAV ETag), on a mutable-content
    /// backend.
    ///
    /// `None` where content is immutable (IMAP, Graph), which io-pimdir's
    /// merge reads as unchanged, never as unknown.
    pub revision: Option<String>,
    /// The identity hint, summary and sort key the listing read.
    ///
    /// `None` for a member the store already binds, or one of a kind whose
    /// body is what names it (pimdir STORAGE Annex A).
    pub meta: Option<PimdirDerivation>,
}

#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
impl EnumEntry {
    /// A member named by its body, or one the store already binds.
    pub fn bare(id: String, flags: BTreeSet<Flag>, revision: Option<String>) -> Self {
        Self {
            id,
            flags,
            revision,
            meta: None,
        }
    }
}

/// What a backend assigned to an item it just wrote.
#[derive(Debug)]
pub struct WrittenItem {
    /// The server-assigned handle (an IMAP UID, a DAV href).
    pub id: String,
    /// The revision the remote now holds, `None` on immutable content.
    pub revision: Option<String>,
}

/// What a collection rename left on the server (pimdir Annex B.2
/// `collection-rename`).
#[derive(Clone, Debug)]
pub struct Renamed {
    /// The collection's id after the rename: a new one where the backend
    /// keys a collection by its name (IMAP, Gmail), the same on DAV.
    pub id: String,
    /// What its next listing names it.
    pub name: String,
    /// The separator nesting a collection under it, by which the ones under
    /// it took a new id too; `None` on a flat namespace.
    pub delimiter: Option<char>,
}

/// An item a read found gone from the server: deleted, or moved out of
/// its collection, since it was listed.
///
/// A body fetch answering it is owed nothing more: the store keeps the
/// member until the next listing of its collection takes it away (pimdir
/// SYNC §5), and nothing asks for its body again in the run.
#[derive(Debug)]
pub struct Gone(pub String);

impl Gone {
    /// Whether `err` says the item it read is gone, wherever in the chain.
    pub fn is(err: &anyhow::Error) -> bool {
        err.downcast_ref::<Gone>().is_some()
    }
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is gone from the server", self.0)
    }
}

impl std::error::Error for Gone {}

/// The size the store records for a body about to be fetched, if any.
///
/// What a backend reading by size (Gmail, Graph) plans its batches with,
/// rather than asking the server first.
pub type StoredSize<'a> = &'a (dyn Fn(&str) -> Option<u64> + Sync);

/// A live sync client: exactly one compiled-in backend per side.
pub enum Client {
    #[cfg(feature = "imap")]
    Imap(Box<ImapClient>),
    #[cfg(any(feature = "carddav", feature = "caldav"))]
    Dav(Box<DavClient>),
    #[cfg(feature = "msgraph")]
    Msgraph(Box<GraphClient>),
    #[cfg(feature = "gpeople")]
    Gpeople(Box<GpeopleClient>),
    #[cfg(feature = "gcal")]
    Gcal(Box<GcalClient>),
    #[cfg(feature = "gmail")]
    Gmail(Box<GmailClient>),
    /// Keeps the type inhabited when no backend is compiled in.
    ///
    /// Never constructed: [`open`] refuses every side first, so such a
    /// build fails when it opens a side, not when it builds.
    #[cfg(not(any(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )))]
    #[allow(dead_code)]
    Unavailable,
}

/// The error every method reports in a build with no backend at all.
#[cfg(not(any(
    feature = "imap",
    feature = "msgraph",
    feature = "carddav",
    feature = "caldav",
    feature = "gpeople",
    feature = "gcal",
    feature = "gmail"
)))]
const NO_BACKEND: &str =
    "No sync backend is compiled in (rebuild with a backend cargo feature such as `imap`)";

#[cfg_attr(
    not(all(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(unused_variables)
)]
impl Client {
    /// Lists every selectable collection, counted when `with_counts`.
    pub fn list_collections(&mut self, with_counts: bool) -> Result<Vec<Collection>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.list_mailboxes(with_counts),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.list_collections(with_counts),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.list_collections(with_counts),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.list_collections(),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.list_collections(),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.list_collections(with_counts),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// The role each collection states on the server (`inbox`, `sent`,
    /// `drafts`, `trash`, `junk`, `all`, `archive`), by collection id.
    ///
    /// What `check` prints; a sync reads [`Collection::role`] and
    /// [`Client::lookup_roles`] instead. Backends without mail roles (DAV,
    /// Google Calendar and People) answer none.
    pub fn collection_roles(&mut self) -> Result<BTreeMap<String, String>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.mailbox_roles(),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.mailbox_roles(),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.mailbox_roles(),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
            #[allow(unreachable_patterns)]
            _ => Ok(BTreeMap::new()),
        }
    }

    /// The id of the collection a new item goes to when none is named.
    ///
    /// Google's primary calendar, Graph's default folders, the one People
    /// address book, the CalDAV scheduling inbox's (RFC 6638). A check-only
    /// probe, never stored; mail (folders have roles) and CardDAV say none.
    pub fn default_collection(&mut self) -> Result<Option<String>> {
        match self {
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.default_collection(),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.default_collection(),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => Ok(c.default_collection()),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.default_collection(),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
            #[allow(unreachable_patterns)]
            _ => Ok(None),
        }
    }

    /// The roles a listing does not carry, by collection id, `None` when it
    /// carries them all ([`Collection::role`]).
    ///
    /// They cost requests (a lookup per Graph well-known folder, two CalDAV
    /// `PROPFIND`s), so a sync asks only when the source's collection set
    /// moved, and keeps the answer in the store's sidecar.
    pub fn lookup_roles(&mut self) -> Result<Option<BTreeMap<String, String>>> {
        match self {
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) if c.kind() == GraphKind::Mail => c.mailbox_roles().map(Some),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => Ok(Some(
                c.default_collection()?
                    .map(|id| (id, String::from("default")))
                    .into_iter()
                    .collect(),
            )),
            #[allow(unreachable_patterns)]
            _ => Ok(None),
        }
    }

    /// Creates a collection. Pull-only on Graph (rejected).
    pub fn create_collection(&mut self, collection: &str) -> Result<()> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.create_mailbox(collection),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(_) => bail!("Graph mailboxes are pull-only (create not supported)"),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.create_collection(collection),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(_) => {
                bail!("Google address books and calendars are pull-only (create not supported)")
            }
            #[cfg(feature = "gcal")]
            Client::Gcal(_) => {
                bail!("Google address books and calendars are pull-only (create not supported)")
            }
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.create_collection(collection),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Creates the collection `name` under `parent` (the top level when
    /// `None`) and answers its id (pimdir Annex B.2 `collection-create`).
    ///
    /// One the server already lists there is success. IMAP and Gmail nest by
    /// the hierarchy delimiter, DAV keys a flat one by a segment of `name`;
    /// Graph and Google create none. An impossible request is a [`Refusal`].
    pub fn create_named_collection(&mut self, parent: Option<&str>, name: &str) -> Result<String> {
        let refused = |why: String| Err(anyhow::Error::new(Refusal(why)));

        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => {
                let id = match parent {
                    Some(parent) => c.child_mailbox(parent, name)?,
                    None => name.to_owned(),
                };
                let listed = c.list_mailboxes(false)?;
                if !listed.iter().any(|collection| collection.id == id) {
                    c.create_mailbox(&id)?;
                }
                Ok(id)
            }
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.create_child_label(parent, name),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => {
                if let Some(parent) = parent {
                    return refused(format!(
                        "DAV collections do not nest, {name} cannot go under {parent}"
                    ));
                }
                let listed = c.list_collections(false)?;
                if let Some(found) = listed
                    .iter()
                    .find(|collection| collection.name == name || collection.id == name)
                {
                    return Ok(found.id.clone());
                }
                let id = free_segment(name, &listed);
                c.create_collection_named(&id, name)?;
                Ok(id)
            }
            #[allow(unreachable_patterns)]
            _ => refused(format!(
                "This source creates no collection, so {name} cannot be created"
            )),
        }
    }

    /// Renames the collection `collection` to `name` under the parent it has
    /// (pimdir Annex B.2 `collection-rename`).
    ///
    /// At least once: already so named, or gone where `name` stands, is
    /// success; a taken sibling name, a fixed collection (`INBOX`, a Gmail
    /// system label) or a plain gone one is a [`Refusal`].
    pub fn rename_named_collection(&mut self, collection: &str, name: &str) -> Result<Renamed> {
        let refused = |why: String| Err(anyhow::Error::new(Refusal(why)));

        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.rename_named_mailbox(collection, name),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.rename_label(collection, name),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => {
                if name.trim().is_empty() {
                    return refused(format!("A collection name is not blank: {name:?}"));
                }
                let listed = c.list_collections(false)?;
                let Some(found) = listed.iter().find(|listed| listed.id == collection) else {
                    return refused(format!("No collection {collection} to rename"));
                };
                if found.name != name {
                    if listed
                        .iter()
                        .any(|other| other.id != collection && other.name == name)
                    {
                        return refused(format!("A collection is already named {name}"));
                    }
                    c.rename_collection(collection, name)?;
                }
                Ok(Renamed {
                    id: collection.to_owned(),
                    name: name.to_owned(),
                    delimiter: None,
                })
            }
            #[allow(unreachable_patterns)]
            _ => refused(format!(
                "This source renames no collection, so {collection} cannot be renamed"
            )),
        }
    }

    /// Deletes the collection `collection` with the items it holds, and
    /// never another (pimdir Annex B.2 `collection-delete`).
    ///
    /// At least once: one already gone is success. One with a child on the
    /// server, or fixed (an IMAP `INBOX`, a Gmail system label), is a
    /// [`Refusal`], deleting nothing. Graph and Google delete none.
    pub fn delete_named_collection(&mut self, collection: &str) -> Result<()> {
        let refused = |why: String| Err(anyhow::Error::new(Refusal(why)));

        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.delete_named_mailbox(collection),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.delete_label(collection),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => {
                let listed = c.list_collections(false)?;
                if listed.iter().any(|listed| listed.id == collection) {
                    c.delete_collection(collection)?;
                }
                Ok(())
            }
            #[allow(unreachable_patterns)]
            _ => refused(format!(
                "This source deletes no collection, so {collection} cannot be deleted"
            )),
        }
    }

    /// Deletes a collection. Pull-only on Graph (rejected).
    pub fn delete_collection(&mut self, collection: &str) -> Result<()> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.delete_mailbox(collection),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(_) => bail!("Graph mailboxes are pull-only (delete not supported)"),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.delete_collection(collection),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(_) => {
                bail!("Google address books and calendars are pull-only (delete not supported)")
            }
            #[cfg(feature = "gcal")]
            Client::Gcal(_) => {
                bail!("Google address books and calendars are pull-only (delete not supported)")
            }
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.delete_collection(collection),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Lists one page of a collection (pimdir SYNC §4): a delta from the
    /// checkpoint `request` holds, or a round over its scope.
    ///
    /// `held` is what the store binds, which a mail listing names from the
    /// store rather than reading its meta again. A kind its body names (DAV,
    /// Google, Graph contacts and events) answers bare entries.
    pub fn enumerate(
        &mut self,
        collection: &str,
        request: &PimdirEnumerate,
        held: Held<'_>,
    ) -> Result<Listed> {
        let checkpoint = request
            .checkpoint()
            .map(|checkpoint| checkpoint.0.as_slice());

        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.enumerate(collection, request, held),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.enumerate(collection, request, held),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.enumerate(collection, checkpoint).map(Listed::Page),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.enumerate(collection, checkpoint).map(Listed::Page),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.enumerate(collection, checkpoint).map(Listed::Page),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.enumerate(collection, request, held),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// The heads the connector lists while a round is open (pimdir SYNC §4).
    ///
    /// Gmail: delta, from its history. Graph mail: band, its delta link only
    /// on a round's last page. IMAP: band, and delta where the server offers
    /// QRESYNC (CONDSTORE alone states no removal).
    pub fn heads(&self) -> PimdirHeads {
        match self {
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => PimdirHeads::DELTA,
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) if c.kind() == GraphKind::Mail => PimdirHeads::BAND,
            #[cfg(feature = "imap")]
            Client::Imap(c) if c.supports_qresync() => PimdirHeads::BOTH,
            #[cfg(feature = "imap")]
            Client::Imap(_) => PimdirHeads::BAND,
            #[allow(unreachable_patterns)]
            _ => PimdirHeads::NONE,
        }
    }

    /// Whether this backend's checkpoint is bound to the scope it was made
    /// under (pimdir SYNC §4).
    ///
    /// IMAP's modseq, Gmail's history and Graph mail's delta link cover the
    /// whole folder, so they are not, and widen a scope by listing only the
    /// band their coverage lacks.
    pub fn scope_bound(&self) -> bool {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(_) => false,
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => false,
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.kind() != GraphKind::Mail,
            #[allow(unreachable_patterns)]
            _ => true,
        }
    }

    /// Whether one handle names one item across every collection of the
    /// source, as a Gmail message id under each of its labels.
    ///
    /// Its body is then read once, whichever collection asks.
    pub fn global_handles(&self) -> bool {
        match self {
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => true,
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    /// Whether [`quiet_collections`](Self::quiet_collections) answers.
    ///
    /// Gmail states its changes by its history, DAV by the sync token its
    /// listing states, both before any collection is listed.
    pub fn names_quiet_collections(&self) -> bool {
        match self {
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => true,
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(_) => true,
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    /// The collections of `settled`, by name and checkpoint, the source
    /// states no change for since, with the checkpoint each stands at.
    ///
    /// `held` answers which of the handles named a collection binds. Any
    /// other source answers none.
    pub fn quiet_collections(
        &mut self,
        settled: &[(String, String)],
        held: impl FnMut(&str, &[String]) -> Result<HashSet<String>>,
    ) -> Result<Vec<(String, String)>> {
        match self {
            #[cfg(feature = "gmail")]
            Client::Gmail(client) => client.quiet_labels(settled, held),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(client) => Ok(client.quiet_collections(settled)),
            #[allow(unreachable_patterns)]
            _ => {
                let _ = (settled, held);
                Ok(Vec::new())
            }
        }
    }

    /// The floor an open Graph series `id` of `collection` was read from
    /// this run, its exceptions before it unread.
    #[cfg(feature = "msgraph")]
    pub fn clip(&self, collection: &str, id: &str) -> Option<String> {
        match self {
            Client::Msgraph(client) => client.clips.floor(collection, id),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// What names each of an id set, by its handle, for `Meta`-tier link id
    /// and summary resolution, rather than listing the whole collection.
    pub fn fetch_summaries(
        &mut self,
        collection: &str,
        ids: &[&str],
    ) -> Result<Vec<(String, PimdirDerivation)>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.fetch_summaries(collection, ids),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.fetch_summaries(collection, ids),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(_) => bail!("DAV items have no summary tier (they resolve at Full)"),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(_) => {
                bail!("Google contacts have no summary tier (they resolve at Full)")
            }
            #[cfg(feature = "gcal")]
            Client::Gcal(_) => bail!("Google events have no summary tier (they resolve at Full)"),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.fetch_summaries(ids),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Streams the bodies of `ids` into a sink `open`ed and `done` per item.
    ///
    /// `done` gets the body's revision when the backend reports one (a DAV
    /// multiget). Answers the ids the server said are [`Gone`]; one neither
    /// delivered nor gone went unanswered, which the caller reads alone.
    #[cfg_attr(
        not(any(feature = "msgraph", feature = "gmail")),
        allow(unused_variables)
    )]
    pub fn fetch_bodies<S: Write>(
        &mut self,
        collection: &str,
        ids: &[&str],
        sizes: StoredSize<'_>,
        open: impl FnMut(&str) -> std::io::Result<S>,
        done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.fetch_bodies(collection, ids, open, done),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.fetch_bodies(collection, ids, sizes, open, done),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.fetch_bodies(collection, ids, open, done),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.fetch_bodies(collection, ids, open, done),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c
                .fetch_bodies(collection, ids, open, done)
                .map(|()| Vec::new()),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.fetch_bodies(ids, sizes, open, done),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Leaves the connection fit for a read of one item after
    /// [`fetch_bodies`](Self::fetch_bodies) failed with `err`.
    ///
    /// IMAP alone may hold the rest of an answer; HTTP reopens its own.
    #[cfg_attr(not(feature = "imap"), allow(unused_variables))]
    pub fn recover(&mut self, err: &anyhow::Error) -> Result<()> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.recover(err),
            #[allow(unreachable_patterns)]
            _ => Ok(()),
        }
    }

    /// Streams one item's raw body into `sink`, returning the revision it
    /// corresponds to when the backend reports one.
    ///
    /// RFC 5322 for mail, a vCard or iCalendar object otherwise; never whole
    /// in memory on the IMAP path. An item the server no longer holds fails
    /// with [`Gone`].
    pub fn get_item_stream(
        &mut self,
        collection: &str,
        id: &str,
        sink: impl Write,
    ) -> Result<Option<String>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.get_message_stream(collection, id, sink).map(|()| None),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.get_item_stream(collection, id, sink),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.get_item_stream(collection, id, sink),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.get_item_stream(collection, id, sink),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.get_item_stream(collection, id, sink),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.get_item_stream(id, sink),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Adds an item from `source` (`len` octets), returning what was assigned.
    ///
    /// `link`'s hint recovers a UID without UIDPLUS and names a DAV href, its
    /// mint keeping a copy off its twin's; Graph makes every message a draft.
    /// `None` when the server took it unnamed: the next listing names it.
    pub fn add_item_stream(
        &mut self,
        collection: &str,
        flags: &[Flag],
        source: impl Read,
        len: usize,
        link: LinkId<'_>,
    ) -> Result<Option<WrittenItem>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c
                .add_message_stream(collection, flags, source, len, link.hint)
                .map(|id| id.map(|id| WrittenItem { id, revision: None })),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.add_item_stream(collection, flags, source).map(Some),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.add_item_stream(collection, source, link).map(Some),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.add_item_stream(collection, source).map(Some),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.add_item_stream(collection, source).map(Some),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c
                .add_item_stream(collection, flags, source, link.hint)
                .map(Some),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Replaces a body in place on `if_match`, returning the new revision.
    ///
    /// Mutable-content backends only: a mail body is replaced by delete
    /// plus append and never edited, so both mail backends refuse this and
    /// io-pimdir never derives an `Update` for them.
    #[allow(unused_variables)]
    pub fn update_item_stream(
        &mut self,
        collection: &str,
        id: &str,
        source: impl Read,
        len: usize,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(_) => bail!("IMAP message bodies are immutable (in-place update)"),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.update_item_stream(id, source, if_match),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.update_item_stream(collection, id, source, if_match),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.update_item_stream(id, source, if_match),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.update_item_stream(collection, id, source, if_match),
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => bail!("Gmail message bodies are immutable (in-place update)"),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Deletes one item, conditionally on `if_match` (the last-synced
    /// revision) where the backend supports it; IMAP and Graph ignore it.
    #[allow(unused_variables)]
    pub fn delete_item(
        &mut self,
        collection: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.delete_message(collection, id),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.delete_item(id, if_match),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.delete_item(collection, id, if_match),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.delete_item(id, if_match),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.delete_item(collection, id, if_match),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.delete_item(collection, id),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Copies one item from `from` to `to` server side, returning the copy,
    /// or `None` for a backend that uploads the body instead.
    ///
    /// Graph mail copies: an upload would land a draft, and Drafts only.
    #[allow(unused_variables)]
    pub fn copy_item(&mut self, from: &str, to: &str, id: &str) -> Result<Option<WrittenItem>> {
        match self {
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) if c.kind() == GraphKind::Mail => c.copy_message(to, id).map(Some),
            _ => Ok(None),
        }
    }

    /// The message of `collection` stating `message_id`, `None` when it holds
    /// none or the backend cannot search for one.
    #[allow(unused_variables)]
    pub fn find_message(
        &mut self,
        collection: &str,
        message_id: &str,
    ) -> Result<Option<WrittenItem>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => Ok(c
                .find_message(collection, message_id)?
                .map(|id| WrittenItem { id, revision: None })),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) if c.kind() == GraphKind::Mail => {
                c.find_message(collection, message_id)
            }
            #[cfg(any(
                not(feature = "imap"),
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            ))]
            _ => Ok(None),
        }
    }

    /// Moves one item from `from` into `to` server side keeping its id,
    /// gated on `if_match`, returning where it went.
    ///
    /// Only CalDAV moves (WebDAV `MOVE`); `None` elsewhere, the caller then
    /// uploading the body (pimdir SYNC §4).
    #[allow(unused_variables)]
    pub fn move_item(
        &mut self,
        from: &str,
        to: &str,
        id: &str,
        if_match: Option<&str>,
    ) -> Result<Option<WrittenItem>> {
        match self {
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.move_item(from, to, id, if_match),
            #[allow(unreachable_patterns)]
            _ => Ok(None),
        }
    }

    /// Moves an item set from `from` to `to`.
    ///
    /// Answers each moved id with its id in `to` where the backend states
    /// it (an IMAP `COPYUID`, RFC 4315), none otherwise.
    pub fn move_items(
        &mut self,
        from: &str,
        to: &str,
        ids: &[&str],
    ) -> Result<Vec<(String, String)>> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.move_messages(from, to, ids),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.move_messages(to, ids),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.move_items(from, to, ids).map(|()| Vec::new()),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(_) => bail!("Google contacts cannot move (move not supported)"),
            #[cfg(feature = "gcal")]
            Client::Gcal(_) => {
                bail!("Google events cannot move between calendars here (move not supported)")
            }
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.move_items(from, to, ids),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// Adds `add` to and removes `remove` from an id set's flags, as deltas.
    ///
    /// A flag named in neither is left as the server holds it, so a change
    /// the server made since the listing survives (pimdir SYNC §4).
    pub fn update_flags(
        &mut self,
        collection: &str,
        ids: &[&str],
        add: &[Flag],
        remove: &[Flag],
    ) -> Result<()> {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(c) => c.update_flags(collection, ids, add, remove),
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.update_flags(ids, add, remove),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.update_flags(ids, add, remove),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(c) => c.update_flags(ids, add, remove),
            #[cfg(feature = "gcal")]
            Client::Gcal(c) => c.update_flags(ids, add, remove),
            #[cfg(feature = "gmail")]
            Client::Gmail(c) => c.update_flags(ids, add, remove),
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => bail!(NO_BACKEND),
        }
    }

    /// The IANA media type of the items this backend syncs.
    ///
    /// Recorded as a collection's `kind` in the store, so the store is
    /// self-describing and may hold several kinds. The DAV adapter answers
    /// the flavour its session speaks, so one adapter describes two kinds.
    pub fn media_type(&self) -> &'static str {
        match self {
            #[cfg(feature = "imap")]
            Client::Imap(_) => "message/rfc822",
            #[cfg(feature = "msgraph")]
            Client::Msgraph(c) => c.kind().media_type(),
            #[cfg(any(feature = "carddav", feature = "caldav"))]
            Client::Dav(c) => c.media_type(),
            #[cfg(feature = "gpeople")]
            Client::Gpeople(_) => "text/vcard",
            #[cfg(feature = "gcal")]
            Client::Gcal(_) => "text/calendar",
            #[cfg(feature = "gmail")]
            Client::Gmail(_) => "message/rfc822",
            #[cfg(not(any(
                feature = "imap",
                feature = "msgraph",
                feature = "carddav",
                feature = "caldav",
                feature = "gpeople",
                feature = "gcal",
                feature = "gmail"
            )))]
            Client::Unavailable => "",
        }
    }
}

/// Opens the protocol client `account` describes.
///
/// It spawns no process and reads no configuration, the credential being
/// already resolved for the run by [`crate::account`], so a second
/// connection to a side costs a handshake and nothing else.
#[cfg_attr(
    not(any(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(unused_variables)
)]
pub fn open(account: &SourceAccount) -> Result<Client> {
    match &account.backend {
        #[cfg(feature = "imap")]
        SourceAccountBackend::Imap(imap) => {
            let client = ImapClient::open(imap)?;
            Ok(Client::Imap(Box::new(client)))
        }
        #[cfg(feature = "msgraph")]
        SourceAccountBackend::Msgraph(msgraph) => {
            let mut client = GraphClient::connect(
                msgraph.kind,
                &msgraph.token,
                &msgraph.user_id,
                msgraph.tls.clone(),
                msgraph.proxy.clone(),
                msgraph.sizes.clone(),
                account.throttle.clone(),
            )?;
            client.clips = msgraph.clips.clone();
            Ok(Client::Msgraph(Box::new(client)))
        }
        #[cfg(feature = "gpeople")]
        SourceAccountBackend::Gpeople(google) => {
            let client = GpeopleClient::connect(google, account.throttle.clone())?;
            Ok(Client::Gpeople(Box::new(client)))
        }
        #[cfg(feature = "gcal")]
        SourceAccountBackend::Gcal(google) => {
            let client = GcalClient::connect(google, account.throttle.clone())?;
            Ok(Client::Gcal(Box::new(client)))
        }
        #[cfg(any(feature = "carddav", feature = "caldav"))]
        SourceAccountBackend::Dav(dav) => {
            let client = DavClient::connect(dav, account.throttle.clone())?;
            Ok(Client::Dav(Box::new(client)))
        }
        #[cfg(feature = "gmail")]
        SourceAccountBackend::Gmail(gmail) => {
            let client = GmailClient::connect(gmail, account.throttle.clone())?;
            Ok(Client::Gmail(Box::new(client)))
        }
        #[cfg(not(any(
            feature = "imap",
            feature = "msgraph",
            feature = "carddav",
            feature = "caldav",
            feature = "gpeople",
            feature = "gcal",
            feature = "gmail"
        )))]
        SourceAccountBackend::Unavailable => bail!(NO_BACKEND),
    }
}

/// Same as [`open`] plus any side-local bootstrap; none needs one today.
pub fn init(account: &SourceAccount) -> Result<Client> {
    open(account)
}

/// A side's persistent connection pool.
///
/// The primary is opened up front for the sequential operations; more are
/// opened lazily up to `max` for a concurrent `Full` fetch and kept for the
/// run. It holds a resolved [`SourceAccount`], so opening one spawns nothing.
pub struct Pool {
    account: SourceAccount,
    clients: Vec<Client>,
    max: usize,
}

impl Pool {
    /// Opens the pool with its primary connection, `max` clamped to one.
    pub fn open(account: SourceAccount, max: usize) -> Result<Self> {
        let primary = open(&account)?;
        Ok(Self {
            account,
            clients: vec![primary],
            max: max.max(1),
        })
    }

    /// A pool of one connection already open, for the tests.
    #[cfg(all(
        test,
        any(
            feature = "carddav",
            feature = "caldav",
            feature = "msgraph",
            feature = "gmail"
        )
    ))]
    pub fn of(account: SourceAccount, client: Client) -> Self {
        Self {
            account,
            clients: vec![client],
            max: 1,
        }
    }

    /// The connection budget, the account's `connections` (default 4).
    pub fn max(&self) -> usize {
        self.max
    }

    /// Counts `bytes` received from the endpoint toward the run's report.
    pub fn downloaded(&self, bytes: u64) {
        self.account
            .downloaded
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// The media type the primary connection syncs ([`Client::media_type`]).
    pub fn media_type(&self) -> &'static str {
        self.clients[0].media_type()
    }

    /// The always-present primary connection, for sequential operations.
    pub fn primary(&mut self) -> &mut Client {
        &mut self.clients[0]
    }

    /// Up to `n` connections (capped at `max`) for a concurrent `Full`
    /// fetch, opening the missing ones and keeping them for the run.
    pub fn workers(&mut self, n: usize) -> Result<&mut [Client]> {
        let want = n.min(self.max);
        while self.clients.len() < want {
            self.clients.push(open(&self.account)?);
        }
        let take = want.min(self.clients.len());
        Ok(&mut self.clients[..take])
    }
}

/// The path segment a new DAV collection named `name` is keyed by.
///
/// Letters, digits, `-`, `_` and `.` kept, every other run one `-`, and a
/// number appended while a listed collection holds it.
#[cfg(any(feature = "carddav", feature = "caldav"))]
fn free_segment(name: &str, listed: &[Collection]) -> String {
    let mut base = String::new();
    for c in name.chars() {
        match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => base.push(c),
            _ if !base.ends_with('-') => base.push('-'),
            _ => {}
        }
    }
    let base = match base.trim_matches(|c| c == '-' || c == '.') {
        "" => "collection",
        trimmed => trimmed,
    }
    .to_owned();

    let taken = |id: &str| listed.iter().any(|collection| collection.id == id);
    let mut id = base.clone();
    let mut n = 2;
    while taken(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

#[cfg(all(test, any(feature = "carddav", feature = "caldav")))]
mod tests {
    use super::*;

    fn listed(ids: &[&str]) -> Vec<Collection> {
        ids.iter()
            .map(|id| Collection {
                id: id.to_string(),
                name: id.to_string(),
                total: None,
                unread: None,
                role: None,
                takes_tasks: None,
            })
            .collect()
    }

    #[test]
    fn a_new_dav_collection_is_keyed_by_a_free_segment_of_its_name() {
        assert_eq!(free_segment("Work", &listed(&[])), "Work");
        assert_eq!(
            free_segment("Mes réunions / 2026", &listed(&[])),
            "Mes-r-unions-2026"
        );
        assert_eq!(free_segment("../", &listed(&[])), "collection");
        assert_eq!(free_segment("Work", &listed(&["Work", "Work-2"])), "Work-3");
    }

    /// A Gmail label move answers each moved message with its own id.
    ///
    /// Answered with none, the create waited for a listing, and a message
    /// moved away on the server before it left a ghost in the label.
    #[cfg(feature = "gmail")]
    #[test]
    fn a_gmail_label_move_answers_each_moved_message_with_its_own_id() {
        use crate::{
            gmail::client::scripted::scripted,
            scripted::{json, ok},
        };

        let gone = r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;
        let (gmail, api, _) = scripted();
        let mut client = Client::Gmail(Box::new(gmail));
        api.answer(ok(
            serde_json::json!({ "id": "m1", "labelIds": ["Label_1"] }),
        ));
        let moved = client.move_items("INBOX", "Work", &["m1"]).unwrap();
        assert_eq!(moved, [(String::from("m1"), String::from("m1"))]);

        api.answer(json("404 Not Found", gone));
        api.answer(ok(serde_json::json!({ "id": "m2", "labelIds": ["TRASH"] })));
        api.answer(json("404 Not Found", gone));
        let moved = client.move_items("Work", "TRASH", &["m2", "m3"]).unwrap();
        assert_eq!(moved, [(String::from("m2"), String::from("m2"))]);
    }
}
