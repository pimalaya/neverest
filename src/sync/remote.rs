//! # One side's remote seam
//!
//! [`io_pimdir::remote::PimdirRemote`] backed by one [`Client`].
//!
//! `enumerate` passes the stored cursor down opaquely, so the backend decides
//! whether it can answer a delta or owes a full snapshot. `fetch` resolves the
//! link id and the summary through [`Kind`]. `push` maps the four
//! [`PimdirChangeKind`] variants onto the client's calls.
//!
//! Everything kind-specific lives in [`crate::kind`], resolved once per side
//! from [`Client::media_type`](crate::client::Client::media_type). A
//! mutable-content kind carries a revision, so its writes are conditional on
//! the last-synced one; an immutable one leaves it `None` and never conflicts.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{self, Write},
    mem,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::{Context, Result, bail};
use crossbeam_queue::SegQueue;
use io_pimdir::{
    change::{PimdirChange, PimdirChangeKind},
    client::blobs::{PimdirBlobReader, PimdirBlobStage, PimdirBlobWriter, PimdirBlobs},
    collection::{PimdirCheckpoint, PimdirCollectionId, PimdirCursor, PimdirScope},
    load::PimdirLoaded,
    object::PimdirHash,
    placement::{
        PimdirFlags, PimdirHandle, PimdirLinkId, PimdirOrigin, PimdirSortKey, PimdirSuperseded,
    },
    remote::{
        PimdirEnumerate, PimdirEnumerated, PimdirFetchedBody, PimdirFetchedItem, PimdirHead,
        PimdirHeads, PimdirPushOutcome, PimdirPushResult, PimdirRemote, PimdirRemoteItem,
        PimdirRemoteMeta, PimdirRemoteSnapshot, PimdirTier,
    },
    summary::{PimdirDerivation, PimdirSummary},
};
#[cfg(feature = "msgraph")]
use jiff::Timestamp;
use log::{debug, warn};

#[cfg(any(feature = "carddav", feature = "caldav"))]
use crate::dav::client::is_duplicate_uid;
use crate::{
    client::{
        Client, EnumEntry, Gone, Held, Listed, OutOfScopeCountability, Pool, StoredSize,
        WrittenItem,
    },
    error::{Failure, chain, refusal},
    flag::Flag,
    kind::{Kind, LinkId},
};

/// No DAV backend, so nothing can be refused with `no-uid-conflict`.
#[cfg(not(any(feature = "carddav", feature = "caldav")))]
fn is_duplicate_uid(_err: &anyhow::Error) -> bool {
    false
}

/// One side's remote seam over its connection [`Pool`].
///
/// Sequential verbs run on the pool's primary connection; a `Full` fetch
/// borrows several at once. The pool is persistent, so the extra connections'
/// auth is paid once for the whole run rather than per batch.
pub struct PimRemote<'a> {
    /// The kind this side syncs, resolved once from [`Client::media_type`].
    ///
    /// The driver has already refused an unknown or mismatched media type
    /// before any remote is built.
    kind: Kind,
    pool: &'a mut Pool,
    blob: PimdirBlobStage,
    /// The hub namespace, stripped off before any wire call. See [`wire_name`].
    namespace: String,
    /// Ticked once per `Full` body, for the driver's progress counter.
    ///
    /// `Sync` because the fetch pool calls it from several workers at once.
    on_body: Option<&'a (dyn Fn() + Sync)>,
    /// Handle to body octet size, from the store's summary, so no round trip.
    ///
    /// When present, `Full` fetches run largest-first, so progress accelerates
    /// to a smooth finish rather than stalling on a big body that landed last.
    sizes: HashMap<String, u64>,
    /// What this side is known to hold.
    ///
    /// A create answered with a handle it already holds is caught before it
    /// becomes a second binding.
    held: HeldHandles,
    /// The creates this side refused because it already holds the identity.
    ///
    /// One entry per refused create, in push order: two copies refused are two
    /// lines, which is what the handle on each entry keeps true once the driver
    /// drops the repeats a convergence loop collects.
    refused: Vec<RefusedCreate>,
    /// The writes this side would not take, one entry each, in push order.
    ///
    /// Drained into the report by the driver, so a run says what it could not
    /// deliver rather than counting it among the hunks it applied.
    rejected: Vec<RejectedPush>,
    /// What the store binds of one hub collection, which names a listed
    /// member the listing read no meta for.
    bound: Option<(String, Bound)>,
    /// Whether a member named by its body has the body fetched as its page
    /// is listed; false on a dry run, which downloads nothing.
    bodies: bool,
    /// Whether the connector's checkpoint is bound to its scope, read once
    /// from [`Client::scope_bound`].
    scope_bound: bool,
    /// The heads the connector lists, read once from [`Client::heads`].
    heads: PimdirHeads,
    /// Whether a listing found the source renumbered (an IMAP
    /// `UIDVALIDITY` bump), failing its enumeration so the driver rekeys.
    rekey: bool,
    /// Whether the source caps what it lists of a collection, as its
    /// configuration says (pimdir SYNC §4, §5).
    capped: bool,
    /// The collections whose listing the server cut short.
    truncated: BTreeSet<String>,
    /// The members each collection's listing named with an error, with their
    /// status.
    errored: BTreeMap<String, Vec<(String, Option<u16>)>>,
    /// Members the local `Date` check dropped, by collection. `None` means
    /// the provider filtered by `Date` before the connector could count them.
    out_of_scope: BTreeMap<String, Option<usize>>,
}

/// What the store binds of a collection for one source.
#[derive(Default)]
pub struct Bound {
    /// The bound handles.
    handles: HashSet<String>,
    /// The name of each, by handle.
    metas: HashMap<String, BoundMeta>,
    /// The checkpoint the store holds, else the open round's first page's:
    /// the handle space the store's bindings were made under.
    checkpoint: Option<Vec<u8>>,
    /// The scope of the source's last closed round.
    coverage: Option<PimdirScope>,
}

impl Bound {
    /// What a load of the collection binds: every based placement that
    /// carries its link id.
    pub fn from_loaded(loaded: PimdirLoaded) -> Self {
        let metas: HashMap<String, BoundMeta> = loaded
            .placements
            .into_iter()
            .filter_map(|placement| {
                let base = placement.base?;
                let link_id = placement.link_id?;
                let meta = BoundMeta {
                    revision: base.revision,
                    #[cfg(feature = "msgraph")]
                    object: base.object,
                    link_id,
                    sort_key: placement.sort_key,
                };
                Some((placement.handle.0, meta))
            })
            .collect();

        Self {
            handles: metas.keys().cloned().collect(),
            metas,
            checkpoint: loaded
                .checkpoint
                .or(loaded.round.and_then(|round| round.checkpoint))
                .map(|checkpoint| checkpoint.0),
            coverage: loaded.coverage.map(|coverage| coverage.scope),
        }
    }
}

/// How the store names one bound member.
struct BoundMeta {
    revision: Option<String>,
    /// The body last synced, which a clipped series is completed from.
    #[cfg(feature = "msgraph")]
    object: Option<PimdirHash>,
    link_id: PimdirLinkId,
    sort_key: PimdirSortKey,
}

impl BoundMeta {
    /// The meta naming the member as the store does, its summary kept.
    fn meta(&self) -> PimdirRemoteMeta {
        PimdirRemoteMeta {
            link_id: self.link_id.clone(),
            summary: None,
            sort_key: self.sort_key.clone(),
            body: None,
            server_object_id: None,
        }
    }
}

/// Drops the members of a page whose `Date` lies outside `scope` (pimdir
/// SYNC §5), a member with no usable date being in every scope.
///
/// A connector may narrow its listing with a provider-side date filter. The
/// local `Date` check remains authoritative for returned items; whether a
/// complete count can be reported is carried separately by the enumeration.
pub(crate) fn keep_in_scope(
    items: &mut Vec<PimdirRemoteItem>,
    scope: &PimdirScope,
) -> Vec<String> {
    let mut dropped = Vec::new();
    if !scope.is_unbounded() {
        items.retain(|item| {
            let in_scope = scope.contains(listed_date(&item.meta));
            if !in_scope {
                dropped.push(item.handle.0.clone());
            }
            in_scope
        });
    }
    dropped
}

/// The seam's page of a backend's listing: a page of a round when
/// `complete`, the last one with no `cursor`, else the one page of a delta.
pub(crate) fn snapshot(
    complete: bool,
    cursor: Option<Vec<u8>>,
    checkpoint: Option<Vec<u8>>,
    items: Vec<PimdirRemoteItem>,
    vanished: Vec<PimdirHandle>,
    narrowing: Narrowing,
) -> PimdirRemoteSnapshot {
    match complete {
        true => {
            let last = cursor.is_none();
            PimdirRemoteSnapshot {
                vanished,
                narrowed: narrowing.narrowed,
                enumerated: narrowing
                    .enumerated
                    .filter(|_| narrowing.narrowed && last)
                    .map(|handles| handles.into_iter().map(PimdirHandle::from).collect()),
                ..PimdirRemoteSnapshot::page(
                    items,
                    cursor.map(PimdirCursor),
                    checkpoint.map(PimdirCheckpoint),
                )
            }
        }
        false => PimdirRemoteSnapshot {
            items,
            vanished,
            complete: false,
            last: true,
            cursor: None,
            checkpoint: checkpoint.map(PimdirCheckpoint),
            narrowed: false,
            enumerated: None,
            capped: false,
        },
    }
}

/// What a backend states of the date filter a round's listing ran under
/// (pimdir SYNC §4, §5).
///
/// Whether one narrowed it, and on its last page the handles an unfiltered
/// enumeration read; a delta and an unnarrowed round state neither.
#[derive(Debug, Default)]
pub(crate) struct Narrowing {
    pub(crate) narrowed: bool,
    pub(crate) enumerated: Option<Vec<String>>,
}

/// The date a listed member is in scope by: its summary's, else its sort
/// key, which a mail sort key is (pimdir STORAGE Annex A.1).
fn listed_date(meta: &PimdirRemoteMeta) -> Option<&str> {
    match &meta.summary {
        Some(PimdirSummary::Mail(summary)) => summary.date.as_deref(),
        _ => Some(meta.sort_key.as_str()).filter(|key| !key.is_empty()),
    }
}

/// The handles one side is known to hold, per collection.
///
/// A floor rather than a proof: a full enumeration makes it the whole
/// collection, an incremental one only what changed plus this run's creates.
/// Enough for what it guards: a server answering a create with a held href.
#[derive(Default)]
struct HeldHandles(HashMap<String, BTreeSet<String>>);

impl HeldHandles {
    /// Folds one enumeration of `collection` in.
    fn remember(
        &mut self,
        collection: &str,
        items: &[PimdirRemoteItem],
        vanished: &[PimdirHandle],
    ) {
        let held = self.0.entry(collection.to_string()).or_default();
        held.extend(items.iter().map(|item| item.handle.0.clone()));
        for handle in vanished {
            held.remove(handle.as_str());
        }
    }

    /// Claims `handle` for a create, answering whether it was free.
    ///
    /// A handle the side already holds is not a new member: the server answered
    /// the create with a resource it had, and binding the item to it would
    /// leave two items on one handle.
    fn claim(&mut self, collection: &str, handle: &str) -> bool {
        self.0
            .entry(collection.to_string())
            .or_default()
            .insert(handle.to_string())
    }
}

/// One create a side refused with the `no-uid-conflict` precondition.
///
/// The source's name is the driver's to add, this seam knowing the namespace a
/// collection binds into rather than the name the report speaks of it by.
pub struct RefusedCreate {
    /// The collection the create was refused in, as the server names it.
    pub collection: String,
    /// The identity the refused copy shares with the resource already there.
    pub uid: String,
    /// The handle the refused copy was being appended under.
    ///
    /// A key rather than something the report says: it tells two copies of one
    /// identity apart from the same copy refused again on a later pass, the
    /// copies sharing everything a person would act on.
    pub handle: String,
}

