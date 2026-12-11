#![cfg(feature = "vector-index")]
//! HNSW vector index benchmarks: the index core and the SQL path on top of it.
//!
//! ```bash
//! cargo bench --features vector-index --bench vector_index_benchmarks
//! cargo bench --features vector-index --bench vector_index_benchmarks -- vector_index/search
//! ```
//!
//! # Dataset
//!
//! Unit vectors of low intrinsic dimension: 24 random directions mixed with gaussian
//! weights, the structure of text embeddings (and the dataset of
//! `examples/vector_index_bench.rs`). Uniformly random vectors would be a worst case in
//! which the nearest neighbours are barely nearer than anything else.
//!
//! # Recall
//!
//! An approximate search is only as good as its recall, so `vector_index/search` prints
//! recall@10 against brute force for every `ef` to stderr before measuring. Quote the
//! latency together with that line.
//!
//! Indexes of at most [`HnswIndexState::EXACT_ROW_FLOOR`] rows are answered by a linear
//! scan whatever `ef` says. `exact_floor` measures that; the graph benchmarks use larger
//! indexes and say so in their ids.
//!
//! Bulk build and SQL index creation insert in parallel on all cores (rayon's global
//! pool), so they scale with the machine, unlike the rest of the suite.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::{knobs, rt};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::relational::hnsw::{HnswIndexState, HnswOptions, VectorOpClass};
use guardian_db::sql::{Database, ExecResult, MemoryStorage, Session};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

const INTRINSIC_DIMS: usize = 24;
const TOP_K: usize = 10;
const QUERIES: usize = 100;

fn dims() -> usize {
    knobs::pick(32, 384, 384)
}

/// Gaussian mixtures of a fixed random basis, normalised to unit length.
///
/// Corpus and queries must come from one call: a different basis would put the queries
/// in a subspace the corpus does not occupy.
fn embeddings(count: usize, dims: usize) -> Vec<Vec<f32>> {
    let mut rng = fastrand::Rng::with_seed(knobs::seed());
    let mut gauss = move || {
        let (u1, u2) = (rng.f32().max(1e-7), rng.f32());
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f32::consts::PI * u2).cos()
    };
    let basis: Vec<Vec<f32>> = (0..INTRINSIC_DIMS)
        .map(|_| (0..dims).map(|_| gauss()).collect())
        .collect();
    (0..count)
        .map(|_| {
            let mut vector = vec![0f32; dims];
            for direction in &basis {
                let weight = gauss();
                for (value, component) in vector.iter_mut().zip(direction) {
                    *value += weight * component;
                }
            }
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            vector.iter_mut().for_each(|x| *x /= norm);
            vector
        })
        .collect()
}

struct Dataset {
    ids: Vec<String>,
    corpus: Vec<Vec<f32>>,
    /// Drawn from the same distribution, not part of the corpus.
    queries: Vec<Vec<f32>>,
}

impl Dataset {
    fn new(rows: usize, dims: usize) -> Self {
        let mut corpus = embeddings(rows + QUERIES, dims);
        let queries = corpus.split_off(rows);
        Self {
            ids: (0..rows).map(|i| i.to_string()).collect(),
            corpus,
            queries,
        }
    }

    fn dims(&self) -> u32 {
        self.corpus[0].len() as u32
    }

    fn build_index(&self) -> HnswIndexState {
        HnswIndexState::build_bulk(
            VectorOpClass::L2,
            HnswOptions::default(),
            self.dims(),
            self.ids
                .iter()
                .zip(&self.corpus)
                .map(|(id, vector)| (id.as_str(), 1, Some(vector))),
        )
    }

    /// Ids of the true nearest neighbours, by linear scan.
    fn exact_top_k(&self, query: &[f32]) -> Vec<&str> {
        let mut distances: Vec<(f32, &str)> = self
            .corpus
            .iter()
            .zip(&self.ids)
            .map(|(vector, id)| {
                let distance = vector.iter().zip(query).map(|(a, b)| (a - b) * (a - b));
                (distance.sum::<f32>(), id.as_str())
            })
            .collect();
        distances.sort_by(|a, b| a.0.total_cmp(&b.0));
        distances.truncate(TOP_K);
        distances.into_iter().map(|(_, id)| id).collect()
    }

    fn recall(&self, index: &HnswIndexState, ef: usize) -> f64 {
        let hits: usize = self
            .queries
            .iter()
            .map(|query| {
                let truth = self.exact_top_k(query);
                index
                    .search(query, TOP_K, ef)
                    .iter()
                    .filter(|(id, _)| truth.contains(&id.as_str()))
                    .count()
            })
            .sum();
        hits as f64 / (self.queries.len() * TOP_K) as f64
    }
}

fn label(rows: usize, dims: usize) -> String {
    format!("{rows}x{dims}")
}

