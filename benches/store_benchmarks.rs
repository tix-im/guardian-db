//! Store benchmarks: CRUD on the key-value, event log and document stores.
//!
//! ```bash
//! cargo bench --bench store_benchmarks
//! cargo bench --bench store_benchmarks -- store/kv
//! # Writes are dominated by disk flushes; measure the software path on a tmpfs:
//! GUARDIANDB_BENCH_DATA_DIR=/dev/shm cargo bench --bench store_benchmarks
//! ```
//!
//! Everything goes through the handles `GuardianDB` returns (`key_value`, `log`, `docs`)
//! on a single node without peers, so no replication traffic is included.
//!
//! Differences from `docs/BENCHMARKS.md`:
//! - `EventLogStore` has no `get_by_hash`; its `get(&Hash)` is that lookup.
//!   `add_operation` is a method of `Store`; `EventLogStore::add` is a thin wrapper
//!   around it. Both are measured.
//! - Event log reads do not use the store's index: the handle `Store::index` returns does
//!   not forward the entry lookups, so `get` and `list` copy the log however little they
//!   return. Their cost therefore grows with the log size.
//! - Event log appends persist the entire log every time, so a log is expensive to seed
//!   (quadratic time and bytes written). The default profile stops at 1 000 entries. The
//!   `full` profile's 10 000-entry log takes on the order of an hour to seed and writes
//!   tens of gigabytes.
//! - Key-value and document writes cost milliseconds each, so the 10 000-record stores
//!   and the 1 000-document batches are in the `full` profile too.
//! - `DocumentStore::put_all` is documented as one operation for all documents, but the
//!   handle returned by `docs` writes them one at a time exactly like `put_batch`.
//! - `DocumentStore::query` writes several debug lines per document to stderr. The
//!   benchmark points stderr at `/dev/null` meanwhile (on Unix), so the result includes
//!   producing those lines but not the speed of a terminal.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{self, BenchNode};
use common::{knobs, payload, rt};
use criterion::{
    BatchSize, BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use futures::StreamExt;
use guardian_db::guardian::error::GuardianError;
use guardian_db::stores::operation::Operation;
use guardian_db::traits::{
    AsyncDocumentFilter, Document, DocumentStore, EventLogStore, KeyValueStore, StreamOptions,
};
use iroh_blobs::Hash;
use serde_json::Value;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

const KI: usize = 1024;

/// Value size wherever size is not the parameter.
const VALUE_BYTES: usize = 256;

/// Keyspace the write benchmarks overwrite round-robin.
const WRITE_KEYS: u64 = 64;

/// In-flight writes while seeding. Only affects how long setup takes.
const SEED_CONCURRENCY: usize = 64;

type Kv = Arc<dyn KeyValueStore<Error = GuardianError>>;
type EventLog = Arc<dyn EventLogStore<Error = GuardianError>>;
type Docs = Arc<dyn DocumentStore<Error = GuardianError>>;

/// Hands out consecutive numbers: round-robin keys and never-repeating payload seeds.
/// Repeating a payload would let the content-addressed blob store deduplicate it.
#[derive(Default)]
struct Counter(u64);

impl Counter {
    fn next(&mut self) -> u64 {
        self.0 += 1;
        self.0 - 1
    }
}

async fn seeded_kv(node: &BenchNode, records: u64) -> Kv {
    let store = node
        .db
        .key_value(&node::unique_name("bench-kv"), None)
        .await
        .expect("kv store");
    futures::stream::iter(0..records)
        .for_each_concurrent(SEED_CONCURRENCY, |i| {
            let store = &store;
            async move {
                store
                    .put(&payload::key(i), payload::bytes(i, VALUE_BYTES))
                    .await
                    .expect("seed put");
            }
        })
        .await;
    assert_eq!(store.keys().len() as u64, records, "seeding lost records");
    store
}

fn kv(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());
    let mut group = c.benchmark_group("store/kv");

    // Reads are answered from the in-memory index and never touch the disk.
    for records in knobs::sweep(&[16u64], &[1_000], &[1_000, 10_000]) {
        let store = runtime.block_on(seeded_kv(&node, records));

        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("get_hit", records), |b| {
            let keys: Vec<String> = (0..records).map(payload::key).collect();
            let mut next = Counter::default();
            b.to_async(&runtime).iter(|| {
                let key = &keys[(next.next() % records) as usize];
                let store = &store;
                async move {
                    let value = store.get(black_box(key)).await.expect("get");
                    value.expect("seeded key")
                }
            })
        });
        group.bench_function(BenchmarkId::new("get_miss", records), |b| {
            let key = payload::key(records);
            b.to_async(&runtime).iter(|| async {
                let value = store.get(black_box(&key)).await.expect("get");
                assert!(value.is_none());
            })
        });

        group.throughput(Throughput::Elements(records));
        group.bench_function(BenchmarkId::new("all", records), |b| b.iter(|| store.all()));
        group.bench_function(BenchmarkId::new("keys", records), |b| {
            b.iter(|| store.keys())
        });
    }

    crit::io_bound(&mut group);
    let store = runtime.block_on(seeded_kv(&node, WRITE_KEYS));
    for size in knobs::sweep(
        &[64],
        &[64, KI, 16 * KI, 256 * KI],
        &[64, KI, 16 * KI, 256 * KI],
    ) {
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::new("put", payload::size_label(size)), |b| {
            let mut next = Counter(size as u64);
            b.to_async(&runtime).iter_batched(
                || {
                    let i = next.next();
                    (payload::key(i % WRITE_KEYS), payload::bytes(!i, size))
                },
                |(key, value)| {
                    let store = &store;
                    async move { store.put(&key, value).await.expect("put") }
                },
                BatchSize::SmallInput,
            )
        });
    }

    group.throughput(Throughput::Elements(1));
    group.bench_function("delete", |b| {
        let mut next = Counter::default();
        b.iter_custom(|iters| {
            runtime.block_on(async {
                let mut deleting = Duration::ZERO;
                for _ in 0..iters {
                    let i = next.next();
                    let key = payload::key(i % WRITE_KEYS);
                    let start = Instant::now();
                    store.delete(&key).await.expect("delete");
                    deleting += start.elapsed();
                    // Untimed: put the record back so the keyspace stays constant.
                    store
                        .put(&key, payload::bytes(!i, VALUE_BYTES))
                        .await
                        .expect("restore");
                }
                deleting
            })
        })
    });
    group.finish();
    runtime.block_on(node.shutdown());
}