/// One write that did not land, as the remote knows it.
///
/// Both halves of a rejection: what a server answered no to, and what never
/// reached one for want of a body. Both leave the change in the store for the
/// next run. A create refused with `no-uid-conflict` has [`RefusedCreate`].
pub struct RejectedPush {
    /// The collection the write was going into, as the server names it.
    pub collection: String,
    /// The item's handle on this side.
    pub handle: String,
    /// What the run tried: `update`, `append`, `copy`, `delete`, `move`,
    /// `set-flags`.
    pub action: &'static str,
    /// Why it did not land, coded when the server's refusal says so.
    pub failure: Failure,
}

impl<'a> PimRemote<'a> {
    /// Binds a remote to the pool it calls through and the namespace it strips.
    pub fn new(pool: &'a mut Pool, blob: PimdirBlobStage, namespace: impl Into<String>) -> Self {
        let kind = resolve_kind(pool);
        let scope_bound = pool.primary().scope_bound();
        let heads = pool.primary().heads();
        Self {
            kind,
            pool,
            blob,
            namespace: namespace.into(),
            on_body: None,
            sizes: HashMap::new(),
            held: HeldHandles::default(),
            refused: Vec::new(),
            rejected: Vec::new(),
            bound: None,
            bodies: true,
            scope_bound,
            heads,
            rekey: false,
            capped: false,
            truncated: BTreeSet::new(),
            errored: BTreeMap::new(),
            out_of_scope: BTreeMap::new(),
        }
    }

    /// Like [`new`](Self::new), but ticking `on_body` per streamed `Full` body.
    ///
    /// The `Full` fetch runs largest-first by `sizes`, taken from the store's
    /// mail summary. An empty map keeps handle order.
    pub fn with_progress(
        pool: &'a mut Pool,
        blob: PimdirBlobStage,
        namespace: impl Into<String>,
        on_body: &'a (dyn Fn() + Sync),
        sizes: HashMap<String, u64>,
    ) -> Self {
        let kind = resolve_kind(pool);
        let scope_bound = pool.primary().scope_bound();
        let heads = pool.primary().heads();
        Self {
            kind,
            pool,
            blob,
            namespace: namespace.into(),
            on_body: Some(on_body),
            sizes,
            held: HeldHandles::default(),
            refused: Vec::new(),
            rejected: Vec::new(),
            bound: None,
            bodies: true,
            scope_bound,
            heads,
            rekey: false,
            capped: false,
            truncated: BTreeSet::new(),
            errored: BTreeMap::new(),
            out_of_scope: BTreeMap::new(),
        }
    }

    /// Names the members of hub collection `collection` the store binds
    /// the way it binds them, so a listing reads no meta for them.
    pub fn with_bound(mut self, collection: &str, bound: Bound) -> Self {
        self.bound = Some((collection.to_owned(), bound));
        self
    }

    /// Names a member of a kind named by its body by its handle, unfetched,
    /// when `bodies` is false: a dry run downloads nothing, its replica gone.
    pub fn with_bodies(mut self, bodies: bool) -> Self {
        self.bodies = bodies;
        self
    }

    /// States every round's pages capped when `capped`: the source lists a
    /// part, so an unlisted member is no absence (pimdir SYNC §4, §5).
    pub fn with_capped(mut self, capped: bool) -> Self {
        self.capped = capped;
        self
    }

    /// [`wire_name`] against this side's namespace.
    fn wire_name<'n>(&self, collection: &'n str) -> &'n str {
        wire_name(&self.namespace, collection)
    }

    /// The refused creates, taken off so the driver can name them in reports.
    pub fn take_refused(&mut self) -> Vec<RefusedCreate> {
        mem::take(&mut self.refused)
    }

    /// The rejected writes, taken off so the driver can name them in reports.
    pub fn take_rejected(&mut self) -> Vec<RejectedPush> {
        mem::take(&mut self.rejected)
    }

    /// The collections whose listing was cut short, taken off for the report.
    pub fn take_truncated(&mut self) -> BTreeSet<String> {
        mem::take(&mut self.truncated)
    }

    /// The members listings named with an error, by collection, taken off for
    /// the report.
    pub fn take_errored(&mut self) -> BTreeMap<String, Vec<(String, Option<u16>)>> {
        mem::take(&mut self.errored)
    }

    /// The members the local `Date` check dropped, by collection.
    /// `None` means a provider-side date filter made the count incomplete.
    pub fn take_out_of_scope(&mut self) -> BTreeMap<String, Option<usize>> {
        mem::take(&mut self.out_of_scope)
    }

    /// Whether a listing failed because the source renumbered every
    /// member, which a rekey of the collection settles first.
    pub fn rekey_asked(&self) -> bool {
        self.rekey
    }

    /// Records a write that did not land, answering the engine's rejection.
    ///
    /// A rejection is an outcome rather than an error: it makes io-pimdir keep
    /// the change and re-merge instead of clobbering the remote, where an error
    /// would abort the batch. Recording it keeps the run from claiming it.
    fn reject(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        action: &'static str,
        failure: impl Into<Failure>,
    ) -> PimdirPushResult {
        let failure = failure.into();
        let reason = chain(&failure.error, &failure.sources);
        warn!("{action} {} in {collection} rejected: {reason}", handle.0);
        self.rejected.push(RejectedPush {
            collection: collection.to_string(),
            handle: handle.0.clone(),
            action,
            failure,
        });

        rejected_bare(handle)
    }

    /// Answers a write the server failed with `err`: refused, when it
    /// refused the change as it stands ([`refusal`]), else rejected.
    ///
    /// A refusal is recorded by the engine on the binding, which holds the
    /// change while its key stands and reports it every run (pimdir SYNC
    /// §5), so it is not recorded here too.
    fn fail(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        action: &'static str,
        err: &anyhow::Error,
    ) -> PimdirPushResult {
        let Some(reason) = refusal(err) else {
            return self.reject(collection, handle, action, Failure::of(err));
        };

        warn!("{action} {} in {collection} refused: {reason}", handle.0);
        PimdirPushResult {
            handle,
            outcome: PimdirPushOutcome::Refused { reason },
            assigned: None,
            revision: None,
            relocated: false,
        }
    }
}

/// The name the backend knows a hub collection by.
///
/// This is where a `<namespace>/<name>` hub id becomes a name again, and every
/// wire call goes through it, the driver's fetch pool included. Only the
/// `<namespace>/` prefix goes; a leaked `/` is a mailbox name IMAP rejects.
pub(crate) fn wire_name<'n>(namespace: &str, collection: &'n str) -> &'n str {
    collection
        .strip_prefix(namespace)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(collection)
}

/// The [`Kind`] a pool's backend syncs.
///
/// The driver refuses an unknown or cross-kind media type before opening any
/// remote, so this cannot legitimately fail. Falling back to [`Kind::Mail`]
/// rather than panicking keeps a construction path taking no `Result` honest.
pub(crate) fn resolve_kind(pool: &mut Pool) -> Kind {
    let media_type = pool.primary().media_type();
    Kind::from_media_type(media_type).unwrap_or_else(|| {
        warn!("unknown media type {media_type}, deriving link ids as mail");
        Kind::Mail
    })
}

/// How many bodies to request per batched fetch.
///
/// Larger cuts round trips but coarsens the retry unit and the command size.
pub(crate) const BATCH_SIZE: usize = 64;

/// Maps shared flags to their raw wire spelling.
///
/// A single side is internally consistent, and both sides run the same
/// normalization for the system flags that matter.
fn to_offline_flags<'f>(flags: impl IntoIterator<Item = &'f Flag>) -> PimdirFlags {
    flags.into_iter().map(|f| f.raw()).collect()
}

/// The item flags of a known set.
///
/// An unknown one (nothing has read the markers) yields none, which is what a
/// push of it would mean anyway: every backend here reports markers as it
/// enumerates, so only a store written by another owner can carry one.
fn to_item_flags(flags: &PimdirFlags) -> Vec<Flag> {
    let Some(flags) = flags.known() else {
        return Vec::new();
    };

    flags.iter().map(|s| Flag::from_raw(s.clone())).collect()
}

