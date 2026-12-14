//! # Side sync
//!
//! One side's run of the engine, rekeying a renumbered collection, and the
//! conflicts it leaves, resolved or merged.

use crate::sync::driver::*;

/// Runs one side's sync, rekeying the collection first when its listing
/// found the source renumbered every member (pimdir SYNC §4, §8).
///
/// The rekey carries placements to the new handles by link id, the sync runs
/// again and reports the rekey's added members first; a failed or parked rekey
/// writes nothing. Also answers whether `pager` paused it.
pub(super) fn sync_side_rebuilding(
    collection: &str,
    ctx: &mut SourceCtx,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
    push: bool,
    mut pager: Option<&mut dyn Pager>,
) -> Result<(PimdirSyncReport, bool)> {
    let first = pager.as_mut().map(|pager| &mut **pager as &mut dyn Pager);
    let synced = match sync_side(collection, ctx, store, blobs, push, first) {
        Err(err) if err.downcast_ref::<Renumbered>().is_some() => {
            info!("handles of {collection} were renumbered, rebuilding the collection");
            let rekey = rebuild_collection(collection, ctx, store, blobs)?;
            if let Some(parked) = rekey.parked {
                warn!(
                    "rebuilding {collection} would drop {} of {} items, parked",
                    parked.absent, parked.bound
                );
                ctx.noted.park(collection, parked, true);
                return Ok((PimdirSyncReport::default(), false));
            }
            let generation = store
                .generation(collection)
                .with_context(|| format!("Read the generation of {collection}"))?
                .context("Rekey completed without a write")?;
            info!(
                "{collection} rebuilt under generation {generation}: {} carried, {} pulled, {} pending dropped",
                rekey.rekeyed, rekey.pulled, rekey.dropped
            );
            let (mut report, paused) = sync_side(collection, ctx, store, blobs, push, pager)?;
            report.events.splice(0..0, rekey.events);
            Ok((report, paused))
        }
        synced => synced,
    }?;
    ctx.noted.note(collection, &synced.0);
    Ok(synced)
}

/// Marks a sync whose listing found the source renumbered every member, which
/// a rekey of the collection settles before it is listed again.
#[derive(Debug)]
struct Renumbered;

impl fmt::Display for Renumbered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The source renumbered the collection")
    }
}

/// Drives the engine's rekey, returning its report.
///
/// Every old handle drops as `Rekeyed`, so the generation bump commits with
/// what voided the cached ids (pimdir SYNC §8). A listing leaving most items
/// out parks it, nothing written, unless the run accepts absences.
fn rebuild_collection(
    collection: &str,
    ctx: &mut SourceCtx,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
) -> Result<PimdirRekeyReport> {
    let rekey = PimdirRekey::new(collection.to_string()).accept_absences(ctx.accept_absences);
    let mut remote =
        PimRemote::new(&mut ctx.pool, blobs.clone(), ctx.namespace.clone()).with_capped(ctx.capped);
    let rebuilt =
        run_verb(store, &mut remote, rekey).with_context(|| format!("Rebuild {collection}"));
    ctx.noted.truncated.extend(remote.take_truncated());
    ctx.noted.errored.extend(remote.take_errored());
    rebuilt
}

/// The `sync` verb one side runs, under options stated whole.
///
/// Being hub-bound fixes the delete disposition: a refused delete is held, not
/// reverted. Reverting says "this source still holds the member", and an add
/// beats a delete, so a side taking no deletes would resurrect on both sides.
pub(super) fn sync_verb_with(
    collection: &str,
    opts: PimdirSyncOptions,
    scope_bound: bool,
) -> PimdirSync {
    PimdirSync::new(collection.to_string(), opts)
        .beside_other_sources(true)
        .scope_bound(scope_bound)
}