/// Building a whole index at once, as happens on the first query after `CREATE INDEX`,
/// on a restart without a snapshot, and when tombstones force a rebuild.
fn bulk_build(c: &mut Criterion) {
    let mut group = c.benchmark_group("vector_index/bulk_build");
    crit::io_bound(&mut group);
    group.sample_size(10);
    for (rows, dims) in knobs::sweep(
        &[(500, 32)],
        &[(1_000, 128), (1_000, 384), (10_000, 128), (10_000, 384)],
        &[
            (1_000, 128),
            (1_000, 384),
            (10_000, 128),
            (10_000, 384),
            (100_000, 384),
        ],
    ) {
        let data = Dataset::new(rows, dims);
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(BenchmarkId::from_parameter(label(rows, dims)), |b| {
            b.iter_with_large_drop(|| {
                let index = data.build_index();
                assert_eq!(index.live_count(), rows);
                index
            })
        });
    }
    group.finish();
}

/// One-at-a-time inserts, the path live writes take.
///
/// Insert cost grows with the graph, so the index is rebuilt (off the clock) whenever it
/// has grown by a tenth; the id names the size it starts from.
fn serial_insert(c: &mut Criterion) {
    let dims = dims();
    let mut group = c.benchmark_group("vector_index/serial_insert");
    crit::io_bound(&mut group);
    group.throughput(Throughput::Elements(1));
    for rows in knobs::sweep(&[500], &[1_000, 10_000], &[1_000, 10_000, 100_000]) {
        let data = Dataset::new(rows, dims);
        let batch = rows / 10;
        let fresh = embeddings(rows + QUERIES + batch, dims).split_off(rows + QUERIES);
        let fresh_ids: Vec<String> = (0..batch).map(|i| format!("new-{i}")).collect();

        let mut index = data.build_index();
        let mut inserted = 0;
        group.bench_function(BenchmarkId::from_parameter(label(rows, dims)), |b| {
            b.iter_custom(|iterations| {
                let mut elapsed = Duration::ZERO;
                let mut remaining = iterations as usize;
                while remaining > 0 {
                    if inserted == batch {
                        index = data.build_index();
                        inserted = 0;
                    }
                    let end = batch.min(inserted + remaining);
                    let start = Instant::now();
                    for (id, vector) in fresh_ids[inserted..end].iter().zip(&fresh[inserted..end]) {
                        index.reconcile_entry(id, 1, Some(vector));
                    }
                    elapsed += start.elapsed();
                    remaining -= end - inserted;
                    inserted = end;
                }
                assert_eq!(index.live_count(), rows + inserted);
                elapsed
            })
        });
    }
    group.finish();
}

/// Top-10 search at several candidate-list sizes (`hnsw.ef_search`), and snapshots of
/// the same index.
fn search_and_snapshot(c: &mut Criterion) {
    let dims = dims();
    let mut group = c.benchmark_group("vector_index/search");

    let floor = Dataset::new(
        if knobs::is_smoke() {
            500
        } else {
            HnswIndexState::EXACT_ROW_FLOOR
        },
        dims,
    );
    let index = floor.build_index();
    group.bench_function(
        BenchmarkId::new("exact_floor", label(floor.ids.len(), dims)),
        |b| {
            let mut next = floor.queries.iter().cycle();
            b.iter(|| {
                let found = index.search(black_box(next.next().expect("cycle")), TOP_K, 40);
                assert_eq!(found.len(), TOP_K);
                found
            })
        },
    );

    let mut indexes = Vec::new();
    for rows in knobs::sweep(&[2_500], &[10_000], &[10_000, 100_000]) {
        assert!(rows > HnswIndexState::EXACT_ROW_FLOOR);
        let data = Dataset::new(rows, dims);
        let index = data.build_index();
        for ef in knobs::sweep(&[40], &[40, 100, 200], &[40, 100, 200]) {
            eprintln!(
                "vector_index/search/hnsw_ef{ef}/{}: recall@{TOP_K} = {:.3} over {} queries",
                label(rows, dims),
                data.recall(&index, ef),
                data.queries.len()
            );
            group.bench_function(
                BenchmarkId::new(format!("hnsw_ef{ef}"), label(rows, dims)),
                |b| {
                    let mut next = data.queries.iter().cycle();
                    b.iter(|| {
                        let found = index.search(black_box(next.next().expect("cycle")), TOP_K, ef);
                        assert_eq!(found.len(), TOP_K);
                        found
                    })
                },
            );
        }
        indexes.push((rows, index));
    }
    group.finish();

    // Saving dumps the graph, hashes it and renames it into place; nothing is fsynced,
    // and loading reads files the page cache still holds.
    let dir = tempfile::Builder::new()
        .prefix("gdb-bench-hnsw-")
        .tempdir_in(knobs::data_root())
        .expect("snapshot dir");
    let mut group = c.benchmark_group("vector_index/snapshot");
    crit::io_bound(&mut group);
    for (rows, index) in &mut indexes {
        let name = format!("bench-{rows}");
        group.throughput(Throughput::Elements(*rows as u64));
        group.bench_function(BenchmarkId::new("save", label(*rows, dims)), |b| {
            b.iter(|| index.save_snapshot(dir.path(), &name).expect("save"))
        });
        // Written here as well, so `load` works when a filter skips `save`.
        index.save_snapshot(dir.path(), &name).expect("save");
        group.bench_function(BenchmarkId::new("load", label(*rows, dims)), |b| {
            b.iter_batched(
                || (),
                |()| {
                    HnswIndexState::load_snapshot(
                        dir.path(),
                        &name,
                        VectorOpClass::L2,
                        HnswOptions::default(),
                        dims as u32,
                    )
                    .expect("load")
                },
                BatchSize::PerIteration,
            )
        });
    }
    group.finish();
}

