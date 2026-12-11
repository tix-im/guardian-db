//! Instruction and allocation counts of SQL statements on in-memory storage.
//!
//! Deterministic: callgrind simulates the CPU, so the counts do not depend on the load or
//! speed of the machine. Needs valgrind and the matching runner
//! (`cargo install gungraun-runner --version 0.20.0`).
//!
//! ```bash
//! GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench --features callgrind,sql --bench cg_sql
//! cargo run -p guardian-bench -- collect --callgrind-home target/gungraun --out counts.json
//! ```
//!
//! The engine uses `HashMap`s with random seeds, so counts are not exactly reproducible;
//! the observed spread is far below 1%.

use guardian_bench::common::{payload, rt};
use guardian_db::sql::{Database, ExecResult, MemoryStorage, Session};
use gungraun::Dhat;
use gungraun::prelude::*;
use std::hint::black_box;
use std::sync::Arc;
use tokio::runtime::Runtime;

struct Fixture {
    runtime: Runtime,
    session: Session<MemoryStorage>,
}

/// A table with `rows` rows of about 250 bytes, read once so that one-time work of the
/// first statement is done.
fn table(rows: u64) -> Fixture {
    let runtime = rt::current_thread();
    let database = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "bench"));
    let mut session = Session::new(database, "bench");
    runtime.block_on(async {
        // One statement for all rows: inserting them one by one is quadratic, and
        // valgrind runs the setup fifty times slower than usual.
        let rows: Vec<String> = (0..rows)
            .map(|i| {
                format!(
                    "('{}', {}, '{}')",
                    payload::key(i),
                    i % 10,
                    payload::text(i, 200)
                )
            })
            .collect();
        let sql = format!(
            "CREATE TABLE t (id TEXT PRIMARY KEY, bucket INT NOT NULL, payload TEXT NOT NULL);
             INSERT INTO t VALUES {};
             SELECT count(*) FROM t;",
            rows.join(", ")
        );
        session.execute(&sql).await.expect("setup");
    });
    Fixture { runtime, session }
}

fn execute(fixture: &mut Fixture, sql: &str) -> Vec<ExecResult> {
    fixture
        .runtime
        .block_on(fixture.session.execute(black_box(sql)))
        .expect("statement")
}

#[library_benchmark]
#[bench::rows_100(args = (100), setup = table)]
#[bench::rows_1000(args = (1000), setup = table)]
fn select_by_key(mut fixture: Fixture) -> (Fixture, Vec<ExecResult>) {
    let result = execute(
        &mut fixture,
        "SELECT id, payload FROM t WHERE id = 'k0000000000000000042'",
    );
    (fixture, result)
}

#[library_benchmark]
#[bench::rows_1000(args = (1000), setup = table)]
fn aggregate(mut fixture: Fixture) -> (Fixture, Vec<ExecResult>) {
    let result = execute(
        &mut fixture,
        "SELECT bucket, count(*), max(id) FROM t GROUP BY bucket ORDER BY bucket",
    );
    (fixture, result)
}

#[library_benchmark]
#[bench::rows_1000(args = (1000), setup = table)]
fn insert(mut fixture: Fixture) -> (Fixture, Vec<ExecResult>) {
    let result = execute(&mut fixture, "INSERT INTO t VALUES ('new', 1, 'payload')");
    (fixture, result)
}

#[library_benchmark]
#[bench::rows_1000(args = (1000), setup = table)]
fn update_by_key(mut fixture: Fixture) -> (Fixture, Vec<ExecResult>) {
    let result = execute(
        &mut fixture,
        "UPDATE t SET payload = 'changed' WHERE id = 'k0000000000000000042'",
    );
    (fixture, result)
}

library_benchmark_group!(
    name = sql,
    benchmarks = [select_by_key, aggregate, insert, update_by_key]
);

main!(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default()),
    library_benchmark_groups = sql
);