impl PimdirRemote for PimRemote<'_> {
    type Error = anyhow::Error;

    /// Lists one page of `collection` (pimdir SYNC §4).
    ///
    /// A member is named by what the listing read, else by its binding: a
    /// message never renames, and a resource at the held revision (any, in a
    /// dry run) states what it stated. A band head holds no checkpoint.
    fn enumerate(
        &mut self,
        collection: &PimdirCollectionId,
        request: PimdirEnumerate,
    ) -> Result<PimdirEnumerated, Self::Error> {
        let hub = collection.as_str();
        let collection = self.wire_name(hub);

        let empty = Bound::default();
        let bound = match &self.bound {
            Some((of, bound)) if of == hub => bound,
            _ => &empty,
        };
        let held = Held {
            handles: &bound.handles,
            checkpoint: bound.checkpoint.as_deref(),
            coverage: bound.coverage.as_ref(),
        };

        let listed = self
            .pool
            .primary()
            .enumerate(collection, &request, held)
            .with_context(|| format!("Enumerate {collection} error"))?;
        let page = match listed {
            Listed::Page(page) => page,
            Listed::CursorRejected => return Ok(PimdirEnumerated::CursorRejected),
            Listed::NoHead => return Ok(PimdirEnumerated::NoHead),
            Listed::HeadRejected => return Ok(PimdirEnumerated::HeadRejected),
            Listed::Rekey => {
                self.rekey = true;
                bail!("The handles of {collection} were renumbered, it is rekeyed first");
            }
        };
        self.pool.downloaded(page.bytes);

        let mut items = Vec::with_capacity(page.items.len());
        let mut unnamed = Vec::new();
        for mut entry in page.items {
            let meta = match entry.meta.take() {
                Some(derivation) => Some(PimdirRemoteMeta::from(derivation)),
                None => bound.metas.get(&entry.id).and_then(|known| {
                    let same = self.kind == Kind::Mail
                        || !self.bodies
                        || (entry.revision.is_some() && entry.revision == known.revision);
                    same.then(|| known.meta())
                }),
            };
            match meta {
                Some(meta) => items.push(PimdirRemoteItem {
                    handle: PimdirHandle::from(entry.id),
                    flags: to_offline_flags(&entry.flags),
                    revision: entry.revision,
                    meta,
                }),
                None if self.kind == Kind::Mail => {
                    warn!(
                        "{} in {collection} was listed without its meta, skipped",
                        entry.id
                    );
                }
                None => unnamed.push(entry),
            }
        }

        if !unnamed.is_empty() {
            items.extend(self.name_by_body(collection, unnamed)?);
        }

        let mut out_of_scope = page.out_of_scope;
        out_of_scope.extend(keep_in_scope(&mut items, &request.scope));
        if !request.scope.is_unbounded() && (page.narrowed || !out_of_scope.is_empty()) {
            let count = self.out_of_scope.entry(collection.to_string()).or_insert(Some(0));
            if page.out_of_scope_countability == OutOfScopeCountability::NotCountable {
                *count = None;
            } else if let Some(count) = count {
                *count += out_of_scope.len();
            }
        }
        for handle in out_of_scope {
            debug!("{handle} in {collection} was outside the requested mail scope, skipped");
        }

        if page.truncated {
            self.truncated.insert(collection.to_string());
        }
        if !page.errored.is_empty() {
            self.errored.insert(collection.to_string(), page.errored);
        }
        let vanished: Vec<PimdirHandle> =
            page.vanished.into_iter().map(PimdirHandle::from).collect();
        self.held.remember(collection, &items, &vanished);

        if let Some(PimdirHead::Band { .. }) = request.head() {
            return Ok(PimdirEnumerated::Page(PimdirRemoteSnapshot::band_head(
                items,
            )));
        }

        let narrowing = Narrowing {
            narrowed: page.narrowed,
            enumerated: page.enumerated,
        };
        let mut answer = snapshot(
            page.complete,
            page.cursor,
            page.checkpoint,
            items,
            vanished,
            narrowing,
        );
        answer.capped = self.capped && answer.complete;
        Ok(PimdirEnumerated::Page(answer))
    }

    fn scope_bound(&self) -> bool {
        self.scope_bound
    }

    fn heads(&self) -> PimdirHeads {
        self.heads
    }

    fn fetch(
        &mut self,
        collection: &PimdirCollectionId,
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
    ) -> Result<Vec<PimdirFetchedItem>, Self::Error> {
        let collection = self.wire_name(collection.as_str());

        match tier {
            PimdirTier::Meta => self.fetch_meta(collection, handles),
            PimdirTier::Full => self.fetch_full(collection, handles),
        }
    }

    /// Applies `changes` in order (pimdir SYNC §4).
    ///
    /// Flags go as deltas, never the whole set, so a flag the server changed
    /// since the listing survives. A move to a target holding the identity
    /// deletes the member on its own precondition, stating no relocation.
    fn push(
        &mut self,
        collection: &PimdirCollectionId,
        changes: Vec<PimdirChange>,
    ) -> Result<Vec<PimdirPushResult>, Self::Error> {
        let collection = self.wire_name(collection.as_str()).to_string();
        let mut results = Vec::with_capacity(changes.len());
        let mut holding = self.targets_holding(&changes);

        for (at, change) in changes.into_iter().enumerate() {
            let result = match change.kind {
                PimdirChangeKind::SetFlags {
                    handle,
                    add,
                    remove,
                } => {
                    let raw = |flags: BTreeSet<String>| -> Vec<Flag> {
                        flags.into_iter().map(Flag::from_raw).collect()
                    };
                    let stored = self.pool.primary().update_flags(
                        &collection,
                        &[handle.as_str()],
                        &raw(add),
                        &raw(remove),
                    );

                    match stored {
                        Ok(()) => accepted(handle, None),
                        Err(err) => self.fail(&collection, handle, "set-flags", &err),
                    }
                }
                PimdirChangeKind::Remove {
                    handle,
                    to,
                    link_id: _,
                    if_match,
                } => match (to, holding.remove(&at)) {
                    (Some(_), Some(Err(reason))) => {
                        self.reject(&collection, handle, "move", reason)
                    }
                    (Some(target), Some(Ok(()))) => {
                        debug!(
                            "{} holds the identity of {} already, deleting it from {collection}",
                            target.as_str(),
                            handle.as_str(),
                        );
                        self.delete(&collection, handle, if_match.as_deref())
                    }
                    (Some(target), None) => {
                        let dest = wire_name(&self.namespace, target.as_str()).to_string();
                        let moved =
                            self.pool
                                .primary()
                                .move_items(&collection, &dest, &[handle.as_str()]);

                        match moved {
                            Ok(moved) => relocated(handle, moved),
                            Err(err) => self.fail(&collection, handle, "move", &err),
                        }
                    }
                    (None, _) => self.delete(&collection, handle, if_match.as_deref()),
                },
                PimdirChangeKind::Add {
                    handle,
                    link_id,
                    flags,
                    origin,
                    supersedes,
                    object,
                } => {
                    let link = link_id
                        .as_ref()
                        .map(|link| self.kind.split_link_id(link))
                        .unwrap_or_default();
                    let moved = match (&supersedes, &object) {
                        (Some(superseded), Some(object)) => {
                            self.supersede(&collection, &handle, superseded, object, link)
                        }
                        _ => None,
                    };
                    match (moved, origin) {
                        (Some(moved), _) => moved,
                        (None, Some(origin)) => {
                            self.copy(&collection, handle, &flags, &origin, object, link)
                        }
                        (None, None) => self.append(&collection, handle, &flags, object, link),
                    }
                }
                PimdirChangeKind::Update {
                    handle,
                    object,
                    if_match,
                } => self.update(&collection, handle, object, if_match.as_deref()),
            };
            results.push(result);
        }

        Ok(results)
    }
}

/// A [`PimdirRemote`] for applying one hydrated batch, serving its bodies.
///
/// The batch already streamed them in, so the `Full` upgrade does only index
/// writes. A miss falls back to a real fetch on the wrapped remote, correcting
/// a gap rather than losing it, and so do the rest.
pub struct CachedFetchRemote<R> {
    collection: String,
    cache: HashMap<String, PimdirFetchedItem>,
    fallback: R,
}

impl<R> CachedFetchRemote<R> {
    /// Serves one collection's fetched batch, falling back to `fallback`.
    pub fn new(collection: &str, items: Vec<PimdirFetchedItem>, fallback: R) -> Self {
        let cache = items
            .into_iter()
            .map(|item| (item.handle.0.clone(), item))
            .collect();
        Self {
            collection: collection.to_string(),
            cache,
            fallback,
        }
    }
}

impl<R: PimdirRemote<Error = anyhow::Error>> PimdirRemote for CachedFetchRemote<R> {
    type Error = anyhow::Error;

    fn enumerate(
        &mut self,
        collection: &PimdirCollectionId,
        request: PimdirEnumerate,
    ) -> Result<PimdirEnumerated, Self::Error> {
        self.fallback.enumerate(collection, request)
    }

    fn scope_bound(&self) -> bool {
        self.fallback.scope_bound()
    }

    fn heads(&self) -> PimdirHeads {
        self.fallback.heads()
    }

    fn fetch(
        &mut self,
        collection: &PimdirCollectionId,
        handles: Vec<PimdirHandle>,
        tier: PimdirTier,
    ) -> Result<Vec<PimdirFetchedItem>, Self::Error> {
        let mut items = Vec::with_capacity(handles.len());
        let mut misses = Vec::new();
        for handle in handles {
            let cached = (collection.as_str() == self.collection)
                .then(|| self.cache.remove(&handle.0))
                .flatten();
            match cached {
                Some(item) => items.push(item),
                None => misses.push(handle),
            }
        }
        if !misses.is_empty() {
            items.extend(self.fallback.fetch(collection, misses, tier)?);
        }
        Ok(items)
    }

    fn push(
        &mut self,
        collection: &PimdirCollectionId,
        changes: Vec<PimdirChange>,
    ) -> Result<Vec<PimdirPushResult>, Self::Error> {
        self.fallback.push(collection, changes)
    }
}

