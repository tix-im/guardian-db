//! Cache benchmarks: the redb datastores and the in-memory blob cache.
//!
//! ```bash
//! cargo bench --bench cache_benchmarks
//! cargo bench --bench cache_benchmarks -- cache/optimized
//! ```
//!
//! `docs/BENCHMARKS.md` calls this section "Cache (Sled)". Sled is gone; three caches
//! exist today and each has its own group:
//! - `cache/redb_datastore`: [`RedbDatastore`], in memory and file-backed. It has no
//!   capacity limit (`Options::max_cache_size` is not read anywhere), so there is no
//!   eviction to measure. Every write is its own durable transaction.
//! - `cache/level_down`: [`LevelDownCache`], which keeps one redb file per store address.
//!   `destroy` is only measured for caches that were closed first: on an open cache it
//!   never returns, because it calls back into the manager while holding the manager's lock.
//! - `cache/optimized`: [`OptimizedCache`], the LRU in front of the blob store. Two of its
//!   properties shape these benchmarks:
//!   - With access prediction on (the default), every `get` appends a timestamp to the
//!     key's history and rescans the last 24 hours of it. `get_hit_after` shows the
//!     resulting cost; the other benchmarks switch prediction off to have a steady state.
//!   - The byte counter that triggers eviction only shrinks when that eviction runs, not
//!     on overwrites or LRU replacement. Benchmarks not about eviction use a byte limit
//!     that cannot be reached.

mod common;
#[path = "common/crit.rs"]
mod crit;

use bytes::Bytes;
use common::{knobs, payload, rt};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::address::GuardianDBAddress;
use guardian_db::cache::{Cache, LevelDownCache, Options, RedbDatastore};
use guardian_db::data_store::{Datastore, Query};
use guardian_db::p2p::network::core::optimized_cache::{CacheConfig, OptimizedCache};
use iroh_blobs::Hash;
use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const KI: usize = 1024;

fn temp_dir() -> TempDir {
    let root = knobs::data_root();
    std::fs::create_dir_all(&root).expect("data root");
    tempfile::Builder::new()
        .prefix("gdb-bench-cache-")
        .tempdir_in(root)
        .expect("temp dir")
}

/// Keys under one prefix, i.e. the number of results of a prefix query.
const PER_PREFIX: u64 = 100;

fn redb_key(index: u64) -> Vec<u8> {
    format!("/bench/{:06}/{}", index / PER_PREFIX, payload::key(index)).into_bytes()
}

fn redb_datastore(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let dir = temp_dir();
    let file = dir.path().join("cache.redb");
    let records = knobs::pick(PER_PREFIX, 1_000, 10_000);

    for (backing, path) in [
        ("memory", ":memory:"),
        ("file", file.to_str().expect("utf-8 path")),
    ] {
        let store = RedbDatastore::new(path, Options::default()).expect("datastore");
        runtime.block_on(async {
            for i in 0..records {
                store
                    .put(&redb_key(i), &payload::bytes(i, KI))
                    .await
                    .expect("seed put");
            }
        });
        let keys: Vec<Vec<u8>> = (0..records).map(redb_key).collect();
        let absent = redb_key(records);
        let mut group = c.benchmark_group("cache/redb_datastore");

        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("get_hit", backing), |b| {
            let mut next = keys.iter().cycle();
            b.to_async(&runtime).iter(|| {
                let key = next.next().expect("cycle");
                let store = &store;
                async move {
                    let value = store.get(black_box(key)).await.expect("get");
                    value.expect("seeded key")
                }
            })
        });
        group.bench_function(BenchmarkId::new("get_miss", backing), |b| {
            b.to_async(&runtime).iter(|| async {
                let value = store.get(black_box(&absent)).await.expect("get");
                assert!(value.is_none());
            })
        });
        group.bench_function(BenchmarkId::new("has", backing), |b| {
            let mut next = keys.iter().cycle();
            b.to_async(&runtime).iter(|| {
                let key = next.next().expect("cycle");
                let store = &store;
                async move { assert!(store.has(black_box(key)).await.expect("has")) }
            })
        });
        group.throughput(Throughput::Elements(PER_PREFIX));
        group.bench_function(BenchmarkId::new("query_prefix", backing), |b| {
            let query = Query::with_prefix("/bench/000000");
            b.to_async(&runtime).iter(|| async {
                let results = store.query(black_box(&query)).await.expect("query");
                assert_eq!(results.len() as u64, PER_PREFIX);
                results
            })
        });

        if backing == "file" {
            crit::io_bound(&mut group);
        }
        for size in [KI, 64 * KI] {
            group.throughput(Throughput::Bytes(size as u64));
            group.bench_function(
                BenchmarkId::new(format!("put_{}", payload::size_label(size)), backing),
                |b| {
                    let value = payload::bytes(knobs::seed(), size);
                    let mut next = keys.iter().cycle();
                    b.to_async(&runtime).iter(|| {
                        let key = next.next().expect("cycle");
                        let (store, value) = (&store, &value);
                        async move { store.put(black_box(key), value).await.expect("put") }
                    })
                },
            );
        }
        group.throughput(Throughput::Elements(1));
        group.bench_function(BenchmarkId::new("delete", backing), |b| {
            let value = payload::bytes(knobs::seed(), KI);
            let mut next = keys.iter().cycle();
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut deleting = Duration::ZERO;
                    for _ in 0..iters {
                        let key = next.next().expect("cycle");
                        let start = Instant::now();
                        store.delete(black_box(key)).await.expect("delete");
                        deleting += start.elapsed();
                        // Untimed: put the record back so the keyspace stays constant.
                        store.put(key, &value).await.expect("restore");
                    }
                    deleting
                })
            })
        });
        group.finish();
    }
}

