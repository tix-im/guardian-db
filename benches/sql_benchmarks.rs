#![cfg(feature = "sql")]
//! SQL engine benchmarks: the PostgreSQL-dialect engine over in-memory and over
//! replicated storage.
//!
//! ```bash
//! cargo bench --features sql --bench sql_benchmarks
//! cargo bench --features sql --bench sql_benchmarks -- sql/memory/point_select
//! ```
//!
//! # Reading the numbers
//!
//! The engine operates on a decoded view of each whole table. `MemoryStorage` reports a
//! per-table change counter, so that view is cached and reads share it. A row write
//! invalidates it, so the first statement after a write decodes the table again, and
//! write latency grows with table size. All write benchmarks here start from that state
//! (the previous statement was a write), which is what a run of writes looks like.
//!
//! `sql/replicated/*` runs the same statements over a GuardianDB document store
//! ([`open_sql`]). That backend deliberately reports no change counter, because peer
//! writes reach its index without passing through the SQL layer. Every statement
//! therefore rescans and decodes the whole table, reads included. The gap to
//! `sql/memory/*` is the cost being shown, and it is why the tables stay at or below
//! 1000 rows there. The node has no peers: this is local latency, not replication.
//!
//! Both halves use the same schema with fixed-width text keys. Replicated storage needs
//! them (see `payload::key`); sharing them keeps the two comparable.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::BenchNode;
use common::{knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::sql::{
    Database, ExecResult, MemoryStorage, RelationalStorage, Session, SqlValue, open_sql,
};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

/// Rows per seeding statement. Bounds the size of the SQL text of large tables.
const SEED_CHUNK: usize = 10_000;
/// Distinct `tenant` values; an equality filter selects 1% of the table.
const TENANTS: usize = 100;
const PAYLOAD_BYTES: usize = 64;

/// `tenant_indexed` and `tenant_plain` hold the same value, so filters on them return
/// the same rows and differ only in whether an index can answer them.
const SCHEMA: &str = "CREATE TABLE items (
        id text PRIMARY KEY,
        tenant_indexed text NOT NULL,
        tenant_plain text NOT NULL,
        counter int NOT NULL,
        payload text NOT NULL
     );
     CREATE INDEX items_tenant_idx ON items (tenant_indexed);";

/// One session and the runtime that drives it.
///
/// Statements go through `block_on` rather than `to_async`: they need `&mut Session`,
/// which an `async` benchmark closure cannot lend out.
struct Sql<'rt, S: RelationalStorage> {
    runtime: &'rt Runtime,
    session: Session<S>,
}

impl<'rt, S: RelationalStorage> Sql<'rt, S> {
    fn new(runtime: &'rt Runtime, db: Arc<Database<S>>) -> Self {
        Self {
            runtime,
            session: Session::new(db, "guardian"),
        }
    }

    fn exec(&mut self, sql: &str) -> Vec<ExecResult> {
        self.runtime
            .block_on(self.session.execute(sql))
            .unwrap_or_else(|e| panic!("statement failed: {e}\n{:.200}", sql))
    }

    /// Runs a query and checks its cardinality: an empty result would be fast and wrong.
    fn expect_rows(&mut self, sql: &str, expected: usize) {
        let results = self.exec(black_box(sql));
        match results.last() {
            Some(ExecResult::Rows { rows, .. }) => assert_eq!(rows.len(), expected, "{sql}"),
            other => panic!("expected rows from `{sql}`, got {other:?}"),
        }
        black_box(results);
    }

    /// Runs a write and checks its command tag.
    fn expect_tag(&mut self, sql: &str, expected: &str) {
        let results = self.exec(black_box(sql));
        assert_eq!(
            results.last().map(ExecResult::command_tag).as_deref(),
            Some(expected)
        );
    }

    /// Times `statement`, undoing its effect with `cleanup` off the clock so the table
    /// keeps its size. `cleanup` also leaves the decoded-table cache cold, see the
    /// module docs.
    fn time_with_cleanup(
        &mut self,
        iterations: u64,
        statement: &str,
        expected_tag: &str,
        cleanup: &str,
    ) -> Duration {
        let mut elapsed = Duration::ZERO;
        for _ in 0..iterations {
            let start = Instant::now();
            self.expect_tag(statement, expected_tag);
            elapsed += start.elapsed();
            self.exec(cleanup);
        }
        elapsed
    }