impl PimRemote<'_> {
    /// Names listed members of a kind named by its body (pimdir SYNC §4),
    /// their bodies fetched [`BATCH_SIZE`] a request across the pool.
    ///
    /// The revision a body was read at wins over the listed one; a member
    /// whose body did not come is left out of the page, for the next run.
    fn name_by_body(
        &mut self,
        collection: &str,
        entries: Vec<EnumEntry>,
    ) -> Result<Vec<PimdirRemoteItem>> {
        if !self.bodies {
            return Ok(entries
                .into_iter()
                .map(|entry| PimdirRemoteItem {
                    meta: PimdirRemoteMeta {
                        link_id: PimdirLinkId(entry.id.clone()),
                        summary: None,
                        sort_key: PimdirSortKey::default(),
                        body: None,
                        server_object_id: None,
                    },
                    handle: PimdirHandle::from(entry.id),
                    flags: to_offline_flags(&entry.flags),
                    revision: entry.revision,
                })
                .collect());
        }

        let handles = entries
            .iter()
            .map(|entry| PimdirHandle::from(entry.id.as_str()))
            .collect();
        let mut fetched: HashMap<String, PimdirFetchedItem> = self
            .fetch_full(collection, handles)?
            .into_iter()
            .map(|item| (item.handle.0.clone(), item))
            .collect();

        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(item) = fetched.remove(&entry.id) else {
                warn!(
                    "{} in {collection} came without its body, skipped",
                    entry.id
                );
                continue;
            };
            items.push(PimdirRemoteItem {
                handle: item.handle,
                flags: to_offline_flags(&entry.flags),
                revision: item.revision.or(entry.revision),
                meta: PimdirRemoteMeta {
                    link_id: item.link_id,
                    summary: item.summary,
                    sort_key: item.sort_key,
                    body: item.body,
                    server_object_id: None,
                },
            });
        }
        Ok(items)
    }

    /// Meta tier: a targeted summary fetch of just the requested handles.
    ///
    /// No bodies and no whole-collection sweep, so the cost scales with the
    /// change rather than with the collection.
    fn fetch_meta(
        &mut self,
        collection: &str,
        handles: Vec<PimdirHandle>,
    ) -> Result<Vec<PimdirFetchedItem>> {
        let ids: Vec<&str> = handles.iter().map(|h| h.as_str()).collect();
        let mut named: HashMap<String, PimdirDerivation> = self
            .pool
            .primary()
            .fetch_summaries(collection, &ids)
            .with_context(|| format!("Fetch summaries {collection} error"))?
            .into_iter()
            .collect();

        let mut items = Vec::with_capacity(handles.len());
        for handle in handles {
            let Some(PimdirDerivation {
                link_id,
                summary,
                sort_key,
            }) = named.remove(handle.as_str())
            else {
                continue;
            };
            items.push(PimdirFetchedItem {
                handle,
                link_id,
                summary,
                sort_key,
                body: None,
                revision: None,
            });
        }
        Ok(items)
    }

    /// Full tier: every body streamed straight into the blob store.
    ///
    /// Never held whole, and fetched in batches rather than one command per
    /// item, so N bodies cost about N/[`BATCH_SIZE`] round trips. Batches are
    /// work-stolen across a bounded pool of connections.
    fn fetch_full(
        &mut self,
        collection: &str,
        handles: Vec<PimdirHandle>,
    ) -> Result<Vec<PimdirFetchedItem>> {
        let items = self.fetch_bodies(collection, handles)?;
        self.pool.downloaded(body_bytes(&items));
        #[cfg(feature = "msgraph")]
        let items = self.carry_clipped(collection, items)?;
        Ok(items)
    }

    /// `items` of `collection`, each clipped Graph series completed from its
    /// base.
    ///
    /// What the base sets apart before the floor went unread, not removed.
    #[cfg(feature = "msgraph")]
    fn carry_clipped(
        &mut self,
        collection: &str,
        items: Vec<PimdirFetchedItem>,
    ) -> Result<Vec<PimdirFetchedItem>> {
        let mut carried = Vec::with_capacity(items.len());
        for item in items {
            let handle = item.handle.as_str();
            let base = match &self.bound {
                Some((of, bound)) if self.wire_name(of) == collection => {
                    bound.metas.get(handle).and_then(|meta| meta.object.clone())
                }
                _ => None,
            };
            let floor = self.pool.primary().clip(collection, handle);
            let item = match (base, floor, &item.body) {
                (Some(base), Some(floor), Some(PimdirFetchedBody::Persisted { hash, .. }))
                    if base != *hash =>
                {
                    let hash = hash.clone();
                    self.carry_one(collection, item, &hash, &base, &floor)?
                }
                _ => item,
            };
            carried.push(item);
        }
        Ok(carried)
    }

    /// `item` of `collection`, read under `hash` from `floor` on, completed
    /// from its base body `base`; as read when nothing lacks.
    #[cfg(feature = "msgraph")]
    fn carry_one(
        &mut self,
        collection: &str,
        item: PimdirFetchedItem,
        hash: &PimdirHash,
        base: &PimdirHash,
        floor: &str,
    ) -> Result<PimdirFetchedItem> {
        let handle = item.handle.as_str();
        let blobs = self.blob.blobs();
        let read = |hash: &PimdirHash| {
            blobs
                .get(hash)
                .with_context(|| format!("Read body {} error", hash.as_str()))?
                .with_context(|| format!("Body {} is missing", hash.as_str()))
        };
        let fetched = read(hash)?;
        let based = read(base)?;
        let since: Timestamp = floor
            .parse()
            .with_context(|| format!("Parse series floor {floor} error"))?;

        let Some(body) = crate::calendar::carry_before(&fetched, &based, since)
            .with_context(|| format!("Complete series {handle} of {collection} error"))?
        else {
            return Ok(item);
        };
        debug!("series {handle} of {collection} keeps what its base sets apart before {floor}");

        let writer = self.blob.writer().context("Open blob writer error")?;
        let mut sink = HydrateSink::new(writer, self.kind);
        sink.write_all(&body)
            .with_context(|| format!("Write series {handle} of {collection} error"))?;
        let (hash, size, scan) = sink
            .finish()
            .with_context(|| format!("Commit series {handle} of {collection} error"))?;
        let PimdirDerivation {
            link_id,
            summary,
            sort_key,
        } = scan.derive(self.kind, size);

        Ok(PimdirFetchedItem {
            handle: item.handle,
            link_id,
            summary,
            sort_key,
            body: Some(PimdirFetchedBody::Persisted { hash, size }),
            revision: item.revision,
        })
    }

    /// The bodies of [`fetch_full`](Self::fetch_full), largest first when
    /// the sizes are known, across the pool.
    ///
    /// A body gone from the server is left out, which the upgrade leaves owed.
    fn fetch_bodies(
        &mut self,
        collection: &str,
        mut handles: Vec<PimdirHandle>,
    ) -> Result<Vec<PimdirFetchedItem>> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        if self.sizes.is_empty() {
            handles.sort_by_key(|h| h.as_str().parse::<u64>().unwrap_or(u64::MAX));
        } else {
            handles.sort_by_key(|h| Reverse(self.sizes.get(h.as_str()).copied().unwrap_or(0)));
        }

        let total = handles.len();
        let target = self.pool.max().min(total);
        let batches: Vec<Vec<PimdirHandle>> = handles
            .chunks(BATCH_SIZE)
            .map(<[PimdirHandle]>::to_vec)
            .collect();

        if target <= 1 {
            let blob = self.blob.clone();
            let sizes = &self.sizes;
            let sized = |id: &str| sizes.get(id).copied();
            let mut items = Vec::with_capacity(total);
            for batch in &batches {
                let hydrated = hydrate_batch(
                    self.kind,
                    self.pool.primary(),
                    collection,
                    batch,
                    &sized,
                    &blob,
                    self.on_body,
                )?;
                items.extend(hydrated.items);
            }
            return Ok(items);
        }

        self.fetch_full_pooled(collection, batches, target)
    }

    /// Fetches `batches` across up to `target` of the pool's connections.
    ///
    /// One shared queue, each worker draining it on its own connection.
    /// Work-stealing balances the load with no size probe, a worker with heavy
    /// batches naturally taking fewer.
    fn fetch_full_pooled(
        &mut self,
        collection: &str,
        batches: Vec<Vec<PimdirHandle>>,
        target: usize,
    ) -> Result<Vec<PimdirFetchedItem>> {
        let queue: SegQueue<Vec<PimdirHandle>> = SegQueue::new();
        for batch in batches {
            queue.push(batch);
        }
        let results: Mutex<Vec<PimdirFetchedItem>> = Mutex::new(Vec::new());
        let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let stop = AtomicBool::new(false);

        let kind = self.kind;
        let blob = self.blob.clone();
        let sizes = &self.sizes;
        let sized = |id: &str| sizes.get(id).copied();
        let clients = self.pool.workers(target)?;

        let queue_ref = &queue;
        let results_ref = &results;
        let failure_ref = &failure;
        let stop_ref = &stop;
        let blob_ref = &blob;
        let sized_ref = &sized;
        let on_body = self.on_body;

        thread::scope(|scope| {
            for client in clients.iter_mut() {
                scope.spawn(move || {
                    while !stop_ref.load(Ordering::Relaxed) {
                        let Some(batch) = queue_ref.pop() else {
                            break;
                        };
                        let hydrated = hydrate_batch(
                            kind, client, collection, &batch, sized_ref, blob_ref, on_body,
                        );
                        match hydrated {
                            Ok(mut hydrated) => {
                                results_ref.lock().unwrap().append(&mut hydrated.items)
                            }
                            Err(err) => {
                                *failure_ref.lock().unwrap() = Some(err);
                                stop_ref.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = failure.into_inner().unwrap() {
            return Err(err);
        }
        Ok(results.into_inner().unwrap())
    }
}

/// Streams one body into the blob store and reports the object by reference.
///
/// Free of `PimRemote` so a pool worker can call it. A body the server no
/// longer holds fails with [`Gone`], and an empty one fails too: every empty
/// body would resolve to the one digest of nothing.
fn fetch_one_full(
    kind: Kind,
    client: &mut Client,
    collection: &str,
    handle: PimdirHandle,
    blob: &PimdirBlobStage,
) -> Result<PimdirFetchedItem> {
    let writer = blob.writer().context("Open blob writer error")?;
    let mut sink = HydrateSink::new(writer, kind);
    let revision = client
        .get_item_stream(collection, handle.as_str(), &mut sink)
        .with_context(|| format!("Stream item {} in {collection} error", handle.as_str()))?;
    let (hash, size, scan) = sink
        .finish()
        .with_context(|| format!("Commit body {} in {collection} error", handle.as_str()))?;

    if size == 0 {
        bail!(
            "Server returned an empty body for {} in {collection}",
            handle.as_str(),
        );
    }

    let PimdirDerivation {
        link_id,
        summary,
        sort_key,
    } = scan.derive(kind, size);
    Ok(PimdirFetchedItem {
        handle,
        link_id,
        summary,
        sort_key,
        body: Some(PimdirFetchedBody::Persisted { hash, size }),
        revision,
    })
}

/// What one batch of bodies came to.
pub(crate) struct Hydrated {
    /// The bodies, each streamed into the blob store.
    pub items: Vec<PimdirFetchedItem>,
    /// The handles the server answered gone ([`Gone`]), owed nothing more.
    pub gone: Vec<PimdirHandle>,
}

/// The body the store already holds under `hash`, reported for `handle` as a
/// fetch would, read from the blob's header; `None` when the blob is gone.
///
/// Serves a second collection of a source with account-wide handles (Gmail)
/// with no network; a message's mark and invitation are the store's to state,
/// taken from the row already holding the body (Annex A.1).
pub(crate) fn stored_item(
    kind: Kind,
    blobs: &PimdirBlobs,
    handle: PimdirHandle,
    hash: PimdirHash,
) -> Result<Option<PimdirFetchedItem>> {
    let Some(mut file) = blobs
        .reader(&hash)
        .with_context(|| format!("Open stored body {}", hash.0))?
    else {
        return Ok(None);
    };
    let size = file
        .metadata()
        .with_context(|| format!("Stat stored body {}", hash.0))?
        .len() as usize;
    if size == 0 {
        return Ok(None);
    }

    let mut scan = HeaderScan::new(kind);
    let mut chunk = [0u8; 8192];
    while !scan.done() {
        let n = io::Read::read(&mut file, &mut chunk)
            .with_context(|| format!("Read stored body {}", hash.0))?;
        if n == 0 {
            break;
        }
        scan.feed(&chunk[..n]);
    }

    let PimdirDerivation {
        link_id,
        summary,
        sort_key,
    } = scan.derive(kind, size);
    Ok(Some(PimdirFetchedItem {
        handle,
        link_id,
        summary,
        sort_key,
        body: Some(PimdirFetchedBody::Persisted { hash, size }),
        revision: None,
    }))
}

/// Fetches a batch of bodies in one command, each streamed into its own blob.
///
/// Bodies route by echoed handle. A batch error or a short one (whose rest
/// would be asked again every run) falls back to per-item fetches, a handle
/// answered gone landing in [`Hydrated::gone`] without failing the batch.
pub(crate) fn hydrate_batch(
    kind: Kind,
    client: &mut Client,
    collection: &str,
    handles: &[PimdirHandle],
    sizes: StoredSize<'_>,
    blob: &PimdirBlobStage,
    on_body: Option<&(dyn Fn() + Sync)>,
) -> Result<Hydrated> {
    let ids: Vec<&str> = handles.iter().map(|h| h.as_str()).collect();
    let mut items: Vec<PimdirFetchedItem> = Vec::with_capacity(handles.len());

    let batched = client.fetch_bodies(
        collection,
        &ids,
        sizes,
        |_id| blob.writer().map(|writer| HydrateSink::new(writer, kind)),
        |id, revision, sink: HydrateSink| {
            let (hash, size, scan) = sink.finish().map_err(io::Error::other)?;
            let PimdirDerivation {
                link_id,
                summary,
                sort_key,
            } = scan.derive(kind, size);
            items.push(PimdirFetchedItem {
                handle: PimdirHandle::from(id),
                link_id,
                summary,
                sort_key,
                body: Some(PimdirFetchedBody::Persisted { hash, size }),
                revision: revision.map(str::to_string),
            });
            if let Some(cb) = on_body {
                cb();
            }
            Ok(())
        },
    );

    let (alone, mut gone): (Vec<PimdirHandle>, Vec<PimdirHandle>) = match batched {
        Ok(gone) => {
            let gone: Vec<PimdirHandle> = gone.into_iter().map(PimdirHandle::from).collect();
            let answered: BTreeSet<&str> = items
                .iter()
                .map(|item| item.handle.as_str())
                .chain(gone.iter().map(PimdirHandle::as_str))
                .collect();
            let missing: Vec<PimdirHandle> = handles
                .iter()
                .filter(|handle| !answered.contains(handle.as_str()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                warn!(
                    "batched fetch {collection} returned {} of {} bodies; \
                     fetching the rest one by one",
                    items.len() + gone.len(),
                    handles.len(),
                );
            }
            (missing, gone)
        }
        Err(err) => {
            warn!("batched fetch {collection} failed ({err:#}); falling back to per-item");
            client
                .recover(&err)
                .with_context(|| format!("Batched fetch {collection} failed ({err:#})"))?;
            items.clear();
            (handles.to_vec(), Vec::new())
        }
    };

    for handle in alone {
        match fetch_one_full(kind, client, collection, handle.clone(), blob) {
            Ok(item) => {
                items.push(item);
                if let Some(cb) = on_body {
                    cb();
                }
            }
            Err(err) if Gone::is(&err) => gone.push(handle),
            Err(err) => return Err(err),
        }
    }

    if !gone.is_empty() {
        debug!(
            "{} bodies of {collection} gone from the server since they were listed",
            gone.len()
        );
    }
    Ok(Hydrated { items, gone })
}

impl PimRemote<'_> {
    /// Appends a stored body as a genuine new member, checking the answer.
    ///
    /// A create answered by updating the resource holding the `UID` (RFC 6352
    /// §6.3.2 forbids it) would read as a phantom delete. One answered with no
    /// handle is accepted, the next listing landing it (pimdir SYNC §4).
    fn append(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        flags: &PimdirFlags,
        object: Option<PimdirHash>,
        link: LinkId<'_>,
    ) -> PimdirPushResult {
        let Some(hash) = object else {
            return self.reject(collection, handle, "append", "no body was stored for it");
        };

        let reader = match self.blob.blobs().reader(&hash) {
            Ok(Some(file)) => file,
            Ok(None) => {
                let reason = format!("its body {} is missing from the blob tree", hash.as_str());
                return self.reject(collection, handle, "append", reason);
            }
            Err(err) => {
                return self.reject(collection, handle, "append", Failure::of(&err.into()));
            }
        };
        let len = match reader.metadata() {
            Ok(meta) => meta.len() as usize,
            Err(err) => {
                return self.reject(collection, handle, "append", Failure::of(&err.into()));
            }
        };

        let item_flags = to_item_flags(flags);
        let written =
            self.pool
                .primary()
                .add_item_stream(collection, &item_flags, reader, len, link);

        let written = match written {
            Ok(Some(written)) => written,
            Ok(None) => {
                debug!(
                    "append of {} to {collection} accepted with no handle",
                    handle.as_str()
                );
                return accepted(handle, None);
            }
            Err(err) => {
                if !is_duplicate_uid(&err) {
                    return self.fail(collection, handle, "append", &err);
                }

                return self.refuse_uid(collection, handle, "append", link);
            }
        };

        self.assign(collection, handle, "append", written)
    }

    /// Records a create refused because `collection` already holds its
    /// `UID`, answering the engine's rejection.
    fn refuse_uid(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        action: &'static str,
        link: LinkId<'_>,
    ) -> PimdirPushResult {
        let uid = link.hint.unwrap_or(handle.as_str());
        warn!("{action} to {collection} refused: it already holds UID {uid}");
        self.refused.push(RefusedCreate {
            collection: collection.to_string(),
            uid: uid.to_string(),
            handle: handle.0.clone(),
        });

        rejected_bare(handle)
    }

    /// Delivers a create superseding a member of its own identity by moving
    /// it into `collection` and writing `object` over it (pimdir SYNC §3, §4).
    ///
    /// The `UID` never lives twice (Fastmail refuses it). `None` when the
    /// server cannot move (CardDAV, Google's 404, a 405, 501), uploading
    /// instead; a write failing after the move lands on the next listing.
    fn supersede(
        &mut self,
        collection: &str,
        handle: &PimdirHandle,
        superseded: &PimdirSuperseded,
        object: &PimdirHash,
        link: LinkId<'_>,
    ) -> Option<PimdirPushResult> {
        let (reader, len) = match self.body(object) {
            Ok(body) => body,
            Err(reason) => return Some(self.reject(collection, handle.clone(), "move", reason)),
        };

        let from = wire_name(&self.namespace, superseded.collection.as_str()).to_string();
        let moved = self.pool.primary().move_item(
            &from,
            collection,
            superseded.handle.as_str(),
            superseded.if_match.as_deref(),
        );
        let moved = match moved {
            Ok(Some(moved)) => moved,
            Ok(None) => {
                debug!(
                    "{} cannot move from {from} into {collection}, uploading it",
                    superseded.handle.as_str()
                );
                return None;
            }
            Err(err) if is_duplicate_uid(&err) => {
                return Some(self.refuse_uid(collection, handle.clone(), "move", link));
            }
            Err(err) => {
                return Some(self.fail(collection, handle.clone(), "move", &err));
            }
        };

        let written = self.pool.primary().update_item_stream(
            collection,
            &moved.id,
            reader,
            len,
            moved.revision.as_deref(),
        );
        let result = match written {
            Ok(revision) => self.assign(
                collection,
                handle.clone(),
                "move",
                WrittenItem {
                    id: moved.id,
                    revision,
                },
            ),
            Err(err) => {
                let err = err.context(format!("moved as {}, its body not written", moved.id));
                self.fail(collection, handle.clone(), "move", &err)
            }
        };
        Some(result)
    }

    /// Opens a stored body for an upload, with its length, or says why it
    /// cannot be.
    fn body(&self, object: &PimdirHash) -> Result<(PimdirBlobReader, usize), String> {
        let reader = match self.blob.blobs().reader(object) {
            Ok(Some(file)) => file,
            Ok(None) => {
                return Err(format!(
                    "its body {} is missing from the blob tree",
                    object.as_str()
                ));
            }
            Err(err) => return Err(format!("{err:#}")),
        };
        let len = reader.metadata().map_err(|err| format!("{err:#}"))?.len() as usize;
        Ok((reader, len))
    }

    /// Creates a member by server-side copy from `origin` (pimdir SYNC §4)
    /// on a backend that copies, else by appending the stored body.
    ///
    /// A copy made before its answer was lost, maybe hidden by a scope, is
    /// found by `Message-ID` and bound. A failed copy is rejected, not
    /// uploaded: the create stays pending, an append once the origin is gone.
    fn copy(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        flags: &PimdirFlags,
        origin: &PimdirOrigin,
        object: Option<PimdirHash>,
        link: LinkId<'_>,
    ) -> PimdirPushResult {
        if let Some(message_id) = link.hint.filter(|_| link.mint.is_none()) {
            let found = match self.pool.primary().find_message(collection, message_id) {
                Ok(found) => found,
                Err(err) => return self.reject(collection, handle, "copy", Failure::of(&err)),
            };
            let held = |id: &str| {
                self.held
                    .0
                    .get(collection)
                    .is_some_and(|ids| ids.contains(id))
            };
            if let Some(found) = found.filter(|found| !held(&found.id)) {
                debug!("{collection} holds {message_id} already, binding the copy to it");
                return self.assign(collection, handle, "copy", found);
            }
        }

        let from = wire_name(&self.namespace, origin.collection.as_str()).to_string();
        let copied = self
            .pool
            .primary()
            .copy_item(&from, collection, origin.handle.as_str());

        match copied {
            Ok(Some(written)) => self.assign(collection, handle, "copy", written),
            Ok(None) => self.append(collection, handle, flags, object, link),
            Err(err) => self.fail(collection, handle, "copy", &err),
        }
    }

    /// Accepts a create under the handle the server assigned it, unless this
    /// side already holds that handle.
    fn assign(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        action: &'static str,
        written: WrittenItem,
    ) -> PimdirPushResult {
        let assigned = PimdirHandle::from(written.id);
        if !self.held.claim(collection, assigned.as_str()) {
            let reason = format!(
                "the server answered with {}, which it already holds",
                assigned.as_str(),
            );
            return self.reject(collection, handle, action, reason);
        }

        PimdirPushResult {
            handle,
            outcome: PimdirPushOutcome::Accepted,
            assigned: Some(assigned),
            revision: written.revision,
            relocated: false,
        }
    }

    /// Deletes a member from `collection`, gated on `if_match` where the
    /// backend holds a precondition.
    fn delete(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        if_match: Option<&str>,
    ) -> PimdirPushResult {
        let deleted = self
            .pool
            .primary()
            .delete_item(collection, handle.as_str(), if_match);

        match deleted {
            Ok(()) => accepted(handle, None),
            Err(err) => self.fail(collection, handle, "delete", &err),
        }
    }

    /// The removes of `changes` whose target already holds their identity, by
    /// position: such a member is deleted, not relocated (pimdir SYNC §4, §5).
    ///
    /// A target that could not be asked rejects the change. Only a searchable
    /// identity is asked (a `Message-ID` on IMAP and Graph mail), never a key
    /// minted on a handle; targets go one by one, a session selecting each.
    fn targets_holding(&mut self, changes: &[PimdirChange]) -> HashMap<usize, Result<(), Failure>> {
        let mut asked: BTreeMap<String, Vec<(usize, &str)>> = BTreeMap::new();
        for (at, change) in changes.iter().enumerate() {
            let PimdirChangeKind::Remove {
                to: Some(target),
                link_id: Some(link_id),
                ..
            } = &change.kind
            else {
                continue;
            };
            let link = self.kind.split_link_id(link_id);
            let Some(hint) = link.hint.filter(|_| link.mint.is_none()) else {
                continue;
            };
            let dest = wire_name(&self.namespace, target.as_str()).to_string();
            asked.entry(dest).or_default().push((at, hint));
        }

        let mut holding = HashMap::new();
        for (dest, removes) in asked {
            for (at, hint) in removes {
                match self.pool.primary().find_message(&dest, hint) {
                    Ok(Some(_)) => {
                        holding.insert(at, Ok(()));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        holding.insert(at, Err(Failure::of(&err)));
                    }
                }
            }
        }
        holding
    }

    /// Replaces an item's body in place, conditional on the synced revision.
    ///
    /// A stale base is [`PimdirPushOutcome::Rejected`], so io-pimdir re-merges
    /// and marks the placement conflicted instead of clobbering the remote
    /// body; a refusal as it stands holds the change; an error aborts the push.
    fn update(
        &mut self,
        collection: &str,
        handle: PimdirHandle,
        object: PimdirHash,
        if_match: Option<&str>,
    ) -> PimdirPushResult {
        let reader = match self.blob.blobs().reader(&object) {
            Ok(Some(file)) => file,
            Ok(None) => {
                let reason = format!("its body {} is missing from the blob tree", object.as_str());
                return self.reject(collection, handle, "update", reason);
            }
            Err(err) => {
                return self.reject(collection, handle, "update", Failure::of(&err.into()));
            }
        };
        let len = match reader.metadata() {
            Ok(meta) => meta.len() as usize,
            Err(err) => {
                return self.reject(collection, handle, "update", Failure::of(&err.into()));
            }
        };

        let updated = self.pool.primary().update_item_stream(
            collection,
            handle.as_str(),
            reader,
            len,
            if_match,
        );

        match updated {
            Ok(revision) => PimdirPushResult {
                handle,
                outcome: PimdirPushOutcome::Accepted,
                assigned: None,
                revision,
                relocated: false,
            },
            Err(err) => self.fail(collection, handle, "update", &err),
        }
    }
}

/// The octets of the bodies a fetch brought in.
pub(crate) fn body_bytes(items: &[PimdirFetchedItem]) -> u64 {
    items
        .iter()
        .map(|item| match &item.body {
            Some(PimdirFetchedBody::Persisted { size, .. }) => *size as u64,
            Some(PimdirFetchedBody::Inline { bytes, .. }) => bytes.len() as u64,
            None => 0,
        })
        .sum()
}

fn accepted(handle: PimdirHandle, assigned: Option<PimdirHandle>) -> PimdirPushResult {
    PimdirPushResult {
        handle,
        outcome: PimdirPushOutcome::Accepted,
        assigned,
        revision: None,
        relocated: false,
    }
}

/// An accepted remove that relocated its member into its target (pimdir
/// SYNC §4): only this outcome delivers the create the target holds.
///
/// The handle the server states the member has there (an IMAP `COPYUID`)
/// lands that create on it at once, so no later listing lands it on
/// another member stating its `Message-ID`.
fn relocated(handle: PimdirHandle, moved: Vec<(String, String)>) -> PimdirPushResult {
    let assigned = moved
        .into_iter()
        .find(|(source, _)| *source == handle.0)
        .map(|(_, destination)| PimdirHandle(destination));
    PimdirPushResult {
        relocated: true,
        ..accepted(handle, assigned)
    }
}

fn rejected_bare(handle: PimdirHandle) -> PimdirPushResult {
    PimdirPushResult {
        handle,
        outcome: PimdirPushOutcome::Rejected,
        assigned: None,
        revision: None,
        relocated: false,
    }
}

/// Cap on captured header bytes, bounding memory if no boundary is found.
const HEADER_CAP: usize = 256 * 1024;

/// What names and summarises a body, captured as it streams by: a message's
/// header block, a card or a calendar resource whole.
///
/// A card's `UID` may follow an inline `PHOTO` or a blank line, so it is
/// derived from every octet. A message's mark and invitation are left to the
/// store's write, which walks each entering body once (Annex A.1).
#[derive(Default)]
struct HeaderScan {
    header: Vec<u8>,
    done: bool,
    whole: bool,
}

impl HeaderScan {
    /// The scan a body of `kind` needs: the header block of a message,
    /// every octet of anything else.
    fn new(kind: Kind) -> Self {
        Self {
            whole: !matches!(kind, Kind::Mail),
            ..Self::default()
        }
    }

    /// Reads the next octets of the body, nothing once [`done`](Self::done).
    fn feed(&mut self, buf: &[u8]) {
        if self.done {
            return;
        }
        if self.whole {
            self.header.extend_from_slice(buf);
            return;
        }
        let from = self.header.len().saturating_sub(3);
        self.header.extend_from_slice(buf);
        if let Some(end) = header_boundary(&self.header[from..]) {
            self.header.truncate(from + end);
            self.done = true;
        } else if self.header.len() >= HEADER_CAP {
            self.header.truncate(HEADER_CAP);
            self.done = true;
        }
    }

    /// Whether the header block is read, or the cap reached.
    fn done(&self) -> bool {
        self.done
    }

    /// The link id, summary and sort key of the body of `size` octets read.
    fn derive(self, kind: Kind, size: usize) -> PimdirDerivation {
        kind.parse_body(&self.header, size as u64)
    }
}

/// A [`Write`] sink for a streaming `Full` fetch.
///
/// It tees each chunk into the blob store, whose writer hashes it as it
/// passes, and captures the header prefix ([`HeaderScan`]) so the link id and
/// summary derive without a second pass. The whole body never sits in memory.
struct HydrateSink {
    writer: PimdirBlobWriter,
    scan: HeaderScan,
}

impl HydrateSink {
    /// Builds the sink over a blob writer, scanning a body of `kind`.
    ///
    /// The writer names a body by the algorithm the store records (pimdir
    /// STORAGE §5), so it dedups against what any other consumer of that
    /// store wrote.
    fn new(writer: PimdirBlobWriter, kind: Kind) -> Self {
        Self {
            writer,
            scan: HeaderScan::new(kind),
        }
    }

    /// Commits the blob under its hash, returning `(hash, size, scan)`.
    fn finish(self) -> Result<(PimdirHash, usize, HeaderScan)> {
        let object = self.writer.commit()?;
        Ok((object.hash, object.size, self.scan))
    }
}

impl Write for HydrateSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write_all(buf)?;
        self.scan.feed(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// The byte offset just past the header and body boundary, or `None`.
fn header_boundary(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every wire call goes through this seam.
    ///
    /// A hub id that reaches a server is rejected outright on IMAP, whose
    /// mailbox names cannot hold the `/` a namespace prefix ends on.
    #[test]
    fn a_hub_id_becomes_the_name_its_server_knows() {
        assert_eq!(
            wire_name("imap", "imap/Archives.Charlie"),
            "Archives.Charlie"
        );
        assert_eq!(wire_name("mail", "mail/INBOX"), "INBOX");
        assert_eq!(wire_name("mail", "mail/Archive/2026"), "Archive/2026");
        assert_eq!(wire_name("mail", "mailbox/INBOX"), "mailbox/INBOX");
        assert_eq!(wire_name("cards", "mail/INBOX"), "mail/INBOX");
    }

    /// One enumerated member, the shape [`HeldHandles::remember`] folds in.
    fn member(handle: &str) -> PimdirRemoteItem {
        PimdirRemoteItem {
            handle: PimdirHandle(handle.into()),
            flags: PimdirFlags::default(),
            revision: None,
            meta: PimdirRemoteMeta {
                link_id: PimdirLinkId(handle.into()),
                summary: None,
                sort_key: PimdirSortKey::default(),
                body: None,
                server_object_id: None,
            },
        }
    }

    /// A server updating the `UID`'s resource hands back an href this holds.
    ///
    /// Two items on one handle make the next enumeration read one as vanished,
    /// propagating a delete nobody asked for, so the create is refused.
    #[test]
    fn a_create_answered_with_a_handle_the_side_holds_is_refused() {
        let mut held = HeldHandles::default();
        held.remember("agenda", &[member("event-1.ics")], &[]);

        assert!(
            !held.claim("agenda", "event-1.ics"),
            "the server answered with a resource it already had",
        );
        assert!(
            held.claim("agenda", "event-2.ics"),
            "a genuinely new member is bound",
        );
        assert!(
            !held.claim("agenda", "event-2.ics"),
            "and is held from then on, so a second create onto it is refused too",
        );

        assert!(
            held.claim("contacts", "event-1.ics"),
            "handles are per collection, two collections never colliding",
        );
    }

    /// A member the server reported gone is free again.
    ///
    /// Its href may be reused, and refusing a create onto a resource nobody
    /// holds would keep an item unwritable for the rest of the run.
    #[test]
    fn a_vanished_handle_stops_being_held() {
        let mut held = HeldHandles::default();
        held.remember("agenda", &[member("event-1.ics")], &[]);
        held.remember("agenda", &[], &[PimdirHandle("event-1.ics".into())]);

        assert!(held.claim("agenda", "event-1.ics"));
    }
}

#[cfg(test)]
mod scope_tests {
    use io_pimdir::summary::mail;

    use super::*;

    /// A listed message named by a header block carrying `date`.
    fn dated(handle: &str, date: Option<&str>) -> PimdirRemoteItem {
        let mut header = format!("Message-ID: <{handle}@example.org>\r\n");
        if let Some(date) = date {
            header.push_str(&format!("Date: {date}\r\n"));
        }
        header.push_str("\r\n");

        PimdirRemoteItem {
            handle: PimdirHandle(handle.into()),
            flags: PimdirFlags::default(),
            revision: None,
            meta: PimdirRemoteMeta::from(mail::derive_meta(header.as_bytes(), None, None)),
        }
    }

    fn handles(items: &[PimdirRemoteItem]) -> Vec<&str> {
        items.iter().map(|item| item.handle.as_str()).collect()
    }

    /// The `Date` decides, whatever narrowed the listing: a message received
    /// today but dated years ago is out, one dated in the future is in.
    ///
    /// One with no usable date is in every scope.
    #[test]
    fn a_page_keeps_what_its_date_puts_in_scope() {
        let mut items = vec![
            dated("old", Some("Wed, 01 Jan 2020 10:00:00 +0000")),
            dated("edge", Some("Thu, 01 Oct 2026 02:00:00 +0200")),
            dated("recent", Some("Mon, 05 Oct 2026 10:00:00 +0000")),
            dated("future", Some("Tue, 01 Jan 2030 10:00:00 +0000")),
            dated("undated", None),
            dated("garbled", Some("sometime last week")),
        ];

        let dropped = keep_in_scope(&mut items, &PimdirScope::since("2026-10-01T00:00:00Z"));

        assert_eq!(dropped, [String::from("old")]);
        assert_eq!(
            handles(&items),
            ["edge", "recent", "future", "undated", "garbled"],
            "02:00 at +02:00 is midnight UTC, the floor itself",
        );
    }

    /// A band lists below the coverage only: its ceiling is exclusive.
    #[test]
    fn a_band_keeps_what_lies_below_its_ceiling() {
        let mut items = vec![
            dated("older", Some("Wed, 01 Jan 2025 10:00:00 +0000")),
            dated("covered", Some("Thu, 01 Oct 2026 00:00:00 +0000")),
        ];
        let band = PimdirScope {
            since: Some(String::from("2024-01-01T00:00:00Z")),
            until: Some(String::from("2026-10-01T00:00:00Z")),
        };

        let dropped = keep_in_scope(&mut items, &band);

        assert_eq!(dropped, [String::from("covered")]);
        assert_eq!(handles(&items), ["older"]);
    }

    /// A member the store binds is named by its binding, whose sort key is
    /// its date: the scope reads it there.
    #[test]
    fn a_bound_member_is_in_scope_by_its_stored_date() {
        let bound = BoundMeta {
            revision: None,
            #[cfg(feature = "msgraph")]
            object: None,
            link_id: PimdirLinkId("old@example.org".into()),
            sort_key: PimdirSortKey("2020-01-01T10:00:00Z".into()),
        };
        let mut items = vec![PimdirRemoteItem {
            handle: PimdirHandle("7".into()),
            flags: PimdirFlags::default(),
            revision: None,
            meta: bound.meta(),
        }];

        assert!(keep_in_scope(&mut items, &PimdirScope::unbounded()).is_empty());
        assert_eq!(items.len(), 1, "an unbounded scope keeps everything");

        let dropped = keep_in_scope(&mut items, &PimdirScope::since("2026-10-01T00:00:00Z"));
        assert_eq!(dropped, [String::from("7")]);
        assert!(items.is_empty());
    }
}

#[cfg(test)]
mod scan_tests {
    use io_pimdir::{
        client::PimdirStore,
        summary::{PimdirSummary, mail},
    };

    use super::*;

    /// Messages whose header block names them, the body after it read by
    /// the store's write alone.
    const MESSAGES: &[(&str, &str)] = &[
        (
            "single part",
            "Message-ID: <plain@example.org>\r\nContent-Type: text/plain\r\n\r\nhello\r\n",
        ),
        (
            "two attachments",
            "Message-ID: <two@example.org>\r\n\
             Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
             preamble\r\n--b1\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n\
             --b1\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
             Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n\
             --b1--\r\n",
        ),
        (
            "bare line feeds and no Message-ID",
            "Subject: Stand-up notes\nFrom: alice@example.org\n\
             Date: Sat, 1 Aug 2026 12:00:00 +0200\n\nbody\n",
        ),
    ];

    fn summary(derivation: &PimdirDerivation) -> &mail::PimdirMailSummary {
        match &derivation.summary {
            Some(PimdirSummary::Mail(summary)) => summary,
            other => panic!("expected a mail summary, got {other:?}"),
        }
    }

    /// A streamed body is named as the whole message is, however the stream
    /// is cut, sized as the stream was, and leaves the mark to the store.
    #[test]
    fn a_streamed_body_is_named_by_its_header_block() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();

        for (label, body) in MESSAGES {
            let whole = mail::derive(body.as_bytes());
            for chunk in [1, 7, 64, body.len()] {
                let mut sink = HydrateSink::new(stage.writer().unwrap(), Kind::Mail);
                for part in body.as_bytes().chunks(chunk) {
                    sink.write_all(part).unwrap();
                }
                let (_, size, scan) = sink.finish().unwrap();
                assert_eq!(size, body.len(), "{label}, by {chunk}");
                let derivation = scan.derive(Kind::Mail, size);
                assert_eq!(derivation.link_id, whole.link_id, "{label}, by {chunk}");
                assert_eq!(derivation.sort_key, whole.sort_key, "{label}, by {chunk}");
                let streamed = summary(&derivation);
                assert_eq!(streamed.size, Some(body.len() as u64), "{label}");
                assert_eq!(streamed.attachment, None, "{label}: the store's to state");
            }
        }
    }

    /// A card is named from every octet, streamed or served from the store.
    ///
    /// Its `UID` may follow a blank line or an inline `PHOTO` past 256 KiB.
    /// Named from a prefix, it was keyed `hash:`, and the same contact on the
    /// other endpoint, serialised otherwise, read as another one.
    #[cfg(feature = "carddav")]
    #[test]
    fn a_card_is_named_from_every_octet() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let photo = "A".repeat(300 * 1024);
        let cards = [
            "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ann\r\n\r\nUID:ann\r\nEND:VCARD\r\n".to_owned(),
            format!(
                "BEGIN:VCARD\r\nVERSION:4.0\r\nFN:Ann\r\nPHOTO:data:image/png;base64,{photo}\r\n\
                 UID:ann\r\nEND:VCARD\r\n"
            ),
        ];

        for card in cards {
            let whole = Kind::Vcard.parse_body(card.as_bytes(), card.len() as u64);
            assert_eq!(whole.link_id.0, "ann", "the fixture names its UID");

            let mut sink = HydrateSink::new(stage.writer().unwrap(), Kind::Vcard);
            for part in card.as_bytes().chunks(8192) {
                sink.write_all(part).unwrap();
            }
            let (hash, size, scan) = sink.finish().unwrap();
            assert_eq!(scan.derive(Kind::Vcard, size).link_id, whole.link_id);

            let stored = stored_item(Kind::Vcard, stage.blobs(), PimdirHandle("1".into()), hash)
                .unwrap()
                .expect("the body is stored");
            assert_eq!(stored.link_id, whole.link_id);
        }
    }

    /// A body served from the store to a second label is named alike.
    #[test]
    fn a_stored_body_is_named_by_its_header_block() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();

        for (label, body) in MESSAGES {
            let mut sink = HydrateSink::new(stage.writer().unwrap(), Kind::Mail);
            sink.write_all(body.as_bytes()).unwrap();
            let (hash, _, _) = sink.finish().unwrap();

            let item = stored_item(Kind::Mail, stage.blobs(), PimdirHandle("7".into()), hash)
                .unwrap()
                .expect("the body is stored");
            assert_eq!(
                item.link_id,
                mail::derive(body.as_bytes()).link_id,
                "{label}"
            );
            let Some(PimdirSummary::Mail(summary)) = &item.summary else {
                panic!("{label}: expected a mail summary");
            };
            assert_eq!(summary.size, Some(body.len() as u64), "{label}");
            assert_eq!(summary.attachment, None, "{label}: the store's to state");
        }
    }
}

#[cfg(all(test, any(feature = "carddav", feature = "caldav")))]
mod push_tests {
    use std::sync::{Arc, atomic::AtomicU64};

    use io_pimdir::client::PimdirStore;
    use pimalaya_stream::tls::Tls;
    use url::Url;

    use super::*;
    use crate::{
        account::{DavAccount, SourceAccount, SourceAccountBackend},
        dav::client::{DavClient, DavKind},
        scripted::{Server, answer, reply},
        throttle::Throttle,
    };

    const TODO: &str = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:t1\r\n\
                        SUMMARY:Call Ann\r\nCATEGORIES:work\r\n\
                        END:VTODO\r\nEND:VCALENDAR\r\n";

    /// A Google calendar's id, outside the home set: its path.
    const TARGET: &str = "/caldav/v2/team%40g/events";

    /// The pool of a CalDAV source answering `replies`, its home set
    /// `/caldav/v2/alice%40g/`.
    fn caldav(replies: Vec<String>) -> (Pool, Server) {
        let (client, wire) = DavClient::scripted(DavKind::Cal, "/caldav/v2/alice%40g/", replies);
        let account = SourceAccount {
            backend: SourceAccountBackend::Dav(DavAccount {
                kind: DavKind::Cal,
                endpoint: crate::account::DavEndpoint::Server(
                    Url::parse("https://dav.example.org/").unwrap(),
                ),
                tls: Tls::default(),
                auth: io_webdav::rfc4918::WebdavAuth::None,
                proxy: pimalaya_stream::proxy::Proxy::None,
            }),
            #[cfg(feature = "smtp")]
            smtp: None,
            throttle: Arc::new(Throttle::new("caldav")),
            downloaded: Arc::new(AtomicU64::new(0)),
        };
        (Pool::of(account, Client::Dav(Box::new(client))), wire)
    }

    /// The blobs of a store holding the task's body, and its hash.
    fn stored(dir: &std::path::Path) -> (PimdirBlobStage, PimdirHash) {
        let stage = PimdirStore::open(dir).unwrap().blob_stage();
        let object = stage.stage_body(TODO.as_bytes()).unwrap();
        (stage, object.hash)
    }

    /// The create of the task into [`TARGET`], superseding member `t1.ics`
    /// of `caldav/tasks` synced at ETag `e1`.
    fn superseding(object: PimdirHash) -> PimdirChange {
        let collection = PimdirCollectionId(format!("caldav/{TARGET}"));
        PimdirChange::new(
            &collection,
            PimdirChangeKind::Add {
                handle: PimdirHandle("pending-1".into()),
                link_id: Some(PimdirLinkId("t1".into())),
                flags: PimdirFlags::default(),
                origin: None,
                supersedes: Some(PimdirSuperseded {
                    collection: PimdirCollectionId("caldav/tasks".into()),
                    handle: PimdirHandle("t1.ics".into()),
                    if_match: Some("e1".into()),
                }),
                object: Some(object),
            },
        )
    }

    /// Pushes `change` into [`TARGET`] through a remote over `pool`.
    fn push(
        pool: &mut Pool,
        blobs: PimdirBlobStage,
        change: PimdirChange,
    ) -> (PimdirPushResult, Vec<RefusedCreate>, Vec<RejectedPush>) {
        let mut remote = PimRemote::new(pool, blobs, "caldav");
        let collection = PimdirCollectionId(format!("caldav/{TARGET}"));
        let mut results = remote.push(&collection, vec![change]).unwrap();
        (
            results.remove(0),
            remote.take_refused(),
            remote.take_rejected(),
        )
    }

    /// Whether `request` carries the header line `line`, names compared
    /// without case.
    fn carries(request: &str, line: &str) -> bool {
        let line = line.to_ascii_lowercase();
        request
            .lines()
            .any(|header| header.to_ascii_lowercase() == line)
    }

    /// A task filed into another calendar keeping its `UID` is moved, then
    /// written over, so the `UID` never lives twice, which Fastmail refuses.
    #[test]
    fn a_superseding_create_is_delivered_by_a_move_then_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let (blobs, hash) = stored(dir.path());
        let (mut pool, wire) = caldav(vec![
            reply("201 Created", &[("ETag", "\"m1\"")]),
            reply("204 No Content", &[("ETag", "\"w1\"")]),
        ]);

        let (result, refused, rejected) = push(&mut pool, blobs, superseding(hash));

        assert_eq!(
            wire.lines(),
            [
                "MOVE /caldav/v2/alice%40g/tasks/t1.ics",
                &format!("PUT {TARGET}/t1.ics"),
            ]
        );
        let requests = wire.sent();
        assert!(carries(&requests[0], "if-match: \"e1\""), "{}", requests[0]);
        assert!(
            carries(
                &requests[0],
                &format!("destination: https://dav.example.org{TARGET}/t1.ics")
            ),
            "{}",
            requests[0]
        );
        assert!(carries(&requests[1], "if-match: \"m1\""), "{}", requests[1]);
        assert!(requests[1].ends_with(TODO), "the stored body is written");
        assert_eq!(result.outcome, PimdirPushOutcome::Accepted);
        assert_eq!(result.handle.as_str(), "pending-1");
        assert_eq!(
            result.assigned.as_ref().map(PimdirHandle::as_str),
            Some("t1.ics")
        );
        assert_eq!(result.revision.as_deref(), Some("w1"));
        assert!(refused.is_empty() && rejected.is_empty());
    }

    /// A move answered with no ETag has the body written unconditionally.
    #[test]
    fn a_move_answering_no_etag_is_written_over_unconditionally() {
        let dir = tempfile::tempdir().unwrap();
        let (blobs, hash) = stored(dir.path());
        let (mut pool, wire) = caldav(vec![
            reply("201 Created", &[]),
            reply("204 No Content", &[("ETag", "\"w1\"")]),
        ]);

        let (result, _, _) = push(&mut pool, blobs, superseding(hash));

        let requests = wire.sent();
        assert!(requests[1].starts_with("PUT "), "{}", requests[1]);
        assert!(
            !requests[1].to_ascii_lowercase().contains("\r\nif-match:"),
            "{}",
            requests[1]
        );
        assert!(
            !requests[1]
                .to_ascii_lowercase()
                .contains("\r\nif-none-match:"),
            "a write over the moved member, not a create: {}",
            requests[1]
        );
        assert_eq!(result.outcome, PimdirPushOutcome::Accepted);
        assert_eq!(result.revision.as_deref(), Some("w1"));
    }

    /// A server with no `MOVE` (Google answers 404) has the create
    /// uploaded instead, as without a superseded member.
    #[test]
    fn a_server_without_move_has_the_create_uploaded() {
        for status in [
            "404 Not Found",
            "405 Method Not Allowed",
            "501 Not Implemented",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (blobs, hash) = stored(dir.path());
            let (mut pool, wire) = caldav(vec![
                reply(status, &[]),
                reply("201 Created", &[("ETag", "\"n1\"")]),
            ]);

            let (result, _, rejected) = push(&mut pool, blobs, superseding(hash));

            assert_eq!(
                wire.lines(),
                [
                    "MOVE /caldav/v2/alice%40g/tasks/t1.ics",
                    &format!("PUT {TARGET}/t1.ics"),
                ],
                "{status}"
            );
            assert!(carries(&wire.sent()[1], "if-none-match: *"));
            assert_eq!(result.outcome, PimdirPushOutcome::Accepted, "{status}");
            assert_eq!(result.revision.as_deref(), Some("n1"));
            assert!(rejected.is_empty(), "{status}");
        }
    }

    /// A move refused for the identity rejects the create as a refused upload
    /// does, uploading nothing after.
    ///
    /// A duplicate `UID` is named as one, a moved source member (412) as a
    /// rejected move.
    #[test]
    fn a_move_refused_for_its_identity_rejects_the_create() {
        let refusal = "<d:error xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
                       <c:no-uid-conflict/></d:error>";
        let dir = tempfile::tempdir().unwrap();
        let (blobs, hash) = stored(dir.path());
        let (mut pool, wire) = caldav(vec![answer(
            "403 Forbidden",
            &[("Content-Type", "application/xml")],
            refusal,
        )]);

        let (result, refused, rejected) = push(&mut pool, blobs, superseding(hash));

        assert_eq!(wire.lines().len(), 1);
        assert_eq!(result.outcome, PimdirPushOutcome::Rejected);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].uid, "t1");
        assert_eq!(refused[0].collection, TARGET);
        assert!(rejected.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let (blobs, hash) = stored(dir.path());
        let (mut pool, wire) = caldav(vec![reply("412 Precondition Failed", &[])]);

        let (result, refused, rejected) = push(&mut pool, blobs, superseding(hash));

        assert_eq!(wire.lines().len(), 1);
        assert_eq!(result.outcome, PimdirPushOutcome::Rejected);
        assert!(refused.is_empty());
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].action, "move");
    }

    /// A create refused as it stands (a status naming the request or a failed
    /// precondition) is `Refused` with the server's text, no rejection.
    ///
    /// The engine holds it (pimdir SYNC §4, §5). A stale base (409, 412) and a
    /// quota stay `Rejected`, pushed again by the next run.
    #[test]
    fn a_create_refused_as_it_stands_is_refused_not_rejected() {
        let error = |body: &str| {
            format!(
                "<d:error xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{body}</d:error>"
            )
        };
        let xml = [("Content-Type", "application/xml")];
        let cases = [
            ("400 Bad Request", String::new(), true),
            ("403 Forbidden", error("<c:valid-calendar-data/>"), true),
            ("409 Conflict", String::new(), false),
            ("412 Precondition Failed", String::new(), false),
            ("403 Forbidden", error("<d:quota-not-exceeded/>"), false),
            ("507 Insufficient Storage", String::new(), false),
        ];

        for (status, body, refused) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (blobs, hash) = stored(dir.path());
            let (mut pool, wire) = caldav(vec![answer(status, &xml, &body)]);
            let collection = PimdirCollectionId(format!("caldav/{TARGET}"));
            let add = PimdirChange::new(
                &collection,
                PimdirChangeKind::Add {
                    handle: PimdirLinkId("t1".into()).provisional(),
                    link_id: Some(PimdirLinkId("t1".into())),
                    flags: PimdirFlags::default(),
                    origin: None,
                    supersedes: None,
                    object: Some(hash),
                },
            );

            let (result, _, rejected) = push(&mut pool, blobs, add);

            assert_eq!(wire.lines().len(), 1, "{status}");
            match result.outcome {
                PimdirPushOutcome::Refused { reason } => {
                    assert!(refused, "{status} {body}: refused");
                    assert!(reason.contains(&status[..3]), "{reason}");
                    assert!(rejected.is_empty(), "{status}");
                }
                PimdirPushOutcome::Rejected => {
                    assert!(!refused, "{status} {body}: rejected");
                    assert_eq!(rejected.len(), 1, "{status}");
                }
                outcome => panic!("{status}: {outcome:?}"),
            }
        }
    }

    /// The superseded member's delete comes after the move took it along:
    /// a 404 is the delete done (pimdir SYNC §4).
    #[test]
    fn a_remove_of_a_member_already_gone_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let (blobs, _) = stored(dir.path());
        let (mut pool, _) = caldav(vec![reply("404 Not Found", &[])]);
        let collection = PimdirCollectionId("caldav/tasks".into());
        let change = PimdirChange::new(
            &collection,
            PimdirChangeKind::Remove {
                handle: PimdirHandle("t1.ics".into()),
                to: None,
                link_id: None,
                if_match: Some("e1".into()),
            },
        );

        let mut remote = PimRemote::new(&mut pool, blobs, "caldav");
        let results = remote.push(&collection, vec![change]).unwrap();

        assert_eq!(results[0].outcome, PimdirPushOutcome::Accepted);
        assert!(remote.take_rejected().is_empty());
    }
}