/// Runs one side's `sync` against its server and returns its report, and
/// whether `pager` paused it.
///
/// The refusals and rejections it met are kept even when the pass fails: a
/// later failure does not unlearn what the run saw.
pub(super) fn sync_side(
    collection: &str,
    ctx: &mut SourceCtx,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
    push: bool,
    pager: Option<&mut dyn Pager>,
) -> Result<(PimdirSyncReport, bool)> {
    let bound = store
        .load(
            &PimdirCollectionId(collection.to_string()),
            &PimdirLoadSelection::All,
        )
        .map(Bound::from_loaded)
        .map_err(|err| anyhow!("Load {collection} error: {err}"))?;
    let verb = sync_verb_with(
        collection,
        ctx.sync_options(push),
        ctx.pool.primary().scope_bound(),
    )
    .heads(ctx.pool.primary().heads());
    let mut remote = PimRemote::new(&mut ctx.pool, blobs.clone(), ctx.namespace.clone())
        .with_bound(collection, bound)
        .with_bodies(!ctx.dry_run)
        .with_capped(ctx.capped);
    let report = run_verb_paged(store, &mut remote, verb, pager);
    let renumbered = remote.rekey_asked();
    let refused = remote.take_refused();
    let rejected = remote.take_rejected();
    ctx.refused.extend(refused);
    ctx.rejected.extend(rejected);
    ctx.noted.truncated.extend(remote.take_truncated());
    ctx.noted.errored.extend(remote.take_errored());

    let report = match report {
        Err(err) if renumbered => Err(err.context(Renumbered)),
        report => report,
    };
    let (report, paused) =
        match report.with_context(|| format!("Sync {} {collection}", ctx.name))? {
            Paged::Done(report) => (report, false),
            Paged::Paused(verb) => (verb.report().clone(), true),
        };

    let wire = wire_name(&ctx.namespace, collection);
    let unnamed = unnamed_creates(&report, wire, &ctx.rejected, &ctx.refused);
    ctx.rejected.extend(unnamed);

    Ok((report, paused))
}

/// The creates the engine says the server rejected (pimdir SYNC §5) that no
/// recorded rejection or refusal names, each as a rejected `create`.
///
/// None today, the connector naming every rejection; it keeps a create a
/// later path rejects silently from being pushed for ever unreported.
pub(super) fn unnamed_creates(
    report: &PimdirSyncReport,
    collection: &str,
    rejected: &[RejectedPush],
    refused: &[RefusedCreate],
) -> Vec<RejectedPush> {
    report
        .rejected_creates
        .iter()
        .filter(|handle| {
            let named = |c: &str, h: &str| c == collection && h == handle.as_str();
            !rejected.iter().any(|r| named(&r.collection, &r.handle))
                && !refused.iter().any(|r| named(&r.collection, &r.handle))
        })
        .map(|handle| RejectedPush {
            collection: collection.to_string(),
            handle: handle.0.clone(),
            action: "create",
            failure: Failure::new("the server rejected it, giving no reason"),
        })
        .collect()
}

/// The collections the store calls settled for a source, read once a run
/// and again only once a pull or a push of the run changed the store.
#[derive(Default)]
pub(super) struct Settled {
    collections: Mutex<HashSet<String>>,
    stale: AtomicBool,
}

impl Settled {
    /// The set as `store` holds it now.
    pub(super) fn read(store: &PimdirSourceStore) -> Result<Self> {
        Ok(Self {
            collections: Mutex::new(settled_set(store)?),
            stale: AtomicBool::new(false),
        })
    }

    /// Notes a pull or a push that changed the store, which may unsettle
    /// another collection than its own: the next answer reads the set again.
    pub(super) fn changed(&self) {
        self.stale.store(true, Ordering::SeqCst);
    }

    /// Whether a side owes `collection` no push pass: it writes nothing
    /// back, or its pull was quiet and the store calls it settled.
    ///
    /// A settled collection derives nothing from a listing naming nothing
    /// new (pimdir SYNC §5), so its push pass would only list it again.
    pub(super) fn owes_no_push(
        &self,
        collection: &str,
        ctx: &SourceCtx,
        store: &PimdirSourceStore,
        quiet: bool,
    ) -> Result<bool> {
        self.owes_nothing(collection, ctx.writable(), quiet, || settled_set(store))
    }