/// Distinct store addresses sharing one cache directory.
const ADDRESSES: usize = 16;

fn open_all(
    cache: &LevelDownCache,
    directory: &str,
    addresses: &[GuardianDBAddress],
) -> Vec<Box<dyn Datastore + Send + Sync>> {
    addresses
        .iter()
        .map(|address| cache.load(directory, address).expect("load cache"))
        .collect()
}

/// [`LevelDownCache`] with [`ADDRESSES`] stores in one directory. Each iteration of the
/// lifecycle benchmarks covers all of them.
fn level_down(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let addresses: Vec<GuardianDBAddress> = (0..ADDRESSES)
        .map(|i| GuardianDBAddress::new(Hash::new(format!("manifest-{i}")), format!("store-{i}")))
        .collect();
    let dir = temp_dir();
    let directory = dir.path().to_str().expect("utf-8 path");

    let mut group = c.benchmark_group("cache/level_down");
    group.throughput(Throughput::Elements(ADDRESSES as u64));

    let cache = LevelDownCache::new(None);
    let stores = open_all(&cache, directory, &addresses);
    runtime.block_on(async {
        for (i, store) in stores.iter().enumerate() {
            store
                .put(b"/owner", &payload::bytes(i as u64, KI))
                .await
                .expect("seed put");
        }
    });

    group.bench_function("load_open", |b| {
        b.iter(|| open_all(&cache, directory, &addresses))
    });
    // The same key in every store: each must answer with its own value.
    group.bench_function("get_isolated", |b| {
        let expected: Vec<Vec<u8>> = (0..ADDRESSES)
            .map(|i| payload::bytes(i as u64, KI))
            .collect();
        b.to_async(&runtime).iter(|| async {
            for (store, expected) in stores.iter().zip(&expected) {
                let value = store.get(b"/owner").await.expect("get");
                assert_eq!(value.as_ref(), Some(expected));
            }
        })
    });

    crit::io_bound(&mut group);
    group.bench_function("put_isolated", |b| {
        let value = payload::bytes(knobs::seed(), KI);
        b.to_async(&runtime).iter(|| async {
            for store in &stores {
                store.put(b"/data", &value).await.expect("put");
            }
        })
    });
    drop(stores);
    drop(cache);

    // Times one phase of create -> close -> reopen -> close -> destroy.
    #[derive(Clone, Copy, PartialEq)]
    enum Phase {
        Create,
        Close,
        Reopen,
        Destroy,
    }
    // Every iteration goes through all phases, which takes seconds on a busy disk.
    group.sample_size(10);
    for (name, phase) in [
        ("create", Phase::Create),
        ("close", Phase::Close),
        ("reopen", Phase::Reopen),
        ("destroy_closed", Phase::Destroy),
    ] {
        group.bench_function(name, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let dir = temp_dir();
                    let directory = dir.path().to_str().expect("utf-8 path");
                    let mut cache = LevelDownCache::new(None);
                    let mut timed = |current: Phase, work: &mut dyn FnMut()| {
                        let start = Instant::now();
                        work();
                        if current == phase {
                            total += start.elapsed();
                        }
                    };

                    // Dropping the returned handles does not close anything: the manager
                    // keeps the databases open until `close`.
                    let mut stores = Vec::new();
                    timed(Phase::Create, &mut || {
                        stores = open_all(&cache, directory, &addresses);
                    });
                    stores.clear();
                    timed(Phase::Close, &mut || cache.close().expect("close"));
                    timed(Phase::Reopen, &mut || {
                        stores = open_all(&cache, directory, &addresses);
                    });
                    stores.clear();
                    cache.close().expect("close");
                    timed(Phase::Destroy, &mut || {
                        for address in &addresses {
                            cache.destroy(directory, address).expect("destroy");
                        }
                    });
                    assert!(no_files_left(dir.path()), "destroy left a cache file");
                }
                total
            })
        });
    }
    group.finish();
}

