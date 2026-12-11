//! Networking benchmarks: blobs, gossip and replication between in-process nodes.
//!
//! ```bash
//! cargo bench --bench p2p_benchmarks
//! cargo bench --bench p2p_benchmarks -- p2p/replication
//! ```
//!
//! All nodes run in this process and talk QUIC over loopback. They use no relay and no
//! discovery, so the benchmark needs no network; latencies are the library's own cost, not
//! that of a real link.
//!
//! Every wait has a timeout that panics: a message that never arrives fails the run.
//!
//! What to know when reading the numbers:
//!
//! - Groups that need new nodes for every iteration (`startup`, `connect`, `catch_up`), and
//!   `replication`, whose log grows by one entry per iteration, run a fixed number of single
//!   iterations. Criterion reports for them that it cannot reach the target time; that is
//!   expected.
//! - `GuardianDB::connect_to_peer` contains a fixed one second delay, which is the floor of
//!   `catch_up/eventlog_connect_to_peer`. `eventlog_exchange_heads` leaves it out, but
//!   the library still looks for the new peer only every 100 ms.
//! - Eventlog catch-up stops at 200 entries. A peer receives the whole history in a single
//!   gossip message, limited to 1 MiB by default, and an entry takes about 5 KB because it
//!   references up to 64 ancestors. From about 250 entries on, the message is over the limit
//!   and the peer never catches up. Key-value stores replicate through iroh-docs and do not
//!   have this limit.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{self, BenchNode, unique_name};
use common::{knobs, payload, rt};
use criterion::measurement::WallTime;
use criterion::{
    BenchmarkGroup, BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group,
    criterion_main,
};
use futures::StreamExt;
use guardian_db::guardian::EventLogStoreWrapper;
use guardian_db::guardian::error::GuardianError;
use guardian_db::log::entry::Entry;
use guardian_db::p2p::network::core::gossip::EpidemicPubSub;
use guardian_db::stores::sync_observer::SyncEvent;
use guardian_db::traits::{CreateDBOptions, EventLogStore, KeyValueStore, PubSub, PubSubTopic};
use iroh::EndpointId;
use std::cell::RefCell;
use std::io::Cursor;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

const KI: usize = 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const VALUE_BYTES: usize = 64;

/// Messages per burst. Well below the 1000 messages a topic buffers for a subscriber, so
/// that a burst is normally delivered in full.
const BURST: usize = 256;

type EventLog = Arc<dyn EventLogStore<Error = GuardianError>>;
type KeyValue = Arc<dyn KeyValueStore<Error = GuardianError>>;

/// Exactly `samples` iterations (plus one to warm up), however long or short they are.
fn single_iterations(group: &mut BenchmarkGroup<'_, WallTime>, samples: usize) {
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(samples);
    group.warm_up_time(Duration::from_millis(1));
    group.measurement_time(Duration::from_millis(1));
}

/// `len` bytes that differ for every `index`. Blobs and gossip messages are identified by
/// their content, so repeating one would measure the duplicate path.
fn distinct_bytes(index: u64, len: usize) -> Vec<u8> {
    let mut data = payload::bytes(0, len);
    data[..8].copy_from_slice(&index.to_le_bytes());
    data
}