/// An event log seeded to `size` entries, which appends may grow by at most a quarter.
///
/// An append costs time proportional to the log size, so letting the log grow with the
/// number of iterations would make the result depend on how long the benchmark ran.
struct BoundedLog<'a> {
    node: &'a BenchNode,
    size: usize,
    log: EventLog,
    hashes: Vec<Hash>,
    appended: usize,
}

impl<'a> BoundedLog<'a> {
    async fn new(node: &'a BenchNode, size: usize) -> Self {
        let (log, hashes) = Self::seed(node, size).await;
        Self {
            node,
            size,
            log,
            hashes,
            appended: 0,
        }
    }

    async fn seed(node: &BenchNode, size: usize) -> (EventLog, Vec<Hash>) {
        let log = node
            .db
            .log(&node::unique_name("bench-log"), None)
            .await
            .expect("event log");
        let mut hashes = Vec::with_capacity(size);
        for i in 0..size {
            let entry = log
                .add_operation(add_op(i as u64), None)
                .await
                .expect("seed append");
            hashes.push(*entry.hash());
        }
        (log, hashes)
    }

    /// Replaces the log with a freshly seeded one once its growth allowance is used up.
    async fn make_room(&mut self) {
        if self.appended >= (self.size / 4).max(1) {
            self.log.close().await.expect("close log");
            (self.log, self.hashes) = Self::seed(self.node, self.size).await;
            self.appended = 0;
        }
        self.appended += 1;
    }
}

fn add_op(seed: u64) -> Operation {
    Operation::new(
        None,
        "ADD".to_string(),
        Some(payload::bytes(seed, VALUE_BYTES)),
    )
}

