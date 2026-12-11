//! Graph and vector stores. Fork-only: upstream guardian-db has neither.
//!
//! ```bash
//! cargo bench --bench fork_graph_vector_benchmarks
//! cargo bench --bench fork_graph_vector_benchmarks -- fork/vector_store
//! ```
//!
//! - The graph store is an operation log with an in-memory index. Every write rewrites the
//!   persisted log and rebuilds the index, so its cost grows with the number of operations
//!   ever written, which is the parameter of `fork/graph_store`.
//! - The vector store keeps opaque bytes in iroh-docs; it offers no similarity search. The
//!   values here are 384-dimensional `f32` embeddings (1536 bytes).
//!
//! A graph write commits to disk, so on a real disk it mostly measures fsync; see
//! `GUARDIANDB_BENCH_DATA_DIR` in `benches/common/knobs.rs`. A vector write returns earlier:
//! iroh-docs collects changes and commits them in the background within half a second.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{BenchNode, unique_name};
use common::{knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::guardian::error::GuardianError;
use guardian_db::log::entry::Entry;
use guardian_db::log::{Log, LogOptions};
use guardian_db::traits::{GraphStore, VectorStore};
use serde_json::json;
use std::cell::Cell;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;

const DIMENSIONS: usize = 384;

type Graph = Arc<dyn GraphStore<Error = GuardianError>>;
type Vectors = Arc<dyn VectorStore<Error = GuardianError>>;

fn graph_node(index: u64) -> Vec<u8> {
    let node = json!({ "label": "person", "name": payload::text(index, 128) });
    node.to_string().into_bytes()
}

fn graph_edge(index: u64) -> Vec<u8> {
    let edge = json!({
        "label": "knows",
        "from": payload::key(index),
        "to": payload::key(index + 1),
    });
    edge.to_string().into_bytes()
}

/// A graph with a known history that can be restored at any time.
struct GraphFixture {
    node: BenchNode,
    store: Graph,
    history: Vec<Entry>,
}

impl GraphFixture {
    /// Writes `operations / 2` nodes and as many edges.
    async fn new(operations: usize) -> Self {
        let node = BenchNode::new().await;
        let store = node
            .db
            .graph(&unique_name("graph"), None)
            .await
            .expect("open graph store");
        for i in 0..operations as u64 / 2 {
            let id = payload::key(i);
            store.put_node(&id, graph_node(i)).await.expect("put node");
            store.put_edge(&id, graph_edge(i)).await.expect("put edge");
        }
        let values = store.op_log().read().values();
        assert_eq!(values.len(), operations);
        Self {
            node,
            store,
            history: values.iter().map(|entry| (**entry).clone()).collect(),
        }
    }

    /// Puts the store back to the first `operations` operations.
    async fn restore(&self, operations: usize) {
        let id = self.store.address().to_string();
        *self.store.op_log().write() = Log::new(
            Arc::new(self.node.client.clone()),
            self.store.identity().clone(),
            LogOptions::new().id(&id),
        );
        self.store.index().clear().expect("clear index");
        let history = self.history[..operations].to_vec();
        self.store.sync(history).await.expect("restore graph");
        assert_eq!(self.store.op_log().read().len(), operations);
    }
}

/// Node and edge operations on a graph that was built with the given number of writes, half
/// of them nodes and half edges.
///
/// Writes address existing ids. They extend the log, which is restored before each sample.
fn graph_store(c: &mut Criterion) {
    let sizes = knobs::sweep(&[16], &[64, 256], &[64, 256, 1024]);
    let rt = rt::multi_thread();
    let longest = *sizes.iter().max().expect("sizes");
    let fixture = rt.block_on(GraphFixture::new(longest));
    let store = &fixture.store;

    let mut group = c.benchmark_group("fork/graph_store");
    for &size in &sizes {
        let ids = size as u64 / 2;

        crit::io_bound(&mut group);
        group.throughput(Throughput::Elements(1));
        for operation in ["put_node", "put_edge", "delete_node", "delete_edge"] {
            group.bench_function(BenchmarkId::new(operation, size), |b| {
                b.iter_custom(|iters| {
                    rt.block_on(async {
                        fixture.restore(size).await;
                        let mut elapsed = Duration::ZERO;
                        for i in 0..iters {
                            let id = payload::key(i % ids);
                            let value = match operation {
                                "put_node" => graph_node(i + ids),
                                "put_edge" => graph_edge(i + ids),
                                _ => Vec::new(),
                            };
                            let start = Instant::now();
                            match operation {
                                "put_node" => store.put_node(&id, value).await,
                                "put_edge" => store.put_edge(&id, value).await,
                                "delete_node" => store.delete_node(&id).await,
                                _ => store.delete_edge(&id).await,
                            }
                            .expect("graph write");
                            elapsed += start.elapsed();
                        }
                        elapsed
                    })
                })
            });
        }

        rt.block_on(fixture.restore(size));
        let next = Cell::new(0);
        let next_id = || {
            next.set(next.get() + 1);
            payload::key(next.get() % ids)
        };
        group.bench_function(BenchmarkId::new("get_node", size), |b| {
            b.to_async(&rt).iter_batched(
                next_id,
                |id| async move {
                    let node = store.get_node(&id).await.expect("get node");
                    assert!(black_box(node).is_some());
                },
                criterion::BatchSize::SmallInput,
            )
        });
        group.bench_function(BenchmarkId::new("get_edge", size), |b| {
            b.to_async(&rt).iter_batched(
                next_id,
                |id| async move {
                    let edge = store.get_edge(&id).await.expect("get edge");
                    assert!(black_box(edge).is_some());
                },
                criterion::BatchSize::SmallInput,
            )
        });
        group.throughput(Throughput::Elements(ids));
        group.bench_function(BenchmarkId::new("all_nodes", size), |b| {
            b.iter(|| assert_eq!(black_box(store.all_nodes()).len() as u64, ids))
        });
        group.bench_function(BenchmarkId::new("all_edges", size), |b| {
            b.iter(|| assert_eq!(black_box(store.all_edges()).len() as u64, ids))
        });
    }
    group.finish();
    rt.block_on(fixture.node.shutdown());
}

/// An embedding in the form applications store it: little-endian `f32`s.
fn embedding(seed: u64) -> Vec<u8> {
    let mut rng = fastrand::Rng::with_seed(seed);
    (0..DIMENSIONS)
        .flat_map(|_| (rng.f32() * 2.0 - 1.0).to_le_bytes())
        .collect()
}

/// `VectorStore` operations by number of records. Puts overwrite existing records.
///
/// `put_to_delta` is the time from calling `put` until every subscriber of the change stream
/// has been told about it. The store notifies before `put` returns, so compare with `put`.
fn vector_store(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let (node, store) = rt.block_on(async {
        let node = BenchNode::new().await;
        let store: Vectors = node
            .db
            .vector(&unique_name("vectors"), None)
            .await
            .expect("open vector store");
        (node, store)
    });
    let writes = Cell::new(0u64);
    let next_value = || {
        writes.set(writes.get() + 1);
        embedding(u64::MAX - writes.get())
    };

    let mut group = c.benchmark_group("fork/vector_store");
    let mut records = 0;
    for size in knobs::sweep(&[16], &[100, 500], &[100, 1_000, 10_000]) {
        rt.block_on(async {
            for i in records..size {
                store
                    .put(&payload::key(i), embedding(i))
                    .await
                    .expect("seed put");
            }
        });
        records = size;
        let next_key = || payload::key(writes.get() % size);

        crit::io_bound(&mut group);
        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("put", size), |b| {
            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    let (key, value) = (next_key(), next_value());
                    let start = Instant::now();
                    rt.block_on(store.put(&key, value)).expect("put");
                    elapsed += start.elapsed();
                }
                elapsed
            })
        });
        group.bench_function(BenchmarkId::new("delete", size), |b| {
            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    let (key, value) = (next_key(), next_value());
                    let start = Instant::now();
                    rt.block_on(store.delete(&key)).expect("delete");
                    elapsed += start.elapsed();
                    rt.block_on(store.put(&key, value)).expect("restore record");
                }
                elapsed
            })
        });
        group.bench_function(BenchmarkId::new("get", size), |b| {
            let mut index = 0;
            b.to_async(&rt).iter_batched(
                || {
                    index += 1;
                    payload::key(index % size)
                },
                |key| {
                    let store = &store;
                    async move {
                        let value = store.get(&key).await.expect("get").expect("record");
                        assert_eq!(black_box(value).len(), DIMENSIONS * 4);
                    }
                },
                criterion::BatchSize::SmallInput,
            )
        });
        group.throughput(Throughput::Elements(size));
        group.bench_function(BenchmarkId::new("keys", size), |b| {
            b.iter(|| assert_eq!(black_box(store.keys()).len() as u64, size))
        });
        group.bench_function(BenchmarkId::new("all", size), |b| {
            b.iter(|| assert_eq!(black_box(store.all()).len() as u64, size))
        });
    }

    crit::io_bound(&mut group);
    group.throughput(Throughput::Elements(1));
    for subscribers in knobs::sweep(&[1], &[1, 8], &[1, 8, 64]) {
        group.bench_function(BenchmarkId::new("put_to_delta", subscribers), |b| {
            b.iter_custom(|iters| {
                rt.block_on(async {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        let key = payload::key(writes.get() % records);
                        let value = next_value();
                        let waiting: Vec<_> = (0..subscribers)
                            .map(|_| {
                                let mut deltas = store.subscribe();
                                let key = key.clone();
                                tokio::spawn(async move {
                                    let delta = timeout(Duration::from_secs(30), deltas.recv())
                                        .await
                                        .expect("no delta")
                                        .expect("change stream closed");
                                    let received = Instant::now();
                                    assert!(delta.key == key && !delta.deleted);
                                    received
                                })
                            })
                            .collect();
                        let start = Instant::now();
                        store.put(&key, value).await.expect("put");
                        let mut last = start;
                        for subscriber in waiting {
                            last = last.max(subscriber.await.expect("subscriber panicked"));
                        }
                        elapsed += last - start;
                    }
                    elapsed
                })
            })
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = graph_store, vector_store
}
criterion_main!(benches);