/// `IrohBackend` content operations on one node.
///
/// `cat_stored` reads a blob for the first time: the backend's cache does not have it and
/// it comes from the blob store. `cat_cached` reads one the cache holds, which is every
/// blob recently added or read through the backend.
fn blobs(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let node = rt.block_on(BenchNode::new());
    let backend = node.client.backend().clone();
    let store = rt
        .block_on(node.client.blobs_client())
        .expect("blob store client");
    let next = std::cell::Cell::new(0u64);
    let fresh = |size| {
        next.set(next.get() + 1);
        distinct_bytes(next.get(), size)
    };
    let cat = async |hash: &str, size: usize| {
        let mut data = Vec::with_capacity(size);
        let mut reader = backend.cat(hash).await.expect("cat");
        reader.read_to_end(&mut data).await.expect("read blob");
        assert_eq!(data.len(), size);
    };

    let mut group = c.benchmark_group("p2p/blobs");
    crit::io_bound(&mut group);
    for size in knobs::sweep(
        &[KI],
        &[KI, 64 * KI, 1024 * KI],
        &[KI, 16 * KI, 64 * KI, 256 * KI, 1024 * KI, 4096 * KI],
    ) {
        let label = payload::size_label(size);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::new("add", &label), |b| {
            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    let data = Box::pin(Cursor::new(fresh(size)));
                    let start = Instant::now();
                    rt.block_on(backend.add(data)).expect("add");
                    elapsed += start.elapsed();
                }
                elapsed
            })
        });
        group.bench_function(BenchmarkId::new("cat_stored", &label), |b| {
            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    // Written to the store behind the backend's back, hence not cached.
                    let data = fresh(size).into();
                    let hash = rt.block_on(store.add_document(data)).expect("store blob");
                    let hash = hash.to_hex().to_string();
                    let start = Instant::now();
                    rt.block_on(cat(&hash, size));
                    elapsed += start.elapsed();
                }
                elapsed
            })
        });
        let cached = rt
            .block_on(backend.add(Box::pin(Cursor::new(fresh(size)))))
            .expect("add")
            .hash;
        group.bench_function(BenchmarkId::new("cat_cached", &label), |b| {
            b.iter_custom(|iters| {
                rt.block_on(async {
                    let start = Instant::now();
                    for _ in 0..iters {
                        cat(&cached, size).await;
                    }
                    start.elapsed()
                })
            })
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

/// Starting a node (endpoint, blob store, gossip, docs, database) in an empty directory, and
/// starting plus stopping it.
fn startup(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let mut group = c.benchmark_group("p2p/startup");
    single_iterations(&mut group, 10);
    for stop in [false, true] {
        let name = if stop { "start_and_stop" } else { "start" };
        group.bench_function(name, |b| {
            b.to_async(&rt).iter_custom(|iters| async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    let start = Instant::now();
                    let node = BenchNode::new().await;
                    if !stop {
                        elapsed += start.elapsed();
                    }
                    node.shutdown().await;
                    if stop {
                        elapsed += start.elapsed();
                    }
                }
                elapsed
            })
        });
    }
    group.finish();
}

/// `connect_gossip` between two nodes that have never talked: QUIC handshake and handing
/// the connection to the gossip protocol.
fn connect(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let mut group = c.benchmark_group("p2p/connect");
    single_iterations(&mut group, knobs::pick(10, 20, 50));
    group.bench_function("connect_gossip", |b| {
        b.to_async(&rt).iter_custom(|iters| async move {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iters {
                let (a, b) = tokio::join!(BenchNode::new(), BenchNode::new());
                let address = b.addr().await;
                a.client.add_node_addr(address).await.expect("add address");
                let start = Instant::now();
                timeout(TIMEOUT, a.client.connect_gossip(b.id()))
                    .await
                    .expect("connecting timed out")
                    .expect("connect");
                elapsed += start.elapsed();
                a.shutdown().await;
                b.shutdown().await;
            }
            elapsed
        })
    });
    group.finish();
}

/// Waits until `peer` is a direct neighbor on `topic`.
async fn wait_for_neighbor(pubsub: &EpidemicPubSub, topic: &str, peer: EndpointId) {
    node::wait_until(TIMEOUT, Duration::from_millis(5), || async {
        let peers = pubsub.topic_peers(topic).await.unwrap_or_default();
        peers.contains(&peer)
    })
    .await
    .expect("gossip mesh did not form");
}

