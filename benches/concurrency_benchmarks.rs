//! Concurrency benchmarks: many tasks sharing one store, one log or one access controller.
//!
//! ```bash
//! cargo bench --bench concurrency_benchmarks
//! cargo bench --bench concurrency_benchmarks -- concurrency/kv_mixed
//! ```
//!
//! Every benchmark id ends in the number of tasks, and every group reports elements per
//! second over all tasks together: flat throughput means the path is serialized, throughput
//! growing with the task count means it scales.
//!
//! What to know when reading the numbers:
//!
//! - An eventlog append commits to disk several times, so on a real disk the writing
//!   benchmarks mostly measure fsync, including how well the file system runs several at
//!   once. Point `GUARDIANDB_BENCH_DATA_DIR` at a tmpfs to see the CPU and lock cost.
//! - A key-value `put` spends nearly all of its time writing a log entry for the operation
//!   to the blob store, from a thread and a tokio runtime started for that one entry. It is
//!   the puts, not the gets, that set the throughput of `kv_mixed`.
//! - An append rewrites the store's whole log, so its cost depends on how many entries the
//!   store holds. Logs are put back to their starting contents between iterations (outside
//!   the timed section) to keep that constant.
//! - All stores of a node share one event bus, which is the library's default. The
//!   `independent_stores` writers therefore share no lock on the write path but do wake
//!   each other's replication listeners.
//! - `GuardianDBAccessController` is not covered: with the `entry-signing` feature, where
//!   available on by default, creating one that grants anything panics with
//!   `MissingSignature`. Only `SimpleAccessController` grants and revokes are measured.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{BenchNode, unique_name};
use common::{knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::access_control::acl_simple::SimpleAccessController;
use guardian_db::access_control::traits::AccessController;
use guardian_db::guardian::error::GuardianError;
use guardian_db::log::entry::Entry;
use guardian_db::log::{Log, LogOptions};
use guardian_db::traits::{EventLogStore, KeyValueStore, StreamOptions};
use std::collections::HashMap;
use std::future::Future;
use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Barrier, oneshot};
use tokio::task::JoinHandle;

const VALUE_BYTES: usize = 256;

type EventLog = Arc<dyn EventLogStore<Error = GuardianError>>;
type KeyValue = Arc<dyn KeyValueStore<Error = GuardianError>>;

fn task_counts() -> Vec<usize> {
    knobs::sweep(&[2], &[1, 4, 16, 64], &[1, 2, 4, 8, 16, 32, 64, 128])
}

/// How many of `total` operations task `task` out of `tasks` performs.
fn share(total: u64, tasks: usize, task: usize) -> u64 {
    let (tasks, task) = (tasks as u64, task as u64);
    total / tasks + u64::from(task < total % tasks)
}

/// Runs `work(0..tasks)` concurrently and returns the time from the first task starting to
/// the last one finishing. All tasks are spawned and waiting before any of them starts, so
/// spawning is not part of the result.
async fn run_tasks<F, Fut>(tasks: usize, work: F) -> Duration
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let barrier = Arc::new(Barrier::new(tasks));
    let handles: Vec<JoinHandle<(Instant, Instant)>> = (0..tasks)
        .map(|task| {
            let barrier = barrier.clone();
            let work = work(task);
            tokio::spawn(async move {
                barrier.wait().await;
                let start = Instant::now();
                work.await;
                (start, Instant::now())
            })
        })
        .collect();

    let mut spans = Vec::with_capacity(tasks);
    for handle in handles {
        spans.push(handle.await.expect("benchmark task panicked"));
    }
    let start = spans.iter().map(|s| s.0).min().expect("at least one task");
    let end = spans.iter().map(|s| s.1).max().expect("at least one task");
    end - start
}

async fn open_log(node: &BenchNode) -> EventLog {
    node.db
        .log(&unique_name("concurrency-log"), None)
        .await
        .expect("open eventlog")
}