/// `destroy` removes the database file and leaves its (empty) parent directory.
fn no_files_left(dir: &Path) -> bool {
    std::fs::read_dir(dir).expect("read dir").all(|entry| {
        let path = entry.expect("dir entry").path();
        path.is_dir() && no_files_left(&path)
    })
}

/// The backend's cache configuration, minus access prediction and the byte limit.
fn unbounded_config() -> CacheConfig {
    CacheConfig {
        max_data_cache_size: 1 << 50,
        enable_access_prediction: false,
        ..CacheConfig::default()
    }
}

/// `count` distinct entries of `size` bytes. Blobs are keyed by their hex hash.
fn blobs(count: u64, size: usize, generate: fn(u64, usize) -> Vec<u8>) -> Vec<(String, Bytes)> {
    (0..count)
        .map(|i| {
            let data = Bytes::from(generate(i, size));
            (Hash::new(&data).to_hex().to_string(), data)
        })
        .collect()
}

async fn filled(config: CacheConfig, entries: &[(String, Bytes)]) -> OptimizedCache {
    let cache = OptimizedCache::new(config);
    for (key, data) in entries {
        cache.put(key, data.clone()).await.expect("put");
    }
    cache
}

/// Entries used where the number of entries is not the point.
const BLOBS: u64 = 16;

fn optimized_put_get(c: &mut Criterion) {
    // Compression runs on tokio's blocking pool in either flavor of runtime.
    let runtime = rt::current_thread();
    let mut group = c.benchmark_group("cache/optimized");

    // Entries of 64 KiB and more are compressed on `put`.
    for size in knobs::sweep(
        &[KI, 64 * KI],
        &[KI, 32 * KI, 64 * KI, 256 * KI],
        &[KI, 32 * KI, 64 * KI, 256 * KI, 1024 * KI],
    ) {
        let compressed = size >= unbounded_config().compression_threshold;
        group.throughput(Throughput::Bytes(size as u64));
        for (kind, generate) in [
            ("compressible", payload::compressible as fn(u64, usize) -> _),
            ("random", payload::bytes),
        ] {
            let entries = blobs(BLOBS, size, generate);
            let id =
                |name: &str| BenchmarkId::new(format!("{name}_{kind}"), payload::size_label(size));

            group.bench_function(id("put"), |b| {
                let cache = OptimizedCache::new(unbounded_config());
                let mut next = entries.iter().cycle();
                b.to_async(&runtime).iter(|| {
                    let (key, data) = next.next().expect("cycle");
                    let cache = &cache;
                    async move { cache.put(key, data.clone()).await.expect("put") }
                })
            });

            // A hit on a compressed entry also promotes it to the uncompressed tier.
            // Leaving room for a single entry there makes every round-robin `get`
            // decompress instead of only the first per key.
            let config = CacheConfig {
                max_data_entries: if compressed { 1 } else { BLOBS as usize },
                ..unbounded_config()
            };
            let cache = runtime.block_on(filled(config, &entries));
            // Shared by warm-up and measurement: restarting at the first key could read the
            // same key twice in a row.
            let mut next = entries.iter().cycle();
            group.bench_function(id("get_hit"), |b| {
                b.to_async(&runtime).iter(|| {
                    let (key, _) = next.next().expect("cycle");
                    let cache = &cache;
                    async move { cache.get(black_box(key)).await.expect("cached entry") }
                })
            });
            let stats = runtime.block_on(cache.get_stats());
            assert_eq!(stats.data_cache_misses, 0, "a hit benchmark missed");
            assert_eq!(
                stats.data_cache_hits == 0,
                compressed,
                "hits were served from the wrong tier"
            );
        }
    }

    group.throughput(Throughput::Elements(1));
    group.bench_function("get_miss", |b| {
        let entries = blobs(BLOBS, KI, payload::bytes);
        let cache = runtime.block_on(filled(unbounded_config(), &entries));
        let absent = Hash::new(b"absent").to_hex().to_string();
        b.to_async(&runtime)
            .iter(|| async { assert!(cache.get(black_box(&absent)).await.is_none()) })
    });
    group.finish();
}