    /// [`Self::owes_no_push`] for a side that is `writable` or not, reading
    /// the set again through `read` once a change made it stale.
    fn owes_nothing(
        &self,
        collection: &str,
        writable: bool,
        quiet: bool,
        read: impl FnOnce() -> Result<HashSet<String>>,
    ) -> Result<bool> {
        if !writable {
            return Ok(true);
        }
        if !quiet {
            return Ok(false);
        }
        let mut collections = self
            .collections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.stale.swap(false, Ordering::SeqCst) {
            *collections = read()?;
        }
        Ok(collections.contains(collection))
    }
}

/// Whether a pull pass left its collection as it found it: nothing pulled,
/// pushed, refused or conflicted, no event, nothing parked or waiting.
pub(super) fn quiet(report: &PimdirSyncReport) -> bool {
    report.pulled == 0
        && report.pushed == 0
        && report.conflicts == 0
        && report.rejected == 0
        && report.refused == 0
        && report.refreshed == 0
        && report.unanswered == 0
        && report.parked.is_none()
        && report.events.is_empty()
        && report.waiting.is_empty()
        && report.rejected_creates.is_empty()
}

/// Whether a reconcile round of both sides of a pair left the collection
/// as it found it: each side's pass quiet, `resolved` conflicts none.
pub(super) fn pair_quiet(
    left: &PimdirSyncReport,
    right: &PimdirSyncReport,
    resolved: usize,
) -> bool {
    quiet(left) && quiet(right) && resolved == 0
}

/// The collections the store calls settled for its source (pimdir SYNC §5).
///
/// Read once a run, and again only after a change ([`Settled`]): a read a
/// collection grew with their square.
pub(super) fn settled_set(store: &PimdirSourceStore) -> Result<HashSet<String>> {
    let settled = store
        .settled_collections()
        .map_err(pimdir_error)
        .context("Read the settled collections")?;
    Ok(settled.into_iter().map(|(id, _)| id.0).collect())
}

/// One side's placements the engine left marked conflicted in `collection`.
pub(super) fn conflicted_placements(
    store: &PimdirSourceStore,
    collection: &str,
    source: &str,
) -> Result<Vec<PimdirPlacement>> {
    Ok(load_side(store, collection)
        .with_context(|| format!("Load {source} {collection}"))?
        .into_iter()
        .filter(|placement| placement.status == PimdirStatus::Conflict)
        .collect())
}

/// The handles of the side's bindings in conflict of their own in `collection`.
///
/// A placement projects `Conflict` for its item's conflict too (pimdir SYNC
/// §9), which no fetch of the side's body settles.
pub(super) fn binding_conflicts(
    store: &PimdirSourceStore,
    collection: &str,
) -> Result<HashSet<PimdirHandle>> {
    let conflicts = store
        .list_conflicts(store.account())
        .with_context(|| format!("List the conflicts of {collection}"))?;
    Ok(conflicts
        .into_iter()
        .filter(|conflict| conflict.collection == collection)
        .filter(|conflict| conflict.source.0 == store.source())
        .map(|conflict| conflict.handle)
        .collect())
}

/// The items of `collection` in conflict of their own: two endpoints
/// disagreeing, the collection's divergence (pimdir SYNC §9).
pub(super) fn item_conflicts(
    store: &PimdirSourceStore,
    collection: &str,
) -> Result<Vec<PimdirItemConflict>> {
    let conflicts = store
        .list_item_conflicts(store.account())
        .with_context(|| format!("List the item conflicts of {collection}"))?;
    Ok(conflicts
        .into_iter()
        .filter(|conflict| conflict.collection == collection)
        .collect())
}

