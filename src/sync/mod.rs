//! # Sync engine
//!
//! The [io-pimdir](https://github.com/pimalaya/io-pimdir) engine over its own
//! store, and the report a run prints ([`hunk`], [`report`]).
//!
//! One [`PimdirSourceStore`] handle per source over the same files: `load`
//! projects its view of the hub, `write` absorbs the engine's writes back,
//! so items, flags and deletions cross sources with no cross-merge. Sources
//! meet only inside the namespace of a hub collection id, their source id.

pub mod capability;
pub mod collection;
pub mod driver;
pub mod event;
pub mod hunk;
#[cfg(feature = "search")]
pub mod index;
pub mod invitation;
pub mod local;
pub mod progress;
pub mod remote;
pub mod report;
pub mod state;
pub mod storage;
pub mod submit;

use std::{convert::Infallible, fmt::Display, future::Future, pin::pin, sync::OnceLock};

use anyhow::{Result, anyhow};
use io_free::{
    buffer::ReadBufferNone,
    io::Io,
    pump::{Pump, PumpState},
};
use io_pimdir::{
    client::PimdirSourceStore,
    codec::{self, PimdirPayloadOutcome},
    collection::PimdirCollectionId,
    coroutine::{
        PimdirCollectionEnumerateParams, PimdirEngine, PimdirEngineOutput, PimdirEngineYield,
        PimdirRemoteOutput, PimdirRemoteYield,
    },
    hub::PimdirSourceId,
    placement::PimdirHandle,
    rekey::{PimdirRekeyReport, pimdir_rekey},
    remote::{PimdirEnumerated, PimdirListing, PimdirRemote},
    sync::{PimdirSyncParams, PimdirSyncReport, pimdir_sync},
    upgrade::{PimdirUpgradeParams, PimdirUpgradeReport, pimdir_upgrade},
};
use pimalaya_cli::signal::Shutdown;

/// The shutdown a sync polls, once `sync` installed it.
static SHUTDOWN: OnceLock<Shutdown> = OnceLock::new();

/// Makes the first SIGINT or SIGTERM ask the run to stop rather than end the
/// process, so it prints what it did (pimalaya-cli `signal::Shutdown`).
pub fn install_shutdown() -> Result<()> {
    if SHUTDOWN.get().is_none() {
        let _ = SHUTDOWN.set(Shutdown::install()?);
    }

    Ok(())
}

/// Whether a termination signal asked the run to stop.
///
/// The loops start no new collection, batch or account, and the account's
/// report reads as interrupted.
pub fn stopping() -> bool {
    SHUTDOWN.get().is_some_and(Shutdown::is_requested)
}

/// The pimdir source id of an endpoint, verbatim `<account>/<name>`
/// ([`crate::config::AccountConfig::namespaced`]).
///
/// The axis telling each source's bindings of one shared item apart; nothing
/// derived, so renaming a source or an account orphans its bindings rather
/// than quietly rebinding them.
pub fn source_id(name: &str) -> PimdirSourceId {
    PimdirSourceId(name.to_string())
}

/// Whether the payload of the queued intent `kind` states an integer `v`
/// this neverest holds no schema for (pimdir STORAGE §15.3).
///
/// Such a row is left pending and untouched for a neverest that knows the
/// version, never performed nor parked; a missing or non-integer `v` names
/// no version to wait for and is malformed instead.
pub fn states_unknown_version(kind: &str, payload: &str) -> bool {
    codec::payload_outcome(kind, payload) == PimdirPayloadOutcome::Unknown
}

/// Reconciles a collection with its remote ([`pimdir_sync`]).
///
/// `pager` is told each page that landed. The answer is the report, and
/// whether the pager paused the sync, the report then telling what landed.
pub fn run_sync<R>(
    store: &mut PimdirSourceStore,
    remote: &mut R,
    params: PimdirSyncParams,
    pager: Option<&mut dyn Pager>,
) -> Result<(PimdirSyncReport, bool)>
where
    R: PimdirRemote,
    R::Error: Display,
{
    let mut report = PimdirSyncReport::default();
    let verb = |io| pimdir_sync(io, params, &mut report);
    let done = run_verb(store, remote, verb, pager)?;
    Ok((report, done.is_none()))
}

/// Raises placements of a collection to a tier ([`pimdir_upgrade`]).
pub fn run_upgrade<R>(
    store: &mut PimdirSourceStore,
    remote: &mut R,
    params: PimdirUpgradeParams,
) -> Result<PimdirUpgradeReport>
where
    R: PimdirRemote,
    R::Error: Display,
{
    let verb = async |io| Ok::<_, Infallible>(pimdir_upgrade(io, params).await);
    let done = run_verb(store, remote, verb, None)?;
    Ok(done.expect("only a pager pauses a verb"))
}

