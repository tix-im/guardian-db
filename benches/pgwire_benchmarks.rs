#![cfg(feature = "pgwire")]
//! PostgreSQL wire-protocol benchmarks: what the gateway adds on top of the SQL engine.
//!
//! ```bash
//! cargo bench --features pgwire --bench pgwire_benchmarks
//! cargo bench --features pgwire --bench pgwire_benchmarks -- pgwire/fetch_rows
//! ```
//!
//! A real client (`tokio-postgres`) talks to [`serve_on`] over loopback TCP in the same
//! process and on the same runtime. Storage is in memory and tables are small, so the
//! wire layer dominates. Groups that run a statement also run it on an in-process
//! [`Session`] under the id `engine`: the difference to that baseline is the protocol,
//! the socket round trips and the client's own decoding.
//!
//! The server accepts any credentials (its startup handler does no authentication), so
//! `pgwire/connect` measures TCP connect plus the startup handshake, not password
//! hashing.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::{knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::pgwire::serve_on;
use guardian_db::sql::{Database, ExecResult, MemoryStorage, Session};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::{JoinHandle, JoinSet};
use tokio_postgres::types::Type;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

const ROWS: usize = 1_000;
const PAYLOAD_BYTES: usize = 64;
const POINT_SELECT: &str = "SELECT id, counter, payload FROM items WHERE id = $1";

/// A gateway on an ephemeral loopback port over one seeded table.
struct Server {
    db: Arc<Database<MemoryStorage>>,
    conninfo: String,
    accept_loop: JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let db = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"));
        let rows: Vec<String> = (0..ROWS as u64)
            .map(|i| {
                format!(
                    "('{}', {i}, '{}')",
                    payload::key(i),
                    payload::text(i, PAYLOAD_BYTES)
                )
            })
            .collect();
        let mut session = Session::new(db.clone(), "guardian");
        session
            .execute(&format!(
                "CREATE TABLE items (id text PRIMARY KEY, counter int, payload text);
                 INSERT INTO items VALUES {}",
                rows.join(", ")
            ))
            .await
            .expect("seed table");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local address").port();
        let served = db.clone();
        let accept_loop = tokio::spawn(async move {
            serve_on(listener, served, "guardian")
                .await
                .expect("gateway accept loop");
        });
        Self {
            db,
            conninfo: format!(
                "host=127.0.0.1 port={port} user=guardian password=guardian dbname=app"
            ),
            accept_loop,
        }
    }

    async fn connect(&self) -> Client {
        let (client, connection) = tokio_postgres::connect(&self.conninfo, NoTls)
            .await
            .expect("connect to gateway");
        // Ends by itself once the client is dropped.
        tokio::spawn(connection);
        client
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.accept_loop.abort();
    }
}

/// Keys visited in a fixed pseudo-random order.
fn shuffled_keys() -> Vec<String> {
    let mut keys: Vec<String> = (0..ROWS as u64).map(payload::key).collect();
    fastrand::Rng::with_seed(knobs::seed()).shuffle(&mut keys);
    keys
}

fn point_select_literal(key: &str) -> String {
    format!("SELECT id, counter, payload FROM items WHERE id = '{key}'")
}

/// Runs `sql` over the simple protocol and returns the number of data rows.
async fn simple_rows(client: &Client, sql: &str) -> usize {
    let messages = client.simple_query(sql).await.expect("simple query");
    messages
        .iter()
        .filter(|m| matches!(m, SimpleQueryMessage::Row(_)))
        .count()
}

/// Runs `sql` on an in-process session and returns the number of rows.
fn engine_rows(runtime: &Runtime, session: &mut Session<MemoryStorage>, sql: &str) -> usize {
    let results = runtime.block_on(session.execute(sql)).expect("query");
    match results.last() {
        Some(ExecResult::Rows { rows, .. }) => rows.len(),
        other => panic!("expected rows from `{sql}`, got {other:?}"),
    }
}

fn connect(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let server = runtime.block_on(Server::start());
    let mut group = c.benchmark_group("pgwire/connect");
    // Every iteration leaves a socket in TIME_WAIT; the short I/O window keeps the run
    // well inside the ephemeral port range.
    crit::io_bound(&mut group);
    group.bench_function("startup", |b| {
        b.to_async(&runtime).iter(|| server.connect())
    });
    group.finish();
}