    fn create_items(&mut self, rows: usize) {
        self.exec(SCHEMA);
        for first in (0..rows).step_by(SEED_CHUNK) {
            let count = SEED_CHUNK.min(rows - first);
            self.expect_tag(&insert_items(first, count), &format!("INSERT 0 {count}"));
        }
    }
}

fn memory_sql(runtime: &Runtime) -> Sql<'_, MemoryStorage> {
    let db = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"));
    Sql::new(runtime, db)
}

fn tenant(index: usize) -> String {
    format!("tenant-{:03}", index % TENANTS)
}

/// `INSERT` of `count` consecutive rows starting at `first`.
fn insert_items(first: usize, count: usize) -> String {
    let rows: Vec<String> = (first..first + count)
        .map(|i| {
            format!(
                "('{}', '{tenant}', '{tenant}', {i}, '{}')",
                payload::key(i as u64),
                payload::text(i as u64, PAYLOAD_BYTES),
                tenant = tenant(i),
            )
        })
        .collect();
    format!("INSERT INTO items VALUES {}", rows.join(", "))
}

fn delete_items(first: usize, count: usize) -> String {
    format!(
        "DELETE FROM items WHERE counter >= {first} AND counter < {}",
        first + count
    )
}

/// Keys visited in a fixed pseudo-random order, so no benchmark hits one row forever.
fn shuffled_keys(rows: usize) -> Vec<String> {
    let mut rng = fastrand::Rng::with_seed(knobs::seed());
    let mut keys: Vec<String> = (0..rows as u64).map(payload::key).collect();
    rng.shuffle(&mut keys);
    keys.truncate(1024);
    keys
}

fn select_by_key(key: &str) -> String {
    format!("SELECT id, counter, payload FROM items WHERE id = '{key}'")
}

fn table_sizes() -> Vec<usize> {
    knobs::sweep(&[100], &[1_000, 10_000], &[1_000, 10_000, 100_000])
}

/// Row writes. Every statement pays for decoding the table once (module docs), so the
/// multi-row variant shows how far batching amortises that.
fn memory_writes(c: &mut Criterion) {
    let runtime = rt::current_thread();
    for rows in table_sizes() {
        let mut sql = memory_sql(&runtime);
        sql.create_items(rows);

        let mut group = c.benchmark_group("sql/memory/insert");
        crit::io_bound(&mut group);
        for batch in [1, 100] {
            let insert = insert_items(rows, batch);
            let delete = delete_items(rows, batch);
            group.throughput(Throughput::Elements(batch as u64));
            group.bench_function(BenchmarkId::new(format!("rows_{batch}"), rows), |b| {
                b.iter_custom(|iterations| {
                    sql.time_with_cleanup(
                        iterations,
                        &insert,
                        &format!("INSERT 0 {batch}"),
                        &delete,
                    )
                })
            });
        }
        group.finish();

        let updates: Vec<String> = shuffled_keys(rows)
            .iter()
            .map(|key| format!("UPDATE items SET payload = 'updated' WHERE id = '{key}'"))
            .collect();
        let mut group = c.benchmark_group("sql/memory/update_by_key");
        crit::io_bound(&mut group);
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            let mut next = updates.iter().cycle();
            b.iter(|| sql.expect_tag(next.next().expect("cycle"), "UPDATE 1"))
        });
        group.finish();

        let replacements: Vec<(String, String)> = (0..rows.min(1024))
            .map(|i| {
                let key = payload::key(i as u64);
                (
                    format!("DELETE FROM items WHERE id = '{key}'"),
                    insert_items(i, 1),
                )
            })
            .collect();
        let mut group = c.benchmark_group("sql/memory/delete_reinsert");
        crit::io_bound(&mut group);
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            let mut next = replacements.iter().cycle();
            b.iter(|| {
                let (delete, insert) = next.next().expect("cycle");
                sql.expect_tag(delete, "DELETE 1");
                sql.expect_tag(insert, "INSERT 0 1");
            })
        });
        group.finish();
    }
}