/// Merges what nobody disagreed about, leaving parked only what needs a person.
///
/// Most divergence is not disagreement, as the base proves; the remote body is
/// fetched first, never merged against nothing. A side the store decides gets
/// its body restated instead, the pushing pass never revisiting the conflict.
pub(super) fn resolve_conflicts(
    collection: &str,
    ctx: &mut SourceCtx,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
    store_dir: &Path,
    dry_run: bool,
) -> Result<usize> {
    if dry_run {
        return Ok(0);
    }

    let parked = conflicted_placements(store, collection, &ctx.name)?;
    if parked.is_empty() {
        return Ok(0);
    }

    if ctx.authority == Authority::Store {
        let options = ctx.upgrade_options();
        let mut remote = PimRemote::new(&mut ctx.pool, blobs.clone(), ctx.namespace.clone());
        let overruled = &mut ctx.noted.overruled;
        return keep_store_bodies(
            collection,
            &ctx.name,
            store,
            blobs,
            &mut remote,
            options,
            overruled,
        );
    }

    debug!("merge {} conflicted item(s) in {collection}", parked.len());

    let diverged = binding_conflicts(store, collection)?;
    let item_read: HashSet<PimdirLinkId> = item_conflicts(store, collection)?
        .into_iter()
        .filter(|conflict| conflict.conflict_object.is_some())
        .map(|conflict| conflict.link_id)
        .collect();
    let wanted: Vec<PimdirHandle> = parked
        .iter()
        .filter(|placement| placement.conflict_object.is_none())
        .filter(|placement| {
            diverged.contains(&placement.handle)
                || placement
                    .link_id
                    .as_ref()
                    .is_none_or(|link_id| !item_read.contains(link_id))
        })
        .map(|placement| placement.handle.clone())
        .collect();

    if !wanted.is_empty() {
        let options = ctx.upgrade_options();
        let bound = store
            .load(
                &PimdirCollectionId(collection.to_string()),
                &PimdirLoadSelection::All,
            )
            .map(Bound::from_loaded)
            .map_err(|err| anyhow!("Load {collection} error: {err}"))?;
        let mut remote = PimRemote::new(&mut ctx.pool, blobs.clone(), ctx.namespace.clone())
            .with_bound(collection, bound);
        let upgrade =
            PimdirUpgrade::new(collection.to_string(), wanted, PimdirTier::Full).options(options);
        let upgraded = run_verb(store, &mut remote, upgrade)
            .with_context(|| format!("Fetch the diverging bodies of {} {collection}", ctx.name))?;
        ctx.noted.note_events(collection, &upgraded.events);
    }

    let kind = resolve_kind(&mut ctx.pool);

    let noted = &mut ctx.noted;
    merge_conflicts(collection, kind, &ctx.name, store, blobs, store_dir, noted)
}

