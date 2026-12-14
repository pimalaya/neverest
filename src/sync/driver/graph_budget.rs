//! # Graph connection budget
//!
//! The connections of one Microsoft Graph source in phase 2's pool: the
//! run's budget is what runs side by side, each batch landed once.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use io_pimdir::placement::PimdirHandle;

use crate::{
    config::AccountConfig,
    sync::driver::{HydrateBatch, connection_budget, hydrate_pool},
};

/// How long a worker lands a batch: long enough for the workers' batches
/// to overlap.
const LAND: Duration = Duration::from_millis(30);

/// A connection of the pool: the handles it landed.
#[derive(Default)]
struct Worker {
    landed: Vec<String>,
}

/// Batches of `size` handles over `count` ids.
fn batches(count: usize, size: usize) -> Vec<HydrateBatch> {
    let ids: Vec<String> = (0..count).map(|n| format!("m{n:03}")).collect();
    ids.chunks(size)
        .map(|chunk| HydrateBatch {
            collection: String::from("Inbox"),
            bodies: chunk
                .iter()
                .map(|id| (PimdirHandle(id.clone()), 0))
                .collect(),
        })
        .collect()
}

/// A Graph source downloads over its three connections side by side,
/// never more, through phase 2's pool, each batch landed once.
#[test]
fn a_graph_source_runs_its_budget_side_by_side_and_no_more() {
    let config: AccountConfig =
        toml::from_str("msgraph.auth.token.raw = \"x\"\nmsgraph.mail = true").unwrap();
    let budget = connection_budget(&config.sources().unwrap()["msgraph-mail"], 4);
    assert_eq!(budget, 3, "Graph's default budget");

    let mut workers: Vec<Worker> = (0..budget).map(|_| Worker::default()).collect();
    let landing = AtomicUsize::new(0);
    let most = Mutex::new(0);

    hydrate_pool(&mut workers, batches(60, 5), |worker, batch| {
        let now = landing.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut most = most.lock().unwrap();
            *most = (*most).max(now);
        }
        thread::sleep(LAND);
        let handles = batch.bodies.iter().map(|(handle, _)| handle.0.clone());
        worker.landed.extend(handles);
        landing.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();

    assert_eq!(*most.lock().unwrap(), 3, "three at once, never four");
    let mut landed: Vec<&String> = workers.iter().flat_map(|w| &w.landed).collect();
    assert_eq!(landed.len(), 60);
    landed.sort();
    landed.dedup();
    assert_eq!(landed.len(), 60, "each body landed once");
    for (index, worker) in workers.iter().enumerate() {
        assert!(!worker.landed.is_empty(), "connection {index} landed");
    }
}
