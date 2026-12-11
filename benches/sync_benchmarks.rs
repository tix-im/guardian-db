//! Reactive synchronization benchmarks: `SyncObserver`, `Store::load` and `Store::sync`.
//!
//! ```bash
//! cargo bench --bench sync_benchmarks
//! cargo bench --bench sync_benchmarks -- sync/store_sync
//! ```
//!
//! docs/BENCHMARKS.md asks for "active vs inactive observer". A store always creates its
//! `SyncObserver` and emits through it, so there is no inactive mode to compare with. What
//! varies in practice is the number of subscribers on the event bus, and that is the
//! parameter here: 0 subscribers is the "inactive" case.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{BenchNode, unique_name};
use common::{ident, knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::address::GuardianDBAddress;
use guardian_db::events::EventBus;
use guardian_db::guardian::error::GuardianError;
use guardian_db::log::entry::Entry;
use guardian_db::log::{Log, LogOptions};
use guardian_db::stores::sync_observer::{SyncEvent, SyncObserver};
use guardian_db::traits::EventLogStore;
use iroh_blobs::Hash;
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

const PAYLOAD_BYTES: usize = 256;

/// Events per delivery round. Below the bus capacity of 1024, so that no subscriber can
/// miss any.
const DELIVERY_ROUND: usize = 512;

type EventLog = Arc<dyn EventLogStore<Error = GuardianError>>;

fn observer() -> Arc<SyncObserver> {
    let address = GuardianDBAddress::new(Hash::new(b"bench"), "bench".to_string());
    Arc::new(SyncObserver::new(
        Arc::new(EventBus::new()),
        Arc::new(address),
    ))
}

/// A subscriber that consumes events as fast as it can. Run it as a task and abort it.
async fn drain(mut events: Receiver<SyncEvent>) {
    loop {
        match events.recv().await {
            Ok(event) => drop(black_box(event)),
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => break,
        }
    }
}

/// Emitting events on a standalone `SyncObserver`.
///
/// `emit_progress` is the per-entry cost a syncing store pays: subscribers run on other
/// threads and may fall behind, in which case the bus drops their oldest events. `deliver`
/// times a round of events until every subscriber has received all of them.
fn observer_emit(c: &mut Criterion) {
    let rt = rt::multi_thread();
    // The observer takes entries by value, so cloning one is part of every emit.
    let entry = ident::entry(
        &ident::identity("bench"),
        "bench",
        &payload::bytes(0, PAYLOAD_BYTES),
    );
    let hash = Hash::new(b"entry");

    let mut group = c.benchmark_group("sync/observer_emit");
    for subscribers in knobs::sweep(&[0, 1], &[0, 1, 8], &[0, 1, 8, 64]) {
        let observer = observer();
        let drains: Vec<JoinHandle<()>> = (0..subscribers)
            .map(|_| rt.spawn(drain(rt.block_on(observer.subscribe()).expect("subscribe"))))
            .collect();
        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("emit_progress", subscribers), |b| {
            b.to_async(&rt)
                .iter(|| observer.emit_progress(hash, entry.clone(), 1, 2))
        });
        group.bench_function(BenchmarkId::new("emit_replicated", subscribers), |b| {
            b.to_async(&rt).iter(|| observer.emit_replicated(hash))
        });
        drains.iter().for_each(JoinHandle::abort);
    }

    for subscribers in knobs::sweep(&[1], &[1, 8], &[1, 8, 64]) {
        let observer = observer();
        group.throughput(Throughput::Elements(DELIVERY_ROUND as u64));
        group.bench_function(BenchmarkId::new("deliver", subscribers), |b| {
            b.to_async(&rt).iter_custom(|iters| {
                let (observer, entry) = (&observer, &entry);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        let mut receivers = Vec::new();
                        for _ in 0..subscribers {
                            let mut events = observer.subscribe().await.expect("subscribe");
                            receivers.push(tokio::spawn(async move {
                                for _ in 0..DELIVERY_ROUND {
                                    events.recv().await.expect("no event is lost");
                                }
                            }));
                        }
                        let start = Instant::now();
                        for i in 1..=DELIVERY_ROUND {
                            observer
                                .emit_progress(hash, entry.clone(), i, DELIVERY_ROUND)
                                .await;
                        }
                        for receiver in receivers {
                            receiver.await.expect("subscriber panicked");
                        }
                        elapsed += start.elapsed();
                    }
                    elapsed
                }
            })
        });
    }
    group.finish();
}

/// Reading `current_progress()`, as a UI polling a store would, with the observer idle and
/// with another task emitting progress without pause.
fn progress_tracking(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let entry = ident::entry(
        &ident::identity("bench"),
        "bench",
        &payload::bytes(0, PAYLOAD_BYTES),
    );

    let mut group = c.benchmark_group("sync/progress_tracking");
    for state in ["idle", "emitting"] {
        let observer = observer();
        let stop = Arc::new(AtomicBool::new(false));
        let emitter = (state == "emitting").then(|| {
            let (observer, stop, entry) = (observer.clone(), stop.clone(), entry.clone());
            rt.spawn(async move {
                let mut processed = 0;
                while !stop.load(Ordering::Relaxed) {
                    processed += 1;
                    observer
                        .emit_progress(Hash::EMPTY, entry.clone(), processed, usize::MAX)
                        .await;
                }
            })
        });
        group.bench_function(BenchmarkId::new("current_progress", state), |b| {
            b.to_async(&rt)
                .iter(|| async { black_box(observer.current_progress().await) })
        });
        stop.store(true, Ordering::Relaxed);
        if let Some(emitter) = emitter {
            rt.block_on(emitter).expect("emitter panicked");
        }
    }
    group.finish();
}