fn event_log(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());

    for size in knobs::sweep(&[16usize], &[100, 1_000], &[100, 1_000, 10_000]) {
        let mut log = runtime.block_on(BoundedLog::new(&node, size));
        // One group per size, so the sampling settings for appends do not carry over to
        // the next size's reads. Criterion merges them into one report directory.
        let mut group = c.benchmark_group("store/eventlog");

        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("get", size), |b| {
            let mut next = Counter::default();
            b.to_async(&runtime).iter(|| {
                let hash = &log.hashes[next.next() as usize % size];
                let store = &log.log;
                async move { store.get(black_box(hash)).await.expect("seeded entry") }
            })
        });
        for (name, amount) in [("list_last_10", 10), ("list_all", size)] {
            let options = StreamOptions {
                amount: Some(amount as i32),
                ..Default::default()
            };
            group.throughput(Throughput::Elements(amount as u64));
            group.bench_function(BenchmarkId::new(name, size), |b| {
                b.to_async(&runtime).iter(|| async {
                    let operations = log.log.list(Some(options.clone())).await.expect("list");
                    assert_eq!(operations.len(), amount);
                    operations
                })
            });
        }

        crit::io_bound(&mut group);
        group.throughput(Throughput::Elements(1));
        let mut next = Counter(size as u64);
        group.bench_function(BenchmarkId::new("add", size), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut adding = Duration::ZERO;
                    for _ in 0..iters {
                        log.make_room().await;
                        let data = payload::bytes(next.next(), VALUE_BYTES);
                        let start = Instant::now();
                        log.log.add(data).await.expect("add");
                        adding += start.elapsed();
                    }
                    adding
                })
            })
        });
        group.bench_function(BenchmarkId::new("add_operation", size), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut adding = Duration::ZERO;
                    for _ in 0..iters {
                        log.make_room().await;
                        let operation = add_op(next.next());
                        let start = Instant::now();
                        log.log
                            .add_operation(operation, None)
                            .await
                            .expect("add_operation");
                        adding += start.elapsed();
                    }
                    adding
                })
            })
        });
        group.finish();
        runtime.block_on(log.log.close()).expect("close log");
    }
    runtime.block_on(node.shutdown());
}

/// Document `index` with content that differs for every `revision`.
fn document(index: u64, revision: u64) -> Document {
    let mut document = payload::document(index, 0);
    document["payload"] = Value::String(payload::text(revision, VALUE_BYTES));
    Box::new(document)
}

async fn seeded_docs(node: &BenchNode, records: u64) -> Docs {
    let store = node
        .db
        .docs(&node::unique_name("bench-docs"), None)
        .await
        .expect("document store");
    futures::stream::iter(0..records)
        .for_each_concurrent(SEED_CONCURRENCY, |i| {
            let store = &store;
            async move {
                store.put(document(i, i)).await.expect("seed put");
            }
        })
        .await;
    store
}

/// An equality filter on one top-level field.
fn field_equals(field: &'static str, expected: Value) -> AsyncDocumentFilter {
    Box::pin(move |document: &Document| {
        let matches = document
            .downcast_ref::<Value>()
            .is_some_and(|json| json[field] == expected);
        Box::pin(async move { Ok(matches) })
    })
}

/// Sends this process's stderr to `/dev/null` until dropped. No-op off Unix.
struct SilencedStderr {
    #[cfg(unix)]
    original: std::os::fd::OwnedFd,
}

#[cfg(unix)]
mod stderr_fd {
    use std::ffi::c_int;

    pub const STDERR: c_int = 2;

    unsafe extern "C" {
        pub safe fn dup2(from: c_int, to: c_int) -> c_int;
    }
}

impl SilencedStderr {
    #[cfg(unix)]
    fn new() -> Self {
        use std::os::fd::{AsFd, AsRawFd};
        let original = std::io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate stderr");
        let null = std::fs::File::options()
            .write(true)
            .open("/dev/null")
            .expect("open /dev/null");
        assert_ne!(stderr_fd::dup2(null.as_raw_fd(), stderr_fd::STDERR), -1);
        Self { original }
    }