/// Rebuilds a collection onto its new handles ([`pimdir_rekey`]).
pub fn run_rekey<R>(
    store: &mut PimdirSourceStore,
    remote: &mut R,
    collection: &str,
    accept_absences: bool,
) -> Result<PimdirRekeyReport>
where
    R: PimdirRemote,
    R::Error: Display,
{
    let verb = |io| pimdir_rekey(io, collection.into(), accept_absences);
    let done = run_verb(store, remote, verb, None)?;
    Ok(done.expect("only a pager pauses a verb"))
}

/// Whether a verb goes on listing, as its [`Pager`] answers at rest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rest {
    /// The listing asks for its next page.
    Go,
    /// The verb stops where it stands, every page it listed committed.
    ///
    /// The store holds what a kill there would leave, a round open at its
    /// cursor, which the next sync of the collection resumes.
    Pause,
}

/// Watches a verb's listing page by page.
///
/// Called where the store is at rest: no write of the verb is pending, and
/// nothing it loaded outlives the next page (the sync reloads what a page
/// names), so another verb may write the collection there.
pub trait Pager {
    /// The listing is about to ask for `next`, or the verb completed (`None`).
    ///
    /// `landed` names the committed page enumerated last; `resumed` is true
    /// once, before a round an earlier run left open (only such a round lists
    /// a head, pimdir SYNC §5); [`Rest::Pause`] stops the verb before it asks.
    fn at_rest(
        &mut self,
        store: &mut PimdirSourceStore,
        collection: &PimdirCollectionId,
        landed: Vec<PimdirHandle>,
        resumed: bool,
        next: Option<&PimdirListing>,
    ) -> Rest;

    /// The listing waits on the remote, the verb holding nothing.
    fn listing(&mut self);

    /// The remote answered, the verb about to take the page in.
    fn listed(&mut self);
}

/// Runs a verb over borrowed seams, `None` once `pager` paused it.
///
/// A page is written whole, its pushes settled, before the verb asks again,
/// so dropping it there leaves what a kill would. The verb counts as in
/// flight throughout (pimdir STORAGE §5).
fn run_verb<R, F, Fut, T, E>(
    store: &mut PimdirSourceStore,
    remote: &mut R,
    verb: F,
    mut pager: Option<&mut dyn Pager>,
) -> Result<Option<T>>
where
    R: PimdirRemote,
    R::Error: Display,
    F: FnOnce(Io<PimdirEngine>) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: Display,
{
    let _running = store.running();
    let verb = pin!(verb(Io::new()));
    let mut pump = Pump::<PimdirEngine, _, _>::new(verb, ReadBufferNone::default());
    let mut page: Option<(PimdirCollectionId, Vec<PimdirHandle>)> = None;
    let mut first = true;

    loop {
        let (request, answer) = match pump.resume() {
            PumpState::Yielded { request, answer } => (request, answer),
            PumpState::Complete(Ok(out)) => {
                if let (Some(pager), Some((collection, landed))) = (pager.as_deref_mut(), page) {
                    pager.at_rest(store, &collection, landed, false, None);
                }
                return Ok(Some(out));
            }
            PumpState::Complete(Err(err)) => {
                return Err(anyhow!("Offline engine error: {err}"));
            }
        };

        let request = match request {
            PimdirEngineYield::Store(request) => {
                let served = store
                    .serve(request)
                    .map_err(|err| anyhow!("Storage error: {err}"))?;
                answer.reply(PimdirEngineOutput::Store(served));
                continue;
            }
            PimdirEngineYield::Remote(request) => request,
        };

        answer.reply(PimdirEngineOutput::Remote(match request {
            PimdirRemoteYield::Enumerate(params) => {
                let PimdirCollectionEnumerateParams {
                    collection,
                    request,
                } = params;
                if let Some(pager) = pager.as_deref_mut() {
                    let resumed = first
                        && matches!(
                            request.listing,
                            PimdirListing::Round {
                                cursor: Some(_),
                                ..
                            } | PimdirListing::Head(_)
                        );
                    let landed = page.take().map(|(_, landed)| landed).unwrap_or_default();
                    let next = Some(&request.listing);
                    if pager.at_rest(store, &collection, landed, resumed, next) == Rest::Pause {
                        return Ok(None);
                    }
                    pager.listing();
                }
                first = false;
                let listed = remote.enumerate(&collection, request);
                if let Some(pager) = pager.as_deref_mut() {
                    pager.listed();
                }
                let listed = listed.map_err(|err| anyhow!("Remote enumerate error: {err:#}"))?;
                if let PimdirEnumerated::Page(snapshot) = &listed {
                    let handles = snapshot.items.iter().map(|item| item.handle.clone());
                    page = Some((collection, handles.collect()));
                }
                PimdirRemoteOutput::Enumerate(listed)
            }
            PimdirRemoteYield::Fetch(params) => PimdirRemoteOutput::Fetch(
                remote
                    .fetch(&params.collection, params.handles, params.tier)
                    .map_err(|err| anyhow!("Remote fetch error: {err:#}"))?,
            ),
            PimdirRemoteYield::Push(params) => PimdirRemoteOutput::Push(
                remote
                    .push(&params.collection, params.changes)
                    .map_err(|err| anyhow!("Remote push error: {err:#}"))?,
            ),
        }));
    }
}