/// Ten single-row updates, as one transaction and as ten autocommit statements.
///
/// Inside a transaction the shared table cache is bypassed once writes are staged: each
/// statement merges the committed rows with the staged ones and decodes the result.
fn memory_transaction(c: &mut Criterion) {
    const WRITES: usize = 10;
    let runtime = rt::current_thread();
    let mut group = c.benchmark_group("sql/memory/ten_updates");
    crit::io_bound(&mut group);
    group.throughput(Throughput::Elements(WRITES as u64));
    for rows in table_sizes() {
        let mut sql = memory_sql(&runtime);
        sql.create_items(rows);
        let updates: String = shuffled_keys(rows)
            .iter()
            .take(WRITES)
            .map(|key| format!("UPDATE items SET counter = counter + 1 WHERE id = '{key}';"))
            .collect();
        let transaction = format!("BEGIN; {updates} COMMIT");

        group.bench_function(BenchmarkId::new("transaction", rows), |b| {
            b.iter(|| sql.expect_tag(&transaction, "COMMIT"))
        });
        group.bench_function(BenchmarkId::new("autocommit", rows), |b| {
            b.iter(|| sql.expect_tag(&updates, "UPDATE 1"))
        });
    }
    group.finish();
}

/// Reads against a warm decoded-table cache.
fn memory_reads(c: &mut Criterion) {
    let runtime = rt::current_thread();
    for rows in table_sizes() {
        let mut sql = memory_sql(&runtime);
        sql.create_items(rows);
        let selects: Vec<String> = shuffled_keys(rows)
            .iter()
            .map(|k| select_by_key(k))
            .collect();

        let mut group = c.benchmark_group("sql/memory/point_select");
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            let mut next = selects.iter().cycle();
            b.iter(|| sql.expect_rows(next.next().expect("cycle"), 1))
        });
        group.finish();

        // There is no ordered index: the range is found by scanning, then sorted.
        let mut group = c.benchmark_group("sql/memory/range_order_limit");
        let first = rows / 2;
        let query = format!(
            "SELECT id, counter FROM items WHERE counter >= {first} AND counter < {} \
             ORDER BY counter DESC LIMIT 20",
            first + 50
        );
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            b.iter(|| sql.expect_rows(&query, 20))
        });
        group.finish();

        let mut group = c.benchmark_group("sql/memory/filter_one_percent");
        for (name, column) in [("indexed", "tenant_indexed"), ("unindexed", "tenant_plain")] {
            let query = format!(
                "SELECT id, counter FROM items WHERE {column} = '{}'",
                tenant(7)
            );
            group.bench_function(BenchmarkId::new(name, rows), |b| {
                b.iter(|| sql.expect_rows(&query, rows / TENANTS))
            });
        }
        group.finish();

        let mut group = c.benchmark_group("sql/memory/aggregate");
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(BenchmarkId::new("count", rows), |b| {
            b.iter(|| sql.expect_rows("SELECT count(*) FROM items", 1))
        });
        group.bench_function(BenchmarkId::new("group_by", rows), |b| {
            b.iter(|| {
                sql.expect_rows(
                    "SELECT tenant_plain, count(*), sum(counter) FROM items GROUP BY tenant_plain",
                    TENANTS,
                )
            })
        });
        group.finish();
    }
}

/// Inner equi-join of `items` with a 100-row `tenants` table.
///
/// Joins run as nested loops whatever the indexes, evaluating the predicate for every
/// pair, so cost follows `rows * 100`. That is why the 100k-row table of the full
/// profile is left out.
fn memory_join(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let mut group = c.benchmark_group("sql/memory/join_100");
    crit::io_bound(&mut group);
    for rows in knobs::sweep(&[100], &[1_000, 10_000], &[1_000, 10_000]) {
        let mut sql = memory_sql(&runtime);
        sql.create_items(rows);
        sql.exec("CREATE TABLE tenants (name text PRIMARY KEY, plan text)");
        let tenants: Vec<String> = (0..TENANTS)
            .map(|i| format!("('{}', 'plan-{}')", tenant(i), i % 3))
            .collect();
        sql.exec(&format!("INSERT INTO tenants VALUES {}", tenants.join(",")));

        group.throughput(Throughput::Elements((rows * TENANTS) as u64));
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            b.iter(|| {
                sql.expect_rows(
                    "SELECT i.id, t.plan FROM items i JOIN tenants t ON i.tenant_plain = t.name",
                    rows,
                )
            })
        });
    }
    group.finish();
}