/// `EpidemicPubSub` between two connected nodes on one topic.
///
/// - `publish_receive` is one message at a time, from calling `publish` on one node until
///   the subscriber on the other has it.
/// - `burst_256` publishes without waiting and stops the clock when the last message
///   arrived. Gossip drops messages when a receiver falls behind; how many were lost is
///   printed after each benchmark, and lost messages do not count as a fast burst: the run
///   fails if a burst delivers none.
fn pubsub(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let name = unique_name("bench-topic");
    let (a, b, publisher, subscriber) = rt.block_on(async {
        let a = BenchNode::new().await;
        let b = BenchNode::new().await;
        BenchNode::connect(&a, &b).await.expect("connect nodes");

        let backend = a.client.backend().clone();
        let pubsub_a = backend.create_pubsub_interface().await.expect("pubsub");
        let backend = b.client.backend().clone();
        let pubsub_b = backend.create_pubsub_interface().await.expect("pubsub");

        let publisher = pubsub_a.topic_subscribe(&name).await.expect("subscribe");
        let subscriber = pubsub_b.topic_subscribe(&name).await.expect("subscribe");
        PubSub::subscribe_with_peers(&pubsub_a, &name, vec![b.id()])
            .await
            .expect("join peer");
        wait_for_neighbor(&pubsub_a, &name, b.id()).await;
        wait_for_neighbor(&pubsub_b, &name, a.id()).await;
        (a, b, publisher, subscriber)
    });
    let next = std::cell::Cell::new(0u64);
    let fresh = |size| {
        next.set(next.get() + 1);
        distinct_bytes(next.get(), size)
    };

    let mut group = c.benchmark_group("p2p/pubsub");
    crit::io_bound(&mut group);
    let sizes = knobs::sweep(&[64], &[64, KI, 16 * KI], &[64, KI, 16 * KI, 256 * KI]);
    for &size in &sizes {
        let label = payload::size_label(size);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::new("publish_receive", label), |b| {
            b.iter_custom(|iters| {
                rt.block_on(async {
                    let mut messages = subscriber.watch_messages().await.expect("watch");
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        let message = fresh(size);
                        let id = message[..8].to_vec();
                        let start = Instant::now();
                        publisher.publish(message).await.expect("publish");
                        let received = timeout(TIMEOUT, messages.next())
                            .await
                            .expect("message was not delivered")
                            .expect("topic closed");
                        elapsed += start.elapsed();
                        assert_eq!(received.content[..8], id);
                    }
                    elapsed
                })
            })
        });
    }

    for &size in &sizes {
        let label = payload::size_label(size);
        let totals = std::cell::Cell::new((0usize, 0usize));
        group.throughput(Throughput::Elements(BURST as u64));
        group.bench_function(
            BenchmarkId::new(format!("burst_{BURST}"), &label),
            |bencher| {
                bencher.iter_custom(|iters| {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        let messages = (0..BURST).map(|_| fresh(size)).collect();
                        let (time, received) =
                            rt.block_on(burst(&publisher, &subscriber, messages));
                        elapsed += time;
                        let (sent, delivered) = totals.get();
                        totals.set((sent + BURST, delivered + received));
                    }
                    elapsed
                })
            },
        );
        let (sent, delivered) = totals.get();
        if sent > 0 {
            eprintln!(
                "p2p/pubsub/burst_{BURST}/{label}: {} of {sent} messages lost",
                sent - delivered
            );
        }
    }
    group.finish();
    rt.block_on(async {
        a.shutdown().await;
        b.shutdown().await;
    });
}

/// Publishes `messages` back to back. Returns the time until the last one that was delivered
/// and how many were. A message counts as lost when nothing arrives for a second.
async fn burst(
    publisher: &Arc<dyn PubSubTopic<Error = GuardianError>>,
    subscriber: &Arc<dyn PubSubTopic<Error = GuardianError>>,
    messages: Vec<Vec<u8>>,
) -> (Duration, usize) {
    let expected = messages.len();
    let mut inbox = subscriber.watch_messages().await.expect("watch");
    let start = Instant::now();
    let receive = async {
        let (mut last, mut received) = (start, 0);
        while received < expected {
            match timeout(Duration::from_secs(1), inbox.next()).await {
                Ok(Some(_)) => {
                    last = Instant::now();
                    received += 1;
                }
                _ => break,
            }
        }
        (last - start, received)
    };
    let publish = async {
        for message in messages {
            publisher.publish(message).await.expect("publish");
        }
    };
    let ((elapsed, received), ()) = tokio::join!(receive, publish);
    assert!(received > 0, "an entire burst was lost");
    (elapsed, received)
}

async fn open_log(node: &BenchNode, name: &str) -> EventLog {
    node.db.log(name, None).await.expect("open eventlog")
}

async fn open_kv(node: &BenchNode, name: &str, ticket: Option<String>) -> KeyValue {
    let options = CreateDBOptions {
        doc_ticket: ticket,
        ..Default::default()
    };
    node.db
        .key_value(name, Some(options))
        .await
        .expect("open key-value store")
}

/// Waits until `store` holds `count` entries. Replicated entries are announced with a
/// `SyncEvent::Ready` once they are indexed, so this does not depend on a poll interval.
async fn wait_for_entries(
    store: &EventLog,
    events: &mut tokio::sync::broadcast::Receiver<SyncEvent>,
    count: usize,
) {
    let arrived = async {
        while store.op_log().read().len() < count {
            while !matches!(
                events.recv().await.expect("sync events"),
                SyncEvent::Ready { .. }
            ) {}
        }
    };
    timeout(TIMEOUT, arrived)
        .await
        .expect("entries were not replicated");
}