#[cfg(all(test, any(feature = "carddav", feature = "caldav")))]
mod hydrate_tests {
    use io_pimdir::client::PimdirStore;

    use super::*;
    use crate::{
        dav::client::{DavClient, DavKind},
        scripted::{answer, reply},
    };

    /// A multiget answering one member's row with `status`, then the lone
    /// reads `lone` answers, over a one-member batch.
    fn hydrate_one(status: &str, lone: Vec<String>) -> (Hydrated, usize) {
        let row = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <d:multistatus xmlns:d=\"DAV:\"><d:response>\
             <d:href>/caldav/v2/alice%40g/tasks/t1.ics</d:href>\
             <d:status>HTTP/1.1 {status}</d:status>\
             </d:response></d:multistatus>"
        );
        let mut script = vec![answer(
            "207 Multi-Status",
            &[("Content-Type", "application/xml")],
            &row,
        )];
        script.extend(lone);
        let (client, wire) = DavClient::scripted(DavKind::Cal, "/caldav/v2/alice%40g/", script);
        let mut client = Client::Dav(Box::new(client));
        let dir = tempfile::tempdir().unwrap();
        let blobs = PimdirStore::open(dir.path()).unwrap().blob_stage();

        let handles = [PimdirHandle("t1.ics".into())];
        let hydrated = hydrate_batch(
            Kind::Ical,
            &mut client,
            "tasks",
            &handles,
            &|_| None,
            &blobs,
            None,
        )
        .unwrap();