    #[cfg(not(unix))]
    fn new() -> Self {
        Self {}
    }
}

#[cfg(unix)]
impl Drop for SilencedStderr {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        stderr_fd::dup2(self.original.as_raw_fd(), stderr_fd::STDERR);
    }
}

fn documents(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());
    let mut group = c.benchmark_group("store/document");

    for records in knobs::sweep(&[16u64], &[1_000], &[1_000, 10_000]) {
        let store = runtime.block_on(seeded_docs(&node, records));

        // `get` compares the key against every key in the store; there is no lookup by key.
        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("get_hit", records), |b| {
            let mut next = Counter::default();
            b.to_async(&runtime).iter(|| {
                let key = payload::key(next.next() % records);
                let store = &store;
                async move {
                    let found = store.get(black_box(&key), None).await.expect("get");
                    assert_eq!(found.len(), 1);
                    found
                }
            })
        });
        group.bench_function(BenchmarkId::new("get_miss", records), |b| {
            let key = payload::key(records);
            b.to_async(&runtime).iter(|| async {
                let found = store.get(black_box(&key), None).await.expect("get");
                assert!(found.is_empty());
            })
        });

        // A query decodes every document whatever the filter selects.
        group.throughput(Throughput::Elements(records));
        for (name, field, value, expected) in [
            (
                "query_1pct",
                "tenant",
                Value::from("tenant-000"),
                records.div_ceil(100),
            ),
            ("query_50pct", "bucket", Value::from(0), records / 2),
        ] {
            let query = || async {
                store
                    .query(field_equals(field, value.clone()))
                    .await
                    .expect("query")
            };
            let silenced = SilencedStderr::new();
            let found = runtime.block_on(query()).len() as u64;
            drop(silenced);
            assert_eq!(found, expected, "{name} selected the wrong documents");

            group.bench_function(BenchmarkId::new(name, records), |b| {
                let _silenced = SilencedStderr::new();
                b.to_async(&runtime).iter(query)
            });
        }
    }

    crit::io_bound(&mut group);
    let store = runtime.block_on(seeded_docs(&node, WRITE_KEYS));
    let mut next = Counter(WRITE_KEYS);

    group.throughput(Throughput::Elements(1));
    group.bench_function("put", |b| {
        b.to_async(&runtime).iter_batched(
            || {
                let i = next.next();
                document(i % WRITE_KEYS, i)
            },
            |document| async { store.put(document).await.expect("put") },
            BatchSize::SmallInput,
        )
    });
    group.bench_function("delete", |b| {
        b.iter_custom(|iters| {
            runtime.block_on(async {
                let mut deleting = Duration::ZERO;
                for _ in 0..iters {
                    let i = next.next();
                    let key = payload::key(i % WRITE_KEYS);
                    let start = Instant::now();
                    store.delete(&key).await.expect("delete");
                    deleting += start.elapsed();
                    // Untimed: put the document back so the keyspace stays constant.
                    store
                        .put(document(i % WRITE_KEYS, i))
                        .await
                        .expect("restore");
                }
                deleting
            })
        })
    });

    // Up to seconds per iteration.
    group.sampling_mode(SamplingMode::Flat).sample_size(10);
    for count in knobs::sweep(&[4u64], &[10, 100], &[10, 100, 1_000]) {
        let mut batch = || -> Vec<Document> {
            let revision = next.next() * count;
            (0..count).map(|i| document(i, revision + i)).collect()
        };
        group.throughput(Throughput::Elements(count));
        group.bench_function(BenchmarkId::new("put_batch", count), |b| {
            b.to_async(&runtime).iter_batched(
                &mut batch,
                |documents| async { store.put_batch(documents).await.expect("put_batch") },
                BatchSize::PerIteration,
            )
        });
        group.bench_function(BenchmarkId::new("put_all", count), |b| {
            b.to_async(&runtime).iter_batched(
                &mut batch,
                |documents| async { store.put_all(documents).await.expect("put_all") },
                BatchSize::PerIteration,
            )
        });
    }
    group.finish();
    runtime.block_on(node.shutdown());
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = kv, event_log, documents
}
criterion_main!(benches);