/// One write on node A until node B can read it, with both nodes connected and in sync.
///
/// The `_write_to_remote` benchmarks start before the write call; `_propagation` starts
/// when it returned, leaving out the local commit to disk. For the eventlog, B is observed
/// through its event stream. A key-value store has no event for a replicated write, so B's
/// `get` is called in a tight loop on the benchmark's own thread.
fn replication(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let (a, b, log_a, log_b, kv_a, kv_b) = rt.block_on(async {
        let a = BenchNode::new().await;
        let b = BenchNode::new().await;
        BenchNode::connect(&a, &b).await.expect("connect nodes");

        // `connect_to_peer` synchronizes one open store, so the log has to come first.
        let name = unique_name("replicated-log");
        let log_a = open_log(&a, &name).await;
        let log_b = open_log(&b, &name).await;
        let mut events = log_b.event_bus().subscribe().await.expect("subscribe");
        log_a.add(b"first".to_vec()).await.expect("append");
        a.db.connect_to_peer(b.id()).await.expect("exchange heads");
        wait_for_entries(&log_b, &mut events, 1).await;

        let name = unique_name("replicated-kv");
        let kv_a = open_kv(&a, &name, None).await;
        let ticket = kv_a.share_ticket().await.expect("ticket");
        let kv_b = open_kv(&b, &name, Some(ticket)).await;
        (a, b, log_a, log_b, kv_a, kv_b)
    });

    let mut group = c.benchmark_group("p2p/replication");
    single_iterations(&mut group, knobs::pick(10, 30, 100));
    for (name, include_write) in [
        ("eventlog_write_to_remote", true),
        ("eventlog_propagation", false),
    ] {
        group.bench_function(name, |bencher| {
            bencher.to_async(&rt).iter_custom(|iters| {
                let (log_a, log_b) = (&log_a, &log_b);
                async move {
                    let mut events = log_b.event_bus().subscribe().await.expect("subscribe");
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        let count = log_a.op_log().read().len() + 1;
                        let value = payload::bytes(count as u64, VALUE_BYTES);
                        let mut start = Instant::now();
                        log_a.add(value).await.expect("append");
                        if !include_write {
                            start = Instant::now();
                        }
                        wait_for_entries(log_b, &mut events, count).await;
                        elapsed += start.elapsed();
                    }
                    elapsed
                }
            })
        });
    }

    let writes = std::cell::Cell::new(0u64);
    for (name, include_write) in [("kv_write_to_remote", true), ("kv_propagation", false)] {
        group.bench_function(name, |bencher| {
            bencher.iter_custom(|iters| {
                rt.block_on(async {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        writes.set(writes.get() + 1);
                        let key = payload::key(writes.get() % 16);
                        let value = distinct_bytes(writes.get(), VALUE_BYTES);
                        let mut start = Instant::now();
                        kv_a.put(&key, value.clone()).await.expect("put");
                        if !include_write {
                            start = Instant::now();
                        }
                        node::wait_until(TIMEOUT, Duration::ZERO, || async {
                            kv_b.get(&key).await.expect("get").as_ref() == Some(&value)
                        })
                        .await
                        .expect("write was not replicated");
                        elapsed += start.elapsed();
                    }
                    elapsed
                })
            })
        });
    }
    group.finish();
    rt.block_on(async {
        a.shutdown().await;
        b.shutdown().await;
    });
}

/// The entries of a log with `count` appends, oldest first.
async fn produce_entries(count: usize) -> Vec<Entry> {
    let node = BenchNode::new().await;
    let store = open_log(&node, &unique_name("history")).await;
    for i in 0..count {
        let value = payload::bytes(i as u64, VALUE_BYTES);
        store.add(value).await.expect("append");
    }
    let values = store.op_log().read().values();
    node.shutdown().await;
    values.iter().map(|entry| (**entry).clone()).collect()
}

/// How an empty node obtains the history of an eventlog.
#[derive(Clone, Copy)]
enum Exchange {
    /// `GuardianDB::connect_to_peer`, the public API.
    Database,
    /// `EventLogStoreWrapper::connect_to_peer`, which exchanges heads right away.
    Store,
}