/// `vector` literal in pgvector's text format.
fn literal(vector: &[f32]) -> String {
    let values: Vec<String> = vector.iter().map(f32::to_string).collect();
    format!("[{}]", values.join(","))
}

struct Sql<'rt> {
    runtime: &'rt Runtime,
    session: Session<MemoryStorage>,
}

impl Sql<'_> {
    fn exec(&mut self, sql: &str) -> Vec<ExecResult> {
        self.runtime
            .block_on(self.session.execute(sql))
            .unwrap_or_else(|e| panic!("statement failed: {e}\n{:.200}", sql))
    }

    fn top_k(&mut self, sql: &str) {
        match self.exec(black_box(sql)).last() {
            Some(ExecResult::Rows { rows, .. }) => assert_eq!(rows.len(), TOP_K),
            other => panic!("expected rows, got {other:?}"),
        }
    }

    /// Fails unless the planner answers `sql` the way the benchmark id claims.
    fn assert_uses_index(&mut self, sql: &str, expected: bool) {
        let plan = format!("{:?}", self.exec(&format!("EXPLAIN {sql}")));
        assert_eq!(plan.contains("Ann Index Scan"), expected, "{plan}");
    }
}

/// `ORDER BY v <=> $query LIMIT 10` through the whole statement pipeline.
///
/// `hnsw_index` uses the index: the smaller table is below the engine's exact-scan floor
/// and gets a linear scan inside the index, the larger one is a graph search. `seq_scan`
/// answers the same queries with the index disabled. The query vector is parsed from its
/// text literal on every execution, as a client without bound parameters would have it.
fn sql_path(c: &mut Criterion) {
    const CREATE_INDEX: &str = "CREATE INDEX items_v ON items USING hnsw (v vector_cosine_ops)";
    let runtime = rt::current_thread();
    let dims = dims();

    for rows in knobs::sweep(&[500], &[1_000, 10_000], &[1_000, 10_000, 100_000]) {
        let data = Dataset::new(rows, dims);
        let queries: Vec<String> = data
            .queries
            .iter()
            .map(|query| {
                format!(
                    "SELECT id FROM items ORDER BY v <=> '{}'::vector LIMIT {TOP_K}",
                    literal(query)
                )
            })
            .collect();

        let db = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"));
        let mut sql = Sql {
            runtime: &runtime,
            session: Session::new(db, "guardian"),
        };
        sql.exec(&format!(
            "CREATE EXTENSION vector; CREATE TABLE items (id int PRIMARY KEY, v vector({dims}))"
        ));
        for (chunk, vectors) in data.corpus.chunks(1_000).enumerate() {
            let values: Vec<String> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| format!("({}, '{}')", chunk * 1_000 + i, literal(v)))
                .collect();
            sql.exec(&format!("INSERT INTO items VALUES {}", values.join(",")));
        }

        // `CREATE INDEX` only records the index; the graph is built by the first query
        // that needs it, so both are timed together.
        let mut group = c.benchmark_group("vector_index/sql_create_index");
        crit::io_bound(&mut group);
        group.sample_size(10);
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(
            BenchmarkId::new("with_first_query", label(rows, dims)),
            |b| {
                b.iter_custom(|iterations| {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        sql.exec(CREATE_INDEX);
                        sql.top_k(&queries[0]);
                        elapsed += start.elapsed();
                        sql.exec("DROP INDEX items_v");
                    }
                    elapsed
                })
            },
        );
        group.finish();

        sql.exec(CREATE_INDEX);
        let mut group = c.benchmark_group("vector_index/sql_top_k");
        crit::io_bound(&mut group);
        for (name, setting) in [("hnsw_index", "on"), ("seq_scan", "off")] {
            sql.exec(&format!("SET enable_indexscan = {setting}"));
            sql.assert_uses_index(&queries[0], setting == "on");
            // Builds the graph, if this is the first indexed query.
            sql.top_k(&queries[0]);
            group.bench_function(BenchmarkId::new(name, label(rows, dims)), |b| {
                let mut next = queries.iter().cycle();
                b.iter(|| sql.top_k(next.next().expect("cycle")))
            });
        }
        group.finish();
    }
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = bulk_build, serial_insert, search_and_snapshot, sql_path
}
criterion_main!(benches);