        (hydrated, wire.lines().len())
    }

    /// A multiget answering a member 404 leaves it gone, owed nothing more
    /// and read no more alone.
    ///
    /// A member the server says is missing fails neither batch nor collection.
    #[test]
    fn a_member_a_multiget_answers_missing_is_gone() {
        let (hydrated, requests) = hydrate_one("404 Not Found", Vec::new());

        assert_eq!(requests, 1);
        assert!(hydrated.items.is_empty());
        assert_eq!(hydrated.gone, [PimdirHandle("t1.ics".into())]);
    }

    /// A member a multiget could not read for another reason is read
    /// alone, which tells what it is: gone when that read answers 404.
    #[test]
    fn a_member_a_multiget_could_not_read_is_read_alone() {
        let lone = vec![reply("404 Not Found", &[])];
        let (hydrated, requests) = hydrate_one("403 Forbidden", lone);

        assert_eq!(requests, 2);
        assert!(hydrated.items.is_empty());
        assert_eq!(hydrated.gone, [PimdirHandle("t1.ics".into())]);
    }

    /// A batch whose hrefs carry escapes io-webdav decodes, or raw bytes,
    /// finds each body under its handle in the one multiget, none read alone.
    #[test]
    fn a_batch_of_served_hrefs_finds_each_body() {
        let handles = ["a%20b.ics", "r%C3%A9union%201.ics", "raw réunion.ics"];
        let rows: String = handles
            .iter()
            .map(|handle| {
                format!(
                    "<d:response><d:href>/dav/cal/My%20Cal/{handle}</d:href>\
                     <d:propstat><d:prop><d:getetag>\"e1\"</d:getetag>\
                     <c:calendar-data>BEGIN:VCALENDAR</c:calendar-data>\
                     </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>\
                     </d:response>"
                )
            })
            .collect();
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
             {rows}</d:multistatus>"
        );
        let script = vec![answer(
            "207 Multi-Status",
            &[("Content-Type", "application/xml")],
            &xml,
        )];
        let (client, wire) = DavClient::scripted(DavKind::Cal, "/dav/cal/", script);
        let mut client = Client::Dav(Box::new(client));
        let dir = tempfile::tempdir().unwrap();
        let blobs = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let handles = handles.map(|handle| PimdirHandle(handle.into()));

        let hydrated = hydrate_batch(
            Kind::Ical,
            &mut client,
            "My%20Cal",
            &handles,
            &|_| None,
            &blobs,
            None,
        )
        .unwrap();

        let found: Vec<&PimdirHandle> = hydrated.items.iter().map(|item| &item.handle).collect();
        assert_eq!(found, handles.iter().collect::<Vec<_>>());
        assert!(hydrated.gone.is_empty());
        assert_eq!(wire.lines(), ["REPORT /dav/cal/My%20Cal/"]);
    }
}