/// A parameterised point select, parsed once or on every execution. The difference is
/// what a client saves by keeping a [`guardian_db::sql::Prepared`] around.
fn memory_prepared(c: &mut Criterion) {
    const QUERY: &str = "SELECT id, counter, payload FROM items WHERE id = $1";
    let runtime = rt::current_thread();
    let rows = knobs::pick(100, 1_000, 1_000);
    let mut sql = memory_sql(&runtime);
    sql.create_items(rows);
    let params: Vec<[SqlValue; 1]> = shuffled_keys(rows)
        .into_iter()
        .map(|key| [SqlValue::Text(key)])
        .collect();

    fn run(
        sql: &mut Sql<'_, MemoryStorage>,
        prepared: &guardian_db::sql::Prepared,
        params: &[SqlValue],
    ) {
        let result = sql
            .runtime
            .block_on(sql.session.execute_one(&prepared.statement, params))
            .expect("execute prepared");
        match &result {
            ExecResult::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("expected rows, got {other:?}"),
        }
        black_box(result);
    }

    let mut group = c.benchmark_group("sql/memory/prepared_point_select");
    group.bench_function("parse_once", |b| {
        let prepared = sql.session.prepare(QUERY).expect("prepare");
        let mut next = params.iter().cycle();
        b.iter(|| run(&mut sql, &prepared, next.next().expect("cycle")))
    });
    group.bench_function("parse_every_time", |b| {
        let mut next = params.iter().cycle();
        b.iter(|| {
            let prepared = sql.session.prepare(black_box(QUERY)).expect("prepare");
            run(&mut sql, &prepared, next.next().expect("cycle"))
        })
    });
    group.finish();
}

/// The core statements over a GuardianDB document store on one node (module docs).
fn replicated(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());

    for rows in knobs::sweep(&[50], &[100, 1_000], &[100, 1_000]) {
        let name = common::node::unique_name("bench-sql");
        let db = runtime
            .block_on(open_sql(&node.db, &name))
            .expect("open replicated SQL database");
        let mut sql = Sql::new(&runtime, db);
        sql.create_items(rows);

        let selects: Vec<String> = shuffled_keys(rows)
            .iter()
            .map(|k| select_by_key(k))
            .collect();
        let mut group = c.benchmark_group("sql/replicated/point_select");
        crit::io_bound(&mut group);
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            let mut next = selects.iter().cycle();
            b.iter(|| sql.expect_rows(next.next().expect("cycle"), 1))
        });
        group.finish();

        let first = rows / 2;
        let scan = format!(
            "SELECT id, counter FROM items WHERE counter >= {first} \
             ORDER BY counter DESC LIMIT 20"
        );
        let mut group = c.benchmark_group("sql/replicated/range_order_limit");
        crit::io_bound(&mut group);
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            b.iter(|| sql.expect_rows(&scan, 20))
        });
        group.finish();

        let mut group = c.benchmark_group("sql/replicated/count");
        crit::io_bound(&mut group);
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(BenchmarkId::from_parameter(rows), |b| {
            b.iter(|| sql.expect_rows("SELECT count(*) FROM items", 1))
        });
        group.finish();

        let insert = insert_items(rows, 1);
        let delete = delete_items(rows, 1);
        let mut group = c.benchmark_group("sql/replicated/insert");
        crit::io_bound(&mut group);
        group.bench_function(BenchmarkId::new("rows_1", rows), |b| {
            b.iter_custom(|iterations| {
                sql.time_with_cleanup(iterations, &insert, "INSERT 0 1", &delete)
            })
        });
        group.finish();

        // Every row must still be there: a storage key problem would have shrunk the
        // table under the benchmarks without any statement failing.
        sql.expect_rows("SELECT id FROM items", rows);
    }

    runtime.block_on(node.shutdown());
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = memory_writes, memory_transaction, memory_reads, memory_join, memory_prepared,
        replicated
}
criterion_main!(benches);