/// Replaces the store's in-memory log and index by the given entries.
///
/// Equivalent to a freshly opened store for everything measured here, without the cost of
/// opening one per iteration. The persisted log is overwritten by the next write.
async fn reset_log(node: &BenchNode, store: &EventLog, entries: &[Entry]) {
    let id = store.address().to_string();
    *store.op_log().write() = Log::new(
        Arc::new(node.client.clone()),
        store.identity().clone(),
        LogOptions::new().id(&id),
    );
    store.index().clear().expect("clear index");
    if !entries.is_empty() {
        store.sync(entries.to_vec()).await.expect("restore log");
    }
    assert_eq!(store.op_log().read().len(), entries.len());
}

/// The entries of a log with `count` appends, oldest first.
async fn seed_entries(store: &EventLog, count: usize) -> Vec<Entry> {
    for i in 0..count {
        store
            .add(payload::bytes(i as u64, VALUE_BYTES))
            .await
            .expect("seed append");
    }
    let log = store.op_log();
    let entries = log.read().values();
    entries.iter().map(|entry| (**entry).clone()).collect()
}

/// A task appending to `store` in a loop until stopped.
struct Writer {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Writer {
    /// Returns once the first append went through, so readers never run uncontended.
    async fn start(store: &EventLog) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready, running) = oneshot::channel();
        let handle = tokio::spawn({
            let (store, stop) = (store.clone(), stop.clone());
            async move {
                let mut ready = Some(ready);
                let mut seed = 0;
                while !stop.load(Ordering::Relaxed) {
                    store
                        .add(payload::bytes(seed, VALUE_BYTES))
                        .await
                        .expect("background append");
                    seed += 1;
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
            }
        });
        running.await.expect("background writer died");
        Self { stop, handle }
    }

    async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.await.expect("background writer panicked");
    }
}