#[cfg(all(test, feature = "imap"))]
mod imap_hydrate_tests {
    use std::sync::atomic::Ordering;

    use io_pimdir::client::PimdirStore;
    use pimalaya_stream::tls::Tls;

    use super::*;
    use crate::imap::{
        client::ImapClient,
        fake::{FakeFault, FakeImap, FakeMailbox, FakeMessage},
    };

    /// A server holding the messages 1 and 2, its next fetch of whole
    /// bodies meeting `fault`.
    fn server(fault: Option<FakeFault>) -> FakeImap {
        let message = |uid, id: &str| FakeMessage {
            uid,
            flags: Vec::new(),
            message_id: id.to_owned(),
        };
        let server = FakeImap::start(
            FakeMailbox {
                uid_validity: 1,
                highest_mod_seq: 1,
                messages: vec![message(1, "a@x"), message(2, "b@x")],
                states_exists: true,
            },
            false,
        );
        if let Some(fault) = fault {
            server.break_next_body_fetch(fault);
        }
        server
    }

    /// The bodies of the messages 1 and 2 as `server` hands them over, by
    /// handle, each named by the identity its body states.
    fn hydrated(server: &FakeImap) -> Vec<(String, String)> {
        let client = ImapClient::connect(&server.url, &Tls::default(), false, None).unwrap();
        let mut client = Client::Imap(Box::new(client));
        let dir = tempfile::tempdir().unwrap();
        let blobs = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let handles = [PimdirHandle("1".into()), PimdirHandle("2".into())];

        let hydrated = hydrate_batch(
            Kind::Mail,
            &mut client,
            "INBOX",
            &handles,
            &|_| None,
            &blobs,
            None,
        )
        .unwrap();
        assert!(hydrated.gone.is_empty(), "{:?}", hydrated.gone);

        let mut bodies: Vec<(String, String)> = hydrated
            .items
            .into_iter()
            .map(|item| (item.handle.0, item.link_id.0))
            .collect();
        bodies.sort();
        bodies
    }