/// Settles every divergence of a side the store decides on the store's body.
///
/// The edit overrules (pimdir SYNC §7) as `conflict resolve --prefer-local`
/// does, each discarded body kept as a retained item noted in `overruled`. The
/// store overrules no unread body, so it is fetched first or stays parked.
pub(super) fn keep_store_bodies<R: PimdirRemote<Error = anyhow::Error>>(
    collection: &str,
    source: &str,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
    remote: &mut R,
    options: PimdirUpgradeOptions,
    overruled: &mut Vec<(String, PimdirHandle, PimdirLinkId)>,
) -> Result<usize> {
    let unread: Vec<PimdirHandle> = conflicted_placements(store, collection, source)?
        .into_iter()
        .filter(|placement| placement.conflict_object.is_none())
        .map(|placement| placement.handle)
        .collect();
    let fetched = fetch_diverging(collection, source, store, remote, options, unread.clone())?;
    note_overruled(overruled, collection, fetched.events);

    let parked = conflicted_placements(store, collection, source)?;
    let mut kept = unread
        .iter()
        .filter(|handle| !parked.iter().any(|placement| &placement.handle == *handle))
        .count();

    for placement in parked {
        let handle = placement.handle;
        let name = handle.0.clone();

        let Some(hash) = placement.object else {
            debug!("conflicted item {name} in {collection} holds no body to keep");
            continue;
        };
        let Some(body) = blobs
            .blobs()
            .get(&hash)
            .with_context(|| format!("Read the body of {name} in {collection}"))?
        else {
            debug!("the body of the conflicted item {name} in {collection} is not in the store");
            continue;
        };

        let edit = PimdirMutation::Edit {
            handle: handle.clone(),
            object: PimdirObject {
                hash: hash.clone(),
                size: body.len(),
            },
            body,
            summary: None,
            sort_key: None,
            if_match: Some(hash),
            overrule: true,
            resolves: None,
        };

        let mutated = match store.mutate(collection, edit.clone()) {
            Err(PimdirRunError::Store(PimdirError::Unread { .. })) if !unread.contains(&handle) => {
                let fetched =
                    fetch_diverging(collection, source, store, remote, options, vec![handle])?;
                note_overruled(overruled, collection, fetched.events);
                store.mutate(collection, edit)
            }
            mutated => mutated,
        };

        let mutated = match mutated {
            Ok(mutated) => mutated,
            Err(PimdirRunError::Store(PimdirError::Unread { .. })) => {
                debug!("the diverging body of {name} in {collection} is still unread, left parked");
                continue;
            }
            Err(PimdirRunError::Store(err)) => {
                let context = format!("Keep the store's body of {name} in {collection}");
                return Err(pimdir_error(err).context(context));
            }
            Err(PimdirRunError::Coroutine(err)) => {
                let context = format!("Keep the store's body of {name} in {collection}");
                return Err(mutate_error(err).context(context));
            }
            Err(PimdirRunError::Remote(never)) => match never {},
        };

        note_overruled(overruled, collection, mutated.events);

        kept += 1;
    }

    if kept > 0 {
        debug!("kept the store's body over {kept} divergence(s) in {collection}");
    }

    Ok(kept)
}

/// Notes the bodies `events` say a policy kept and did not adopt.
fn note_overruled(
    overruled: &mut Vec<(String, PimdirHandle, PimdirLinkId)>,
    collection: &str,
    events: Vec<PimdirSyncEvent>,
) {
    for event in events {
        if let PimdirSyncEvent::Overruled { handle, link_id } = event {
            overruled.push((collection.to_string(), handle, link_id));
        }
    }
}

/// Fetches the diverging bodies of `handles`, held as wanted only.
///
/// A settle over them then keeps what it discards; the fetch settles what it
/// reads under `options` (pimdir SYNC §6).
pub(super) fn fetch_diverging<R: PimdirRemote<Error = anyhow::Error>>(
    collection: &str,
    source: &str,
    store: &mut PimdirSourceStore,
    remote: &mut R,
    options: PimdirUpgradeOptions,
    handles: Vec<PimdirHandle>,
) -> Result<PimdirUpgradeReport> {
    if handles.is_empty() {
        return Ok(PimdirUpgradeReport::default());
    }

    debug!(
        "fetch {} diverging body(ies) in {collection}",
        handles.len()
    );
    let upgrade =
        PimdirUpgrade::new(collection.to_string(), handles, PimdirTier::Full).options(options);
    run_verb(store, remote, upgrade)
        .with_context(|| format!("Fetch the diverging bodies of {source} {collection}"))
}

/// One divergence a run merges: a binding's or its item's own.
struct Divergence {
    /// The binding's handle, or the item's link id, for the log.
    name: String,
    link_id: PimdirLinkId,
    base: Option<PimdirHash>,
    local: Option<PimdirHash>,
    remote: Option<PimdirHash>,
}