async fn open_log(node: &BenchNode, name: &str) -> EventLog {
    node.db.log(name, None).await.expect("open eventlog")
}

/// Empties the store's in-memory log and index, the state `load` and `sync` start from on a
/// store that was just opened. What the store has persisted stays in place.
fn forget_log(node: &BenchNode, store: &EventLog) {
    let id = store.address().to_string();
    *store.op_log().write() = Log::new(
        Arc::new(node.client.clone()),
        store.identity().clone(),
        LogOptions::new().id(&id),
    );
    store.index().clear().expect("clear index");
}

/// The entries of a log with `count` appends, oldest first.
///
/// An entry only refers to older ones, so every prefix is complete: a store that receives
/// it finds all ancestors in the batch and never asks the network for missing entries.
async fn produce_entries(node: &BenchNode, name: &str, count: usize) -> Vec<Entry> {
    let store = open_log(node, name).await;
    for i in 0..count {
        store
            .add(payload::bytes(i as u64, PAYLOAD_BYTES))
            .await
            .expect("append");
    }
    let log = store.op_log();
    let values = log.read().values();
    let entries: Vec<Entry> = values.iter().map(|entry| (**entry).clone()).collect();
    assert_eq!(entries.len(), count);

    let mut known = std::collections::HashSet::new();
    for entry in &entries {
        assert!(
            entry.next().iter().all(|parent| known.contains(parent)),
            "an entry precedes one of its ancestors"
        );
        known.insert(*entry.hash());
    }
    entries
}

/// `Store::load` and `Store::sync` on an eventlog, without and with a subscriber on the
/// store's `SyncEvent` stream.
///
/// - `store_load` reads the persisted log back into an empty one: deserialize, verify, index
///   and emit two events per entry.
/// - `store_sync` applies entries written by another node to an empty log: verify, check
///   access, index, emit and persist the result.
fn store_load_and_sync(c: &mut Criterion) {
    let load_sizes = knobs::sweep(&[8], &[100, 1_000], &[100, 1_000]);
    let sync_sizes = knobs::sweep(&[8], &[1, 64, 512], &[1, 16, 64, 256, 512, 1_000]);
    let longest = *load_sizes.iter().chain(&sync_sizes).max().expect("sizes");

    let rt = rt::multi_thread();
    let name = unique_name("sync-log");
    let (writer, receiver, store, entries) = rt.block_on(async {
        let writer = BenchNode::new().await;
        let receiver = BenchNode::new().await;
        // The nodes are never connected; entries are handed over in memory.
        let entries = produce_entries(&writer, &name, longest).await;
        let store = open_log(&receiver, &name).await;
        (writer, receiver, store, entries)
    });

    for subscribers in [0, 1] {
        let drain = (subscribers == 1).then(|| {
            let events = rt.block_on(store.event_bus().subscribe::<SyncEvent>());
            rt.spawn(drain(events.expect("subscribe")))
        });

        let mut group = c.benchmark_group("sync/store_load");
        crit::io_bound(&mut group);
        for &count in &load_sizes {
            rt.block_on(async {
                forget_log(&receiver, &store);
                store
                    .sync(entries[..count].to_vec())
                    .await
                    .expect("persist the entries to load");
            });
            group.throughput(Throughput::Elements(count as u64));
            let id = BenchmarkId::new(format!("subscribers_{subscribers}"), count);
            group.bench_function(id, |b| {
                b.to_async(&rt).iter_custom(|iters| {
                    let (receiver, store) = (&receiver, &store);
                    async move {
                        let mut elapsed = Duration::ZERO;
                        for _ in 0..iters {
                            forget_log(receiver, store);
                            let start = Instant::now();
                            store.load(count).await.expect("load");
                            elapsed += start.elapsed();
                            assert_eq!(store.op_log().read().len(), count);
                        }
                        elapsed
                    }
                })
            });
        }
        group.finish();

        let mut group = c.benchmark_group("sync/store_sync");
        crit::io_bound(&mut group);
        for &count in &sync_sizes {
            group.throughput(Throughput::Elements(count as u64));
            let id = BenchmarkId::new(format!("subscribers_{subscribers}"), count);
            group.bench_function(id, |b| {
                b.to_async(&rt).iter_custom(|iters| {
                    let (receiver, store, entries) = (&receiver, &store, &entries[..count]);
                    async move {
                        let mut elapsed = Duration::ZERO;
                        for _ in 0..iters {
                            forget_log(receiver, store);
                            let batch = entries.to_vec();
                            let start = Instant::now();
                            store.sync(batch).await.expect("sync");
                            elapsed += start.elapsed();
                            assert_eq!(store.op_log().read().len(), count);
                        }
                        elapsed
                    }
                })
            });
        }
        group.finish();

        if let Some(drain) = drain {
            drain.abort();
        }
    }

    rt.block_on(async {
        writer.shutdown().await;
        receiver.shutdown().await;
    });
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = observer_emit, progress_tracking, store_load_and_sync
}
criterion_main!(benches);