/// N tasks appending to one eventlog. The store serializes appends with a lock.
///
/// One iteration is a fixed number of appends to an empty log, split across the tasks.
fn eventlog_writers(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let (node, store) = rt.block_on(async {
        let node = BenchNode::new().await;
        let store = open_log(&node).await;
        (node, store)
    });

    let mut group = c.benchmark_group("concurrency/eventlog_writers");
    crit::io_bound(&mut group);
    group.sample_size(10);
    for tasks in task_counts() {
        let appends = knobs::pick(4, 64, 128) as u64;
        group.throughput(Throughput::Elements(appends));
        group.bench_function(BenchmarkId::new("append", tasks), |b| {
            b.to_async(&rt).iter_custom(|iters| {
                let (node, store) = (&node, &store);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        reset_log(node, store, &[]).await;
                        elapsed += run_tasks(tasks, |task| {
                            let store = store.clone();
                            async move {
                                for i in 0..share(appends, tasks, task) {
                                    let seed = (task as u64) << 32 | i;
                                    let value = payload::bytes(seed, VALUE_BYTES);
                                    store.add(value).await.expect("append");
                                }
                            }
                        })
                        .await;
                        assert_eq!(store.op_log().read().len() as u64, appends);
                    }
                    elapsed
                }
            })
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// N tasks reading one eventlog, alone and while another task appends to it as fast as it
/// can. Reads alternate between listing the ten latest entries and fetching one by hash.
///
/// Every sample starts from the same log; the writer extends it while the sample runs.
fn eventlog_readers_vs_writer(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let (node, store, entries) = rt.block_on(async {
        let node = BenchNode::new().await;
        let store = open_log(&node).await;
        let entries = seed_entries(&store, knobs::pick(16, 256, 256)).await;
        (node, store, entries)
    });

    let mut group = c.benchmark_group("concurrency/eventlog_readers_vs_writer");
    crit::io_bound(&mut group);
    group.throughput(Throughput::Elements(1));
    for with_writer in [false, true] {
        let name = if with_writer {
            "read_while_appending"
        } else {
            "read"
        };
        for tasks in task_counts() {
            group.bench_function(BenchmarkId::new(name, tasks), |b| {
                b.to_async(&rt).iter_custom(|iters| {
                    let (node, store, entries) = (&node, &store, &entries);
                    async move {
                        reset_log(node, store, entries).await;
                        let writer = match with_writer {
                            true => Some(Writer::start(store).await),
                            false => None,
                        };
                        let elapsed = run_tasks(tasks, |task| {
                            let store = store.clone();
                            let hash = *entries[task * 7 % entries.len()].hash();
                            async move {
                                for i in 0..share(iters, tasks, task) {
                                    if i % 2 == 0 {
                                        let latest = StreamOptions {
                                            amount: Some(10),
                                            ..Default::default()
                                        };
                                        let ops = store.list(Some(latest)).await.expect("list");
                                        assert_eq!(ops.len(), 10);
                                    } else {
                                        black_box(store.get(&hash).await.expect("get"));
                                    }
                                }
                            }
                        })
                        .await;
                        if let Some(writer) = writer {
                            writer.stop().await;
                        }
                        elapsed
                    }
                })
            });
        }
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// Repeats `read` for at least 100 ms and returns the time `iters` reads take on
/// average. `batch` reads are done between two looks at the clock.
///
/// The writer holds the lock for short moments within appends that take milliseconds.
/// Timing exactly `iters` reads would put some samples entirely inside and others entirely
/// outside of such a moment; the window spans several appends.
fn average_over_window(iters: u64, batch: u64, read: impl Fn() -> usize) -> Duration {
    const READ_WINDOW: Duration = Duration::from_millis(100);
    let mut done = 0;
    let start = Instant::now();
    loop {
        for _ in 0..batch {
            black_box(read());
        }
        done += batch;
        let elapsed = start.elapsed();
        if elapsed >= READ_WINDOW {
            return elapsed.mul_f64(iters as f64 / done as f64);
        }
    }
}

/// The `Arc<RwLock<Log>>` a store hands out through `op_log()`: the cost of taking the
/// read lock, and of walking the log under it, with and without a concurrent writer.
fn oplog_read_lock(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let (node, store, entries) = rt.block_on(async {
        let node = BenchNode::new().await;
        let store = open_log(&node).await;
        let entries = seed_entries(&store, knobs::pick(16, 256, 256)).await;
        (node, store, entries)
    });
    let log = store.op_log();

    let mut group = c.benchmark_group("concurrency/oplog_read_lock");
    crit::io_bound(&mut group);
    group.throughput(Throughput::Elements(1));
    for with_writer in [false, true] {
        let state = if with_writer { "appending" } else { "idle" };
        let mut bench = |name: &str, batch: u64, read: &dyn Fn() -> usize| {
            group.bench_function(BenchmarkId::new(name, state), |b| {
                b.iter_custom(|iters| {
                    let writer = rt.block_on(async {
                        reset_log(&node, &store, &entries).await;
                        match with_writer {
                            true => Some(Writer::start(&store).await),
                            false => None,
                        }
                    });
                    let elapsed = average_over_window(iters, batch, read);
                    if let Some(writer) = writer {
                        rt.block_on(writer.stop());
                    }
                    elapsed
                })
            });
        };
        bench("acquire", 1_000, &|| log.read().len());
        bench("values", 1, &|| log.read().values().len());
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// N eventlogs on one node with one writer each: no append lock in common, so compared with
/// `eventlog_writers` this shows what the lock costs.
fn independent_stores(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let node = rt.block_on(BenchNode::new());
    let mut stores: Vec<EventLog> = Vec::new();
    let appends = 4;

    let mut group = c.benchmark_group("concurrency/independent_stores");
    crit::io_bound(&mut group);
    group.sample_size(10);
    for tasks in knobs::sweep(&[2], &[1, 4, 16], &[1, 4, 16, 64]) {
        // Exactly `tasks` stores are open at this point: an idle one would still take part
        // in every write through the shared event bus.
        rt.block_on(async {
            while stores.len() < tasks {
                stores.push(open_log(&node).await);
            }
        });
        group.throughput(Throughput::Elements(appends * tasks as u64));
        group.bench_function(BenchmarkId::new("append", tasks), |b| {
            b.to_async(&rt).iter_custom(|iters| {
                let (node, stores) = (&node, &stores);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        for store in stores {
                            reset_log(node, store, &[]).await;
                        }
                        elapsed += run_tasks(tasks, |task| {
                            let store = stores[task].clone();
                            async move {
                                for i in 0..appends {
                                    let value = payload::bytes(i, VALUE_BYTES);
                                    store.add(value).await.expect("append");
                                }
                            }
                        })
                        .await;
                    }
                    elapsed
                }
            })
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// 90% `get` / 10% `put` on one key-value store, keys chosen uniformly. Puts overwrite a
/// fixed set of keys, so the store never grows.
///
/// One iteration is a fixed number of operations, numbered across all tasks: every tenth
/// one is a put, whatever the task count.
fn kv_mixed(c: &mut Criterion) {
    let keys = knobs::pick(16, 200, 10_000);
    let operations = knobs::pick(20u64, 320, 640);
    let rt = rt::multi_thread();
    let (node, store) = rt.block_on(async {
        let node = BenchNode::new().await;
        let store: KeyValue = node
            .db
            .key_value(&unique_name("concurrency-kv"), None)
            .await
            .expect("open key-value store");
        for i in 0..keys {
            store
                .put(&payload::key(i), payload::bytes(i, VALUE_BYTES))
                .await
                .expect("seed put");
        }
        (node, store)
    });

    let mut group = c.benchmark_group("concurrency/kv_mixed");
    crit::io_bound(&mut group);
    group.sample_size(10);
    group.throughput(Throughput::Elements(operations));
    for tasks in task_counts() {
        group.bench_function(BenchmarkId::new("get90_put10", tasks), |b| {
            let mut round = 0;
            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    round += 1;
                    let work = |task| {
                        let store = store.clone();
                        async move {
                            for operation in (task as u64..operations).step_by(tasks) {
                                let seed = knobs::seed() ^ (round * operations + operation);
                                let mut rng = fastrand::Rng::with_seed(seed);
                                let key = payload::key(rng.u64(..keys));
                                if operation % 10 == 0 {
                                    let value = payload::bytes(seed, VALUE_BYTES);
                                    store.put(&key, value).await.expect("put");
                                } else {
                                    let value = store.get(&key).await.expect("get");
                                    assert!(value.is_some(), "{key} disappeared");
                                }
                            }
                        }
                    };
                    elapsed += rt.block_on(run_tasks(tasks, work));
                }
                elapsed
            })
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// Tasks granting and revoking their own key on one `SimpleAccessController` that also
/// authorizes 100 other keys. One element is one grant or one revoke.
fn acl_grant_revoke(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let keys = (0..100).map(payload::key).collect();
    let acl = Arc::new(SimpleAccessController::new(Some(HashMap::from([(
        "write".to_string(),
        keys,
    )]))));

    let mut group = c.benchmark_group("concurrency/acl_grant_revoke");
    group.throughput(Throughput::Elements(2));
    for tasks in task_counts() {
        group.bench_function(BenchmarkId::new("simple", tasks), |b| {
            b.to_async(&rt).iter_custom(|iters| {
                let acl = &acl;
                run_tasks(tasks, move |task| {
                    let acl = acl.clone();
                    let key = format!("task-{task}");
                    async move {
                        for _ in 0..share(iters, tasks, task) {
                            acl.grant("write", black_box(&key)).await.expect("grant");
                            acl.revoke("write", black_box(&key)).await.expect("revoke");
                        }
                    }
                })
            })
        });
    }
    group.finish();

    let remaining = rt.block_on(acl.list_keys("write"));
    assert_eq!(remaining.len(), 100, "a grant or revoke was lost");
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets =
        eventlog_writers,
        eventlog_readers_vs_writer,
        oplog_read_lock,
        independent_stores,
        kv_mixed,
        acl_grant_revoke
}
criterion_main!(benches);