/// The half of [`resolve_conflicts`] that reaches no server.
///
/// Stages each merge, the side's bindings' then the collection's items' own
/// (pimdir SYNC §9), as an owner's edit matched on the local body, judging it
/// by its own row: the drain's other rows of the account land in `noted`.
pub(super) fn merge_conflicts(
    collection: &str,
    kind: Kind,
    source: &str,
    store: &mut PimdirSourceStore,
    blobs: &PimdirBlobStage,
    store_dir: &Path,
    noted: &mut Noted,
) -> Result<usize> {
    let mut producer = PimdirProducer::open(store_dir, env!("CARGO_PKG_NAME"))
        .with_context(|| format!("Stage the merged conflicts of {collection}"))?;
    let mut staged = Vec::new();

    let mut diverged = Vec::new();
    for placement in conflicted_placements(store, collection, source)? {
        let handle = placement.handle.0.clone();
        let Some(link_id) = placement.link_id.clone() else {
            debug!("conflicted item {handle} in {collection} carries no link id yet");
            continue;
        };
        diverged.push(Divergence {
            name: handle,
            link_id,
            base: placement.base.and_then(|base| base.object),
            local: placement.object,
            remote: placement.conflict_object,
        });
    }
    for conflict in item_conflicts(store, collection)? {
        let base = crate::conflict::common_ancestor(
            store,
            collection,
            &conflict.link_id,
            conflict.object.as_ref(),
            conflict.conflict_object.as_ref(),
        )?;
        diverged.push(Divergence {
            name: conflict.link_id.0.clone(),
            link_id: conflict.link_id,
            base,
            local: conflict.object,
            remote: conflict.conflict_object,
        });
    }

    for divergence in diverged {
        let Divergence {
            name: handle,
            link_id,
            base,
            local,
            remote,
        } = divergence;

        let (Some(base_hash), Some(local_hash), Some(remote_hash)) = (base, local, remote) else {
            debug!("conflicted item {handle} in {collection} is missing a side to merge against");
            continue;
        };

        let read = |hash: &PimdirHash| -> Result<Option<Vec<u8>>> {
            blobs.blobs().get(hash).with_context(|| {
                format!(
                    "Read the body {} of {handle} in {collection}",
                    hash.as_str()
                )
            })
        };
        let (Some(base), Some(local), Some(remote)) =
            (read(&base_hash)?, read(&local_hash)?, read(&remote_hash)?)
        else {
            debug!("a body of the conflicted item {handle} in {collection} is not in the store");
            continue;
        };

        let body = match kind.merge(&base, &local, &remote) {
            Merged::Body(body) => body,
            Merged::Collided(fields) => {
                debug!("both sides changed {fields} field(s) of {handle} in {collection}");
                continue;
            }
            Merged::Unmergeable(why) => {
                debug!("cannot merge {handle} in {collection}: {why}");
                continue;
            }
        };

        let Some(seq) = store
            .seq_for_link(collection, &link_id.0)
            .with_context(|| format!("Resolve the id of {handle} in {collection}"))?
        else {
            debug!("conflicted item {handle} in {collection} has no row to update");
            continue;
        };

        let enqueued = producer
            .enqueue_with_body(collection, &body, |object| PimdirAction::Update {
                seq,
                object,
                if_match: Some(local_hash),
                resolves: Some(vec![remote_hash.clone()]),
            })
            .with_context(|| format!("Stage the merged body of {handle} in {collection}"))?;

        staged.push(enqueued.handle.id);
    }

    drop(producer);

    if staged.is_empty() {
        return Ok(0);
    }

    let mut drained = SyncOutput::default();
    drain_queues_into(store, &mut drained)
        .with_context(|| format!("Apply the merged conflicts of {collection}"))?;

    let mut merged = 0usize;
    for id in staged {
        let status = store
            .action_status(id)
            .map_err(pimdir_error)
            .with_context(|| format!("Read where the merge #{id} in {collection} stands"))?;
        match status {
            PimdirActionStatus::Applied { .. } => merged += 1,
            PimdirActionStatus::Parked { error, .. } => {
                warn!("merged conflict #{id} in {collection} parked: {error}");
            }
            _ => warn!("merged conflict #{id} in {collection} was left queued"),
        }
    }
    info!("merged and resolved {merged} conflict(s) in {collection}");

    let owners = collection_accounts(store);
    let account = owners.get(collection);
    let owned = |name: &str| account.is_some() && owners.get(name) == account;
    for mut entry in drained.drained {
        if entry.collection == collection {
            entry.applied = entry.applied.saturating_sub(merged);
        }
        if entry.applied > 0 && owned(&entry.collection) {
            noted.drained.push(entry);
        }
    }
    let overruled = drained.overruled.into_iter();
    noted
        .drained_overruled
        .extend(overruled.filter(|body| owned(&body.collection)));

    Ok(merged)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::sync::driver::reconcile::*;

    /// A set holding `collections`, read as fresh.
    fn settled(collections: &[&str]) -> Settled {
        let collections = collections.iter().map(|c| c.to_string()).collect();
        Settled {
            collections: Mutex::new(collections),
            stale: AtomicBool::new(false),
        }
    }

    /// A read of the settled set that fails the test.
    fn unread() -> Result<HashSet<String>> {
        panic!("the set is not read again")
    }

    /// A settled writable collection is listed once a run: a quiet pull
    /// owes it no push pass.
    ///
    /// A pull that moved anything owes one; a side writing nothing back never
    /// does.
    #[test]
    fn a_settled_collection_is_listed_once_a_run() {
        let pulled = PimdirSyncReport {
            pulled: 1,
            ..Default::default()
        };
        assert!(quiet(&PimdirSyncReport::default()));
        assert!(!quiet(&pulled));

        let set = settled(&["imap/INBOX"]);
        assert!(set.owes_nothing("imap/INBOX", true, true, unread).unwrap());
        assert!(!set.owes_nothing("imap/INBOX", true, false, unread).unwrap());
        assert!(!set.owes_nothing("imap/Sent", true, true, unread).unwrap());
        assert!(set.owes_nothing("imap/Sent", false, false, unread).unwrap());
    }

    /// A run reads the settled collections once, whatever the number of
    /// collections it spines, and again only after a change.
    ///
    /// Read once a collection, the read cost grew with their square.
    #[test]
    fn a_run_reads_the_settled_collections_once() {
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Ok(HashSet::from([String::from("imap/B")]))
        };
        let set = settled(&["imap/A", "imap/B", "imap/INBOX"]);

        for collection in ["imap/A", "imap/B", "imap/INBOX"] {
            assert!(set.owes_nothing(collection, true, true, read).unwrap());
        }
        assert_eq!(reads.get(), 0, "the set read at the start serves the run");

        set.changed();
        assert!(!set.owes_nothing("imap/A", true, true, read).unwrap());
        assert!(set.owes_nothing("imap/B", true, true, read).unwrap());
        assert_eq!(reads.get(), 1, "a change reads the set once more");
    }

    /// The pair twin: a collection both sides settled is listed once a
    /// run, only when both pulls were quiet and no conflict was resolved.
    #[test]
    fn a_settled_pair_collection_is_listed_once_a_run() {
        let quiet = PimdirSyncReport::default();
        let pushed = PimdirSyncReport {
            pushed: 1,
            ..Default::default()
        };
        assert!(pair_quiet(&quiet, &quiet, 0));
        assert!(!pair_quiet(&quiet, &pushed, 0));
        assert!(!pair_quiet(&pushed, &quiet, 0));
        assert!(!pair_quiet(&quiet, &quiet, 1));

        let [left, right] = [settled(&["imap/INBOX"]), settled(&["imap/INBOX"])];
        let owes_nothing = |set: &Settled| set.owes_nothing("imap/INBOX", true, true, unread);
        assert!(owes_nothing(&left).unwrap() && owes_nothing(&right).unwrap());
    }
}