    /// A batch failing mid-answer leaves the rest unread on its connection.
    ///
    /// Read one by one there, the bodies would be the leftovers, each under
    /// another message's handle.
    #[test]
    fn a_batch_failing_mid_answer_is_read_again_on_a_new_connection() {
        let expected = hydrated(&server(None));
        assert_eq!(expected.len(), 2);

        let broken = server(Some(FakeFault::RepeatBody));
        assert_eq!(hydrated(&broken), expected);
        assert_eq!(broken.connections.load(Ordering::SeqCst), 2);
    }

    /// A connection lost under a batch is opened again for its bodies.
    #[test]
    fn a_batch_losing_its_connection_is_read_again_on_a_new_one() {
        let expected = hydrated(&server(None));

        let broken = server(Some(FakeFault::HangUp));
        assert_eq!(hydrated(&broken), expected);
        assert_eq!(broken.connections.load(Ordering::SeqCst), 2);
    }

    /// A batch the server refuses was answered whole: its bodies are read
    /// one by one on the connection it stands on.
    #[test]
    fn a_refused_batch_is_read_one_by_one_on_its_connection() {
        let expected = hydrated(&server(None));

        let refusing = server(Some(FakeFault::Refuse));
        assert_eq!(hydrated(&refusing), expected);
        assert_eq!(refusing.connections.load(Ordering::SeqCst), 1);
        assert_eq!(refusing.sent("UID FETCH").len(), 3);
    }
}

#[cfg(all(test, feature = "msgraph"))]
mod graph_push_tests {
    use std::sync::{Arc, atomic::AtomicU64};

    use io_pimdir::client::PimdirStore;
    use pimalaya_stream::tls::Tls;
    use secrecy::SecretString;

    use super::*;
    use crate::{
        account::{MsgraphAccount, SourceAccount, SourceAccountBackend},
        msgraph::client::{GraphClient, GraphKind, SeriesClips, SizeHints},
        scripted::Step,
        throttle::Throttle,
    };

    /// A move keyed by a minted key is one Graph move stating its new id.
    ///
    /// Stating none, its create waited for a listing no minted key lands
    /// on, and the next push uploaded it as MIME, refused outside Drafts.
    #[test]
    fn a_graph_move_states_the_handle_it_gave_its_member() {
        let (client, server) = GraphClient::scripted(
            vec![vec![Step::ok(serde_json::json!({ "id": "m1-moved" }))]],
            &[("live", "id-live"), ("Deleted Items", "id-trash")],
        );
        let account = SourceAccount {
            backend: SourceAccountBackend::Msgraph(MsgraphAccount {
                kind: GraphKind::Mail,
                token: SecretString::from(String::from("token")),
                user_id: String::from("me"),
                tls: Tls::default(),
                sizes: SizeHints::default(),
                clips: SeriesClips::default(),
                proxy: pimalaya_stream::proxy::Proxy::None,
            }),
            #[cfg(feature = "smtp")]
            smtp: None,
            throttle: Arc::new(Throttle::new("msgraph")),
            downloaded: Arc::new(AtomicU64::new(0)),
        };
        let mut pool = Pool::of(account, Client::Msgraph(Box::new(client)));
        let dir = tempfile::tempdir().unwrap();
        let blobs = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let collection = PimdirCollectionId::from("msgraph-mail/live");
        let change = PimdirChange::new(
            &collection,
            PimdirChangeKind::Remove {
                handle: PimdirHandle("m1".into()),
                to: Some(PimdirCollectionId::from("msgraph-mail/Deleted Items")),
                link_id: None,
                if_match: None,
            },
        );

        let mut remote = PimRemote::new(&mut pool, blobs, "msgraph-mail");
        let result = remote.push(&collection, vec![change]).unwrap().remove(0);

        assert_eq!(result.outcome, PimdirPushOutcome::Accepted);
        assert!(result.relocated);
        assert_eq!(result.assigned, Some(PimdirHandle("m1-moved".into())));
        assert_eq!(server.lines(), ["POST /v1.0/me/messages/m1/move"]);
    }
}