/// A hit with access prediction on, for a key that was read `N` times before.
fn optimized_access_history(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let entries = blobs(1, KI, payload::bytes);
    let key = &entries[0].0;
    let config = CacheConfig {
        enable_access_prediction: true,
        ..unbounded_config()
    };

    let mut group = c.benchmark_group("cache/optimized");
    crit::io_bound(&mut group);
    if !knobs::is_smoke() {
        // Rebuilding the history costs several times what is measured.
        group.measurement_time(Duration::from_millis(500));
    }
    for reads in knobs::sweep(&[16u64], &[100, 10_000], &[100, 1_000, 10_000]) {
        group.bench_function(BenchmarkId::new("get_hit_after", reads), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut total = Duration::ZERO;
                    let mut remaining = iters;
                    while remaining > 0 {
                        // The measured reads lengthen the history too: start over with a
                        // new cache before they change its length by more than a tenth.
                        let batch = remaining.min((reads / 10).max(1));
                        let cache = filled(config.clone(), &entries).await;
                        for _ in 0..reads {
                            cache.get(key).await.expect("cached entry");
                        }
                        let start = Instant::now();
                        for _ in 0..batch {
                            black_box(cache.get(black_box(key)).await.expect("cached entry"));
                        }
                        total += start.elapsed();
                        remaining -= batch;
                    }
                    total
                })
            })
        });
    }
    group.finish();
}

/// Inserting four times what fits, starting from an empty cache.
fn optimized_eviction(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let capacity = knobs::pick(16usize, 1_024, 10_000);
    let entries = blobs(capacity as u64 * 4, KI, payload::bytes);

    // Either limit can be the one that is hit: the entry count (plain LRU replacement) or
    // the byte budget (a scoring pass over all entries that drops a fifth of them).
    let by_count = CacheConfig {
        max_data_entries: capacity,
        ..unbounded_config()
    };
    let by_bytes = CacheConfig {
        max_data_entries: entries.len(),
        max_data_cache_size: capacity * KI,
        max_compressed_cache_size: 0,
        ..unbounded_config()
    };

    let mut group = c.benchmark_group("cache/optimized");
    group.throughput(Throughput::Elements(entries.len() as u64));
    for (name, config) in [("evict_lru", by_count), ("evict_bytes", by_bytes)] {
        runtime.block_on(async {
            let cache = filled(config.clone(), &entries).await;
            let mut kept = 0;
            for (key, _) in &entries {
                kept += usize::from(cache.get(key).await.is_some());
            }
            assert!(
                kept > 0 && kept <= capacity,
                "{name} kept {kept} of {} entries with room for {capacity}",
                entries.len()
            );
        });
        group.bench_function(BenchmarkId::new(name, capacity), |b| {
            b.to_async(&runtime).iter_batched(
                || config.clone(),
                |config| filled(config, &entries),
                BatchSize::LargeInput,
            )
        });
    }
    group.finish();
}

/// Read-through access (`get`, then `put` on a miss) with zipfian key popularity, for
/// caches holding 1%, 10% and 50% of the keys. The hit ratio is printed next to the time.
fn optimized_zipf(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let keys = knobs::pick(200u64, 10_000, 100_000);
    let entries = blobs(keys, KI, payload::bytes);
    let zipf = payload::Zipf::new(keys, 0.99);

    let mut group = c.benchmark_group("cache/optimized");
    group.throughput(Throughput::Elements(1));
    for percent in knobs::sweep(&[10u64], &[1, 10, 50], &[1, 10, 50]) {
        let config = CacheConfig {
            max_data_entries: (keys * percent / 100) as usize,
            ..unbounded_config()
        };
        let cache = OptimizedCache::new(config);
        let mut rng = fastrand::Rng::with_seed(knobs::seed());
        let read_through = |index: u64| {
            let (key, data) = &entries[index as usize];
            let cache = &cache;
            async move {
                let hit = cache.get(key).await.is_some();
                if !hit {
                    cache.put(key, data.clone()).await.expect("put");
                }
                hit
            }
        };

        // Computed here because `CacheStats::hit_rate` counts each miss twice, once per
        // tier. The first pass only warms the cache up.
        let hit_ratio = runtime.block_on(async {
            let mut hits = 0;
            for _ in 0..2 {
                hits = 0;
                for _ in 0..keys {
                    hits += u64::from(read_through(zipf.sample(&mut rng)).await);
                }
            }
            hits as f64 / keys as f64
        });
        println!("cache/optimized/zipf/{percent}pct: hit ratio {hit_ratio:.3}");

        group.bench_function(BenchmarkId::new("zipf", format!("{percent}pct")), |b| {
            b.to_async(&runtime).iter_batched(
                || zipf.sample(&mut rng),
                &read_through,
                BatchSize::SmallInput,
            )
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = redb_datastore, level_down, optimized_put_get, optimized_access_history,
        optimized_eviction, optimized_zipf
}
criterion_main!(benches);