/// Time for an empty node B to obtain everything node A already has. B is new in every
/// iteration and connected to A before the clock starts.
///
/// The eventlog is open on both sides and the clock starts when A is told to synchronize
/// with B. A key-value store starts to synchronize when B opens it with A's ticket, so
/// there the time to open the store (disk writes included) is part of the result.
fn catch_up(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let mut group = c.benchmark_group("p2p/catch_up");
    single_iterations(&mut group, 10);

    let counts = knobs::sweep(&[8], &[100, 200], &[25, 50, 100, 200]);
    let history = RefCell::new(Vec::new());
    for (name, exchange) in [
        ("eventlog_connect_to_peer", Exchange::Database),
        ("eventlog_exchange_heads", Exchange::Store),
    ] {
        for &count in &counts {
            group.throughput(Throughput::Elements(count as u64));
            group.bench_function(BenchmarkId::new(name, count), |bencher| {
                // Not built unless a benchmark that needs it was selected.
                let mut history = history.borrow_mut();
                if history.is_empty() {
                    *history = rt.block_on(produce_entries(*counts.last().expect("counts")));
                }
                let entries = &history[..count];
                bencher.to_async(&rt).iter_custom(|iters| async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        elapsed += eventlog_catch_up(entries, exchange).await;
                    }
                    elapsed
                })
            });
        }
    }

    let source: RefCell<Option<KvSource>> = RefCell::new(None);
    for count in knobs::sweep(&[8], &[100, 1_000], &[100, 1_000, 10_000]) {
        group.throughput(Throughput::Elements(count));
        group.bench_function(BenchmarkId::new("kv_open_with_ticket", count), |bencher| {
            let mut source = source.borrow_mut();
            let source = source.get_or_insert_with(|| rt.block_on(KvSource::new()));
            rt.block_on(source.grow(count));
            bencher.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iters {
                    elapsed += rt.block_on(kv_catch_up(source));
                }
                elapsed
            })
        });
    }
    group.finish();
    if let Some(source) = source.take() {
        rt.block_on(source.node.shutdown());
    }
}

async fn eventlog_catch_up(entries: &[Entry], exchange: Exchange) -> Duration {
    let (a, b) = tokio::join!(BenchNode::new(), BenchNode::new());
    BenchNode::connect(&a, &b).await.expect("connect nodes");
    let name = unique_name("catch-up-log");
    let log_a = open_log(&a, &name).await;
    log_a.sync(entries.to_vec()).await.expect("fill node A");
    assert_eq!(log_a.op_log().read().len(), entries.len());
    let log_b = open_log(&b, &name).await;
    let mut events = log_b.event_bus().subscribe().await.expect("subscribe");

    let start = Instant::now();
    match exchange {
        Exchange::Database => a.db.connect_to_peer(b.id()).await,
        Exchange::Store => {
            let store = log_a
                .as_any()
                .downcast_ref::<EventLogStoreWrapper>()
                .expect("eventlog wrapper");
            store.connect_to_peer(b.id()).await
        }
    }
    .expect("exchange heads");
    wait_for_entries(&log_b, &mut events, entries.len()).await;
    let elapsed = start.elapsed();

    a.shutdown().await;
    b.shutdown().await;
    elapsed
}

/// The node a key-value store is replicated from. Shared by all iterations, because filling
/// a store takes a disk write per record.
struct KvSource {
    node: BenchNode,
    name: String,
    store: KeyValue,
    records: u64,
}

impl KvSource {
    async fn new() -> Self {
        let node = BenchNode::new().await;
        let name = unique_name("catch-up-kv");
        let store = open_kv(&node, &name, None).await;
        Self {
            node,
            name,
            store,
            records: 0,
        }
    }

    async fn grow(&mut self, records: u64) {
        while self.records < records {
            let value = payload::bytes(self.records, VALUE_BYTES);
            let key = payload::key(self.records);
            self.store.put(&key, value).await.expect("put");
            self.records += 1;
        }
    }
}

async fn kv_catch_up(source: &KvSource) -> Duration {
    let node = BenchNode::new().await;
    BenchNode::connect(&source.node, &node)
        .await
        .expect("connect nodes");
    let ticket = source.store.share_ticket().await.expect("ticket");

    let start = Instant::now();
    let store = open_kv(&node, &source.name, Some(ticket)).await;
    node::wait_until(TIMEOUT, Duration::from_millis(1), || async {
        store.keys().len() as u64 == source.records
    })
    .await
    .expect("records were not replicated");
    let elapsed = start.elapsed();

    node.shutdown().await;
    elapsed
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = blobs, startup, connect, pubsub, replication, catch_up
}
criterion_main!(benches);