/// One-row lookups by primary key over each protocol flavour.
///
/// - `simple`: `Query` message with the key as a literal, text results.
/// - `extended_prepared`: `Bind`/`Execute` of a statement prepared once, key as a
///   parameter. The gateway still parses the SQL on each execution; what is saved is the
///   prepare round trip.
/// - `extended_unprepared`: a fresh `Parse`/`Describe` round trip before each execution,
///   which is what drivers do for one-off parameterised queries.
///
/// The extended variants use `Client::execute`, which receives the rows and discards them,
/// and check the count in the command tag. `Client::query` cannot be used: the gateway
/// answers `Describe` on a statement with "no columns", and `tokio-postgres` then rejects
/// the rows that follow.
fn point_select(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let server = runtime.block_on(Server::start());
    let client = runtime.block_on(server.connect());
    let keys = shuffled_keys();
    let literals: Vec<String> = keys.iter().map(|k| point_select_literal(k)).collect();

    let mut group = c.benchmark_group("pgwire/point_select");
    group.bench_function("engine", |b| {
        let mut session = Session::new(server.db.clone(), "guardian");
        let mut next = literals.iter().cycle();
        b.iter(|| {
            let sql = next.next().expect("cycle");
            assert_eq!(engine_rows(&runtime, &mut session, black_box(sql)), 1)
        })
    });
    group.bench_function("simple", |b| {
        let mut next = literals.iter().cycle();
        b.to_async(&runtime).iter(|| {
            let sql = next.next().expect("cycle");
            let client = &client;
            async move { assert_eq!(simple_rows(client, sql).await, 1) }
        })
    });
    group.bench_function("extended_prepared", |b| {
        let statement = runtime
            .block_on(client.prepare_typed(POINT_SELECT, &[Type::TEXT]))
            .expect("prepare");
        let mut next = keys.iter().cycle();
        b.to_async(&runtime).iter(|| {
            let key = next.next().expect("cycle");
            let (client, statement) = (&client, &statement);
            async move {
                let rows = client.execute(statement, &[key]).await.expect("execute");
                assert_eq!(rows, 1);
            }
        })
    });
    group.bench_function("extended_unprepared", |b| {
        let mut next = keys.iter().cycle();
        b.to_async(&runtime).iter(|| {
            let key = next.next().expect("cycle");
            let client = &client;
            async move {
                let statement = client
                    .prepare_typed(POINT_SELECT, &[Type::TEXT])
                    .await
                    .expect("prepare");
                let rows = client.execute(&statement, &[key]).await.expect("execute");
                assert_eq!(rows, 1);
            }
        })
    });
    group.finish();
}

/// Result encoding: the same scan returning more and more rows. The table has the same
/// size throughout, so the scan is constant and growth comes from the rows returned.
fn fetch_rows(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let server = runtime.block_on(Server::start());
    let client = runtime.block_on(server.connect());

    let mut group = c.benchmark_group("pgwire/fetch_rows");
    for rows in knobs::sweep(&[1], &[1, 100, ROWS], &[1, 100, ROWS]) {
        let sql = format!("SELECT id, counter, payload FROM items LIMIT {rows}");
        group.throughput(Throughput::Elements(rows as u64));
        group.bench_function(BenchmarkId::new("engine", rows), |b| {
            let mut session = Session::new(server.db.clone(), "guardian");
            b.iter(|| assert_eq!(engine_rows(&runtime, &mut session, black_box(&sql)), rows))
        });
        group.bench_function(BenchmarkId::new("simple", rows), |b| {
            b.to_async(&runtime)
                .iter(|| async { assert_eq!(simple_rows(&client, &sql).await, rows) })
        });
    }
    group.finish();
}

/// Point selects from several connections at once. One iteration is one query per
/// client, so throughput counts queries and flat throughput means no scaling.
fn concurrent_clients(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let server = runtime.block_on(Server::start());
    let queries: Arc<Vec<String>> = Arc::new(
        shuffled_keys()
            .iter()
            .map(|k| point_select_literal(k))
            .collect(),
    );

    let mut group = c.benchmark_group("pgwire/concurrent_clients");
    for count in knobs::sweep(&[2], &[1, 4, 16], &[1, 4, 16, 64]) {
        let clients: Vec<Arc<Client>> = runtime.block_on(async {
            let mut clients = Vec::with_capacity(count);
            for _ in 0..count {
                clients.push(Arc::new(server.connect().await));
            }
            clients
        });
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new("point_select", count), |b| {
            b.to_async(&runtime).iter_custom(|iterations| {
                let (clients, queries) = (clients.clone(), queries.clone());
                async move {
                    let start = Instant::now();
                    let mut tasks = JoinSet::new();
                    for (offset, client) in clients.into_iter().enumerate() {
                        let queries = queries.clone();
                        tasks.spawn(async move {
                            for i in 0..iterations as usize {
                                let sql = &queries[(offset * 61 + i) % queries.len()];
                                assert_eq!(simple_rows(&client, sql).await, 1);
                            }
                        });
                    }
                    while let Some(result) = tasks.join_next().await {
                        result.expect("client task");
                    }
                    start.elapsed()
                }
            })
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = connect, point_select, fetch_rows, concurrent_clients
}
criterion_main!(benches);
