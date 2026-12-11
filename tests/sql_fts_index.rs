#![cfg(all(feature = "sql", feature = "fts-index"))]
//! End-to-end tests for the tantivy-backed full-text index (RFC 0006 M4):
//! `CREATE INDEX … USING gin` over a tsvector column or
//! `to_tsvector('<config>', <col>)`, the `@@` / `guardian_fts_match` planner
//! hook, BM25 top-k via `guardian_fts_score`, transaction visibility, RLS,
//! persistence and the error-code contract.
//!
//! Correctness baseline: every query result must equal the same query run
//! with `SET enable_indexscan = off` (the exact sequential path).

use guardian_db::sql::engine::{Database, Session};
use guardian_db::sql::{ExecResult, MemoryStorage};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Db = Arc<Database<MemoryStorage>>;

fn db() -> Db {
    Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"))
}

fn session(db: &Db) -> Session<MemoryStorage> {
    Session::new(db.clone(), "guardian")
}

async fn ok(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<ExecResult> {
    s.execute(sql)
        .await
        .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"))
}

async fn err_code(s: &mut Session<MemoryStorage>, sql: &str) -> String {
    match s.execute(sql).await {
        Ok(_) => panic!("expected `{sql}` to fail, but it succeeded"),
        Err(e) => {
            let code = e.sqlstate().to_string();
            assert_ne!(code, "42883", "`{sql}` must never fail with 42883: {e}");
            code
        }
    }
}

#[tokio::test]
async fn reindex_unicode_names_and_empty_schema() {
    let db = db();
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE \"éééééé\" (id int)").await;
    ok(&mut s, "CREATE INDEX \"aaaaaaaaaaé\" ON \"éééééé\" (id)").await;
    ok(&mut s, "CREATE TABLE concurrently_named (id int)").await;
    ok(&mut s, "REINDEX TABLE \"éééééé\"").await;
    ok(&mut s, "REINDEX INDEX \"aaaaaaaaaaé\"").await;
    ok(&mut s, "REINDEX TABLE concurrently_named").await;
    ok(&mut s, "REINDEX TABLE CoNcUrReNtLy concurrently_named").await;
    ok(&mut s, "CREATE SCHEMA empty_reindex_schema").await;
    ok(&mut s, "REINDEX SCHEMA empty_reindex_schema").await;
    assert_eq!(
        err_code(&mut s, "REINDEX SCHEMA missing_reindex_schema").await,
        "3F000"
    );
}

#[tokio::test]
async fn planner_preserves_keyword_windows_volatile_and_locks() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TABLE kw (id int PRIMARY KEY, \"select\" text)",
    )
    .await;
    ok(
        &mut s,
        "CREATE INDEX kw_idx ON kw USING gin (to_tsvector('simple', \"select\"))",
    )
    .await;
    ok(
        &mut s,
        "INSERT INTO kw VALUES (1, 'fox'), (2, 'fox fox'), (3, 'dog')",
    )
    .await;
    let query = "SELECT id FROM kw WHERE to_tsvector('simple', \"select\") @@ to_tsquery('simple', 'fox') ORDER BY id";
    assert_eq!(same(&mut s, query).await.len(), 2);
    assert!(uses(
        &explain(&mut s, query).await,
        "Fts Index Scan using kw_idx"
    ));

    let window = "SELECT id, count(*) OVER () FROM kw WHERE guardian_fts_match(to_tsvector('simple', \"select\"), 'fox') ORDER BY guardian_fts_score(to_tsvector('simple', \"select\"), 'fox') DESC LIMIT 1";
    assert_eq!(same(&mut s, window).await[0][1], "2");
    assert!(!uses(&explain(&mut s, window).await, "Fts Top-K Scan"));
    let volatile = "SELECT id FROM kw WHERE guardian_fts_match(to_tsvector('simple', \"select\"), 'fox') AND gen_random_uuid() IS NOT NULL ORDER BY guardian_fts_score(to_tsvector('simple', \"select\"), 'fox') DESC LIMIT 1";
    assert!(!uses(&explain(&mut s, volatile).await, "Fts Top-K Scan"));
    for filter in [
        "trim(gen_random_uuid()::text) IS NOT NULL",
        "substring(gen_random_uuid()::text from 1 for 1) IS NOT NULL",
        "position('a' in gen_random_uuid()::text) > 0",
        "'a' = ANY(ARRAY[gen_random_uuid()::text])",
    ] {
        let sql = format!(
            "SELECT id FROM kw WHERE guardian_fts_match(to_tsvector('simple', \"select\"), 'fox') AND {filter} ORDER BY guardian_fts_score(to_tsvector('simple', \"select\"), 'fox') DESC LIMIT 1"
        );
        assert!(
            !uses(&explain(&mut s, &sql).await, "Fts Top-K Scan"),
            "{filter}"
        );
    }
    let order_window = "SELECT id FROM kw WHERE guardian_fts_match(to_tsvector('simple', \"select\"), 'fox') ORDER BY guardian_fts_score(to_tsvector('simple', \"select\"), 'fox') DESC, count(*) OVER () LIMIT 1";
    assert!(!uses(
        &explain(&mut s, order_window).await,
        "Fts Top-K Scan"
    ));
    let volatile_query = "SELECT id FROM kw WHERE guardian_fts_match(to_tsvector('simple', \"select\"), gen_random_uuid()::text)";
    assert!(!uses(
        &explain(&mut s, volatile_query).await,
        "Fts Index Scan"
    ));
    assert_eq!(col(&mut s, "SELECT id FROM kw WHERE guardian_fts_score(to_tsvector('simple', \"select\"), 'fox') > 0 ORDER BY id FOR UPDATE").await, vec!["1", "2"]);
}

/// Calls that are constant within a statement still use the index: the
/// one-argument forms (default configuration) and immutable builtins.
#[tokio::test]
async fn statement_stable_calls_use_the_index() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TABLE d (id int PRIMARY KEY, title text, tsv tsvector)",
    )
    .await;
    ok(&mut s, "CREATE INDEX d_tsv ON d USING gin (tsv)").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, 'A', to_tsvector('english', 'quick foxes')), \
         (2, 'B', to_tsvector('english', 'lazy dog'))",
    )
    .await;
    for query in [
        "to_tsquery('foxes')",
        "plainto_tsquery('foxes')",
        "to_tsquery('english', lower('FOXES'))",
    ] {
        let sql = format!("SELECT id FROM d WHERE tsv @@ {query}");
        assert_eq!(same(&mut s, &sql).await, vec![vec!["1".to_string()]]);
        assert!(
            uses(&explain(&mut s, &sql).await, "Fts Index Scan using d_tsv"),
            "{query}"
        );
    }
    let topk = "SELECT id FROM d WHERE guardian_fts_match(tsv, 'foxes') AND lower(title) = 'a' \
                ORDER BY guardian_fts_score(tsv, 'foxes') DESC LIMIT 1";
    assert_eq!(same(&mut s, topk).await, vec![vec!["1".to_string()]]);
    assert!(uses(&explain(&mut s, topk).await, "Fts Top-K Scan"));
}

#[tokio::test]
async fn reordered_thesauri_rebuild_expression_index() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TEXT SEARCH DICTIONARY first (TEMPLATE = thesaurus, THESAURUS = 'fox:wolf')",
    )
    .await;
    ok(
        &mut s,
        "CREATE TEXT SEARCH DICTIONARY second (TEMPLATE = thesaurus, THESAURUS = 'wolf:bear')",
    )
    .await;
    ok(
        &mut s,
        "CREATE TABLE dict_docs (id int PRIMARY KEY, body text)",
    )
    .await;
    ok(
        &mut s,
        "CREATE INDEX dict_idx ON dict_docs USING gin (to_tsvector('simple', body))",
    )
    .await;
    ok(&mut s, "INSERT INTO dict_docs VALUES (1, 'fox')").await;
    let q = "SELECT id FROM dict_docs WHERE to_tsvector('simple', body) @@ to_tsquery('simple', 'bear')";
    assert_eq!(same(&mut s, q).await.len(), 1);
    ok(&mut s, "DROP TEXT SEARCH DICTIONARY first").await;
    ok(
        &mut s,
        "CREATE TEXT SEARCH DICTIONARY first (TEMPLATE = thesaurus, THESAURUS = 'fox:wolf')",
    )
    .await;
    assert!(same(&mut s, q).await.is_empty());
}

/// All rows rendered as text (NULL → "NULL").
async fn rows(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<Vec<String>> {
    match ok(s, sql).await.pop() {
        Some(ExecResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|v| v.to_text().unwrap_or_else(|| "NULL".into()))
                    .collect()
            })
            .collect(),
        other => panic!("`{sql}` did not produce rows: {other:?}"),
    }
}

/// First column of every row.
async fn col(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<String> {
    rows(s, sql)
        .await
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect()
}

async fn explain(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<String> {
    col(s, &format!("EXPLAIN {sql}")).await
}

fn uses(notes: &[String], prefix: &str) -> bool {
    notes.iter().any(|n| n.starts_with(prefix))
}

/// Run `sql` through the index and with `enable_indexscan = off`; assert
/// identical results and return them.
async fn same(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<Vec<String>> {
    let indexed = rows(s, sql).await;
    ok(s, "SET enable_indexscan = off").await;
    let exact = rows(s, sql).await;
    ok(s, "SET enable_indexscan = on").await;
    assert_eq!(
        indexed, exact,
        "index result diverged from exact for `{sql}`"
    );
    indexed
}

/// Tiny deterministic PRNG (no dev-dependency).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const VOCAB: &[&str] = &[
    "cat",
    "cats",
    "dog",
    "dogs",
    "running",
    "runner",
    "jumps",
    "quick",
    "brown",
    "fox",
    "lazy",
    "the",
    "and",
    "rat",
    "fat",
    "zebra",
    "apple",
    "apples",
    "banana",
    "orange",
    "state-of-the-art",
    "data",
    "database",
    "search",
    "searching",
    "index",
    "indexes",
    "tantivy",
    "guardian",
    "peer",
];

fn sentence(rng: &mut Lcg) -> String {
    let n = rng.below(9);
    (0..n)
        .map(|_| VOCAB[rng.below(VOCAB.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

/// `docs(id, body, tsv)` with a gin index on `tsv` (column index) and
/// another table `edocs(id, body)` with an expression index.
async fn seed(s: &mut Session<MemoryStorage>, n: usize, seed: u64) {
    ok(
        s,
        "CREATE TABLE docs (id int PRIMARY KEY, body text, tsv tsvector)",
    )
    .await;
    ok(s, "CREATE INDEX docs_tsv_idx ON docs USING gin (tsv)").await;
    ok(s, "CREATE TABLE edocs (id int PRIMARY KEY, body text)").await;
    ok(
        s,
        "CREATE INDEX edocs_fts ON edocs USING gin (to_tsvector('english', body))",
    )
    .await;
    let mut rng = Lcg(seed);
    for i in 0..n {
        let body = sentence(&mut rng);
        // Some NULLs and empty documents.
        if i % 17 == 5 {
            ok(s, &format!("INSERT INTO docs VALUES ({i}, NULL, NULL)")).await;
            ok(s, &format!("INSERT INTO edocs VALUES ({i}, NULL)")).await;
        } else {
            ok(
                s,
                &format!(
                    "INSERT INTO docs VALUES ({i}, '{body}', to_tsvector('english', '{body}'))"
                ),
            )
            .await;
            ok(s, &format!("INSERT INTO edocs VALUES ({i}, '{body}')")).await;
        }
    }
}

const TSQUERIES: &[&str] = &[
    "cat",
    "cat & dog",
    "cat | zebra",
    "!cat",
    "!cat & !dog",
    "(cat | rat) & fat",
    "run",
    "quick & !brown",
    "apple | banana | orange",
    "index & search",
    "nothing",
];

const GQUERIES: &[&str] = &[
    "cat",
    "cats dogs",
    "cat OR zebra",
    "NOT cat",
    "-cat dog",
    "\"quick brown\"",
    "\"brown fox\"",
    "\"state-of-the-art\"",
    "appl*",
    "dat*",
    "zebre~1",
    "serch~2",
    "(cat OR rat) AND fat",
    "cat^2 dog",
    "running",
    "the",
    "+fox -lazy",
];

// ---------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ddl_validation_and_error_codes() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TABLE t (id int, body text, tsv tsvector, n int, tags int[])",
    )
    .await;
    // Happy paths.
    ok(&mut s, "CREATE INDEX t_tsv ON t USING gin (tsv)").await;
    ok(
        &mut s,
        "CREATE INDEX t_tsv_ops ON t USING gin (tsv tsvector_ops)",
    )
    .await;
    ok(
        &mut s,
        "CREATE INDEX t_tsv_opts ON t USING gin (tsv) WITH (fastupdate = off, gin_pending_list_limit = 64)",
    )
    .await;
    ok(
        &mut s,
        "CREATE INDEX t_expr ON t USING gin (to_tsvector('english', body))",
    )
    .await;
    ok(
        &mut s,
        "CREATE INDEX ON t USING gin (to_tsvector('simple'::regconfig, body))",
    )
    .await;
    // gin over another type keeps the ordered-index semantics.
    ok(&mut s, "CREATE INDEX t_n_gin ON t USING gin (n)").await;

    // Rejections.
    let cases: &[(&str, &str)] = &[
        ("CREATE UNIQUE INDEX ON t USING gin (tsv)", "0A000"),
        ("CREATE INDEX ON t USING gin (tsv) INCLUDE (n)", "0A000"),
        ("CREATE INDEX ON t USING gin (tsv) WHERE n > 1", "0A000"),
        ("CREATE INDEX ON t USING gin (tsv, n)", "0A000"),
        ("CREATE INDEX ON t USING gin (to_tsvector(body))", "42P17"),
        (
            "CREATE INDEX ON t USING gin (to_tsvector(body, body))",
            "0A000",
        ),
        (
            "CREATE INDEX ON t USING gin (to_tsvector('english', lower(body)))",
            "0A000",
        ),
        (
            "CREATE INDEX ON t USING gin (to_tsvector('nope', body))",
            "42704",
        ),
        (
            "CREATE INDEX ON t USING gin (to_tsvector('english', n))",
            "42804",
        ),
        ("CREATE INDEX ON t USING gin (tsv bogus_ops)", "42704"),
        (
            "CREATE INDEX ON t USING gin (tsv) WITH (bogus = 1)",
            "22023",
        ),
        ("CREATE INDEX ON t USING gin (lower(body))", "0A000"),
    ];
    for (sql, code) in cases {
        assert_eq!(&err_code(&mut s, sql).await, code, "for `{sql}`");
    }

    // Introspection: real method and expression.
    let defs = col(
        &mut s,
        "SELECT indexdef FROM pg_indexes WHERE tablename = 't' ORDER BY indexname",
    )
    .await;
    assert!(
        defs.contains(
            &"CREATE INDEX t_expr ON public.t USING gin (to_tsvector('english'::regconfig, body))"
                .to_string()
        ),
        "{defs:?}"
    );
    assert!(
        defs.contains(&"CREATE INDEX t_tsv ON public.t USING gin (tsv)".to_string()),
        "{defs:?}"
    );
    assert!(
        defs.contains(&"CREATE INDEX t_to_tsvector_idx ON public.t USING gin (to_tsvector('simple'::regconfig, body))".to_string()),
        "{defs:?}"
    );
    let ams = col(&mut s, "SELECT amname FROM pg_am ORDER BY amname").await;
    assert!(ams.contains(&"gin".to_string()) && ams.contains(&"hnsw".to_string()));
    assert_eq!(
        col(&mut s, "SHOW guardian.enable_fts_index").await,
        vec!["on".to_string()]
    );
}

// ---------------------------------------------------------------------------
// Planner + equivalence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn explain_shows_index_use() {
    let db = db();
    let mut s = session(&db);
    seed(&mut s, 40, 7).await;
    let q = "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', 'cat')";
    let notes = explain(&mut s, q).await;
    assert!(
        uses(&notes, "Fts Index Scan using docs_tsv_idx on docs"),
        "{notes:?}"
    );
    // Reversed operands and the guardian function.
    let notes = explain(
        &mut s,
        "SELECT id FROM docs WHERE to_tsquery('english', 'cat') @@ tsv AND id > 3",
    )
    .await;
    assert!(uses(&notes, "Fts Index Scan"), "{notes:?}");
    let notes = explain(
        &mut s,
        "SELECT id FROM docs WHERE guardian_fts_match(tsv, 'cat OR dog')",
    )
    .await;
    assert!(uses(&notes, "Fts Index Scan"), "{notes:?}");
    // Expression index: the target must be the index expression.
    let notes = explain(
        &mut s,
        "SELECT id FROM edocs WHERE to_tsvector('english', body) @@ to_tsquery('english', 'run')",
    )
    .await;
    assert!(uses(&notes, "Fts Index Scan using edocs_fts"), "{notes:?}");
    let notes = explain(
        &mut s,
        "SELECT id FROM edocs WHERE to_tsvector('simple', body) @@ to_tsquery('simple', 'run')",
    )
    .await;
    assert!(!uses(&notes, "Fts"), "{notes:?}");
    // Disabled paths.
    ok(&mut s, "SET enable_indexscan = off").await;
    assert!(!uses(&explain(&mut s, q).await, "Fts"));
    ok(&mut s, "SET enable_indexscan = on").await;
    ok(&mut s, "SET guardian.enable_fts_index = off").await;
    assert!(!uses(&explain(&mut s, q).await, "Fts"));
    ok(&mut s, "SET guardian.enable_fts_index = on").await;
    // A non-constant query cannot use the index.
    let notes = explain(
        &mut s,
        "SELECT id FROM docs WHERE tsv @@ plainto_tsquery('english', body)",
    )
    .await;
    assert!(!uses(&notes, "Fts"), "{notes:?}");
}

#[tokio::test]
async fn randomized_results_equal_exact_scan() {
    let db = db();
    let mut s = session(&db);
    seed(&mut s, 150, 42).await;
    let mut rng = Lcg(99);
    for round in 0..3 {
        for q in TSQUERIES {
            same(
                &mut s,
                &format!(
                    "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', '{q}') ORDER BY id"
                ),
            )
            .await;
            same(
                &mut s,
                &format!(
                    "SELECT id FROM edocs WHERE to_tsvector('english', body) @@ to_tsquery('english', '{q}') ORDER BY id"
                ),
            )
            .await;
        }
        for q in GQUERIES {
            let q = q.replace('\'', "''");
            same(
                &mut s,
                &format!("SELECT id FROM docs WHERE guardian_fts_match(tsv, '{q}') ORDER BY id"),
            )
            .await;
            same(
                &mut s,
                &format!(
                    "SELECT id FROM edocs WHERE guardian_fts_match(to_tsvector('english', body), '{q}') ORDER BY id"
                ),
            )
            .await;
            // Unordered results come back in the same (row id) order too.
            same(
                &mut s,
                &format!(
                    "SELECT id FROM docs WHERE guardian_fts_match(tsv, '{q}') AND id % 3 = {}",
                    round % 3
                ),
            )
            .await;
        }
        // Intersection of two matches and a btree equality.
        same(
            &mut s,
            "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', 'cat | dog') \
             AND guardian_fts_match(tsv, 'NOT zebra') AND id = 12",
        )
        .await;
        // Writes between rounds: updates, deletes, inserts.
        for _ in 0..20 {
            let id = rng.below(200);
            let body = sentence(&mut rng);
            match rng.below(3) {
                0 => {
                    ok(&mut s, &format!("DELETE FROM docs WHERE id = {id}")).await;
                    ok(&mut s, &format!("DELETE FROM edocs WHERE id = {id}")).await;
                }
                1 => {
                    ok(&mut s, &format!("UPDATE docs SET body = '{body}', tsv = to_tsvector('english', '{body}') WHERE id = {id}")).await;
                    ok(
                        &mut s,
                        &format!("UPDATE edocs SET body = '{body}' WHERE id = {id}"),
                    )
                    .await;
                }
                _ => {
                    ok(&mut s, &format!("DELETE FROM docs WHERE id = {id}")).await;
                    ok(&mut s, &format!("DELETE FROM edocs WHERE id = {id}")).await;
                    ok(&mut s, &format!("INSERT INTO docs VALUES ({id}, '{body}', to_tsvector('english', '{body}'))")).await;
                    ok(
                        &mut s,
                        &format!("INSERT INTO edocs VALUES ({id}, '{body}')"),
                    )
                    .await;
                }
            }
        }
    }
}

#[tokio::test]
async fn delete_then_reinsert_same_pk() {
    let db = db();
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE d (id int PRIMARY KEY, tsv tsvector)").await;
    ok(&mut s, "CREATE INDEX ON d USING gin (tsv)").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, to_tsvector('english', 'cat'))",
    )
    .await;
    let cat = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat')";
    let dog = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'dog')";
    assert_eq!(col(&mut s, cat).await, vec!["1"]);
    ok(&mut s, "DELETE FROM d WHERE id = 1").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, to_tsvector('english', 'dog'))",
    )
    .await;
    // Same PK, version restarts at 1: change detection is by content hash.
    assert!(col(&mut s, cat).await.is_empty());
    assert_eq!(col(&mut s, dog).await, vec!["1"]);
    assert!(uses(&explain(&mut s, dog).await, "Fts Index Scan"));
}

#[tokio::test]
async fn visibility_after_insert_update_delete_truncate() {
    let db = db();
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE d (id int PRIMARY KEY, body text)").await;
    ok(
        &mut s,
        "CREATE INDEX ON d USING gin (to_tsvector('english', body))",
    )
    .await;
    let q = "SELECT id FROM d WHERE to_tsvector('english', body) @@ to_tsquery('english', 'zebra') ORDER BY id";
    assert!(col(&mut s, q).await.is_empty());
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, 'a zebra'), (2, 'a horse'), (3, NULL)",
    )
    .await;
    assert_eq!(col(&mut s, q).await, vec!["1"]);
    ok(&mut s, "UPDATE d SET body = 'zebras run' WHERE id = 2").await;
    assert_eq!(col(&mut s, q).await, vec!["1", "2"]);
    ok(&mut s, "UPDATE d SET body = 'zebra' WHERE id = 3").await;
    assert_eq!(col(&mut s, q).await, vec!["1", "2", "3"]);
    ok(&mut s, "DELETE FROM d WHERE id = 1").await;
    assert_eq!(col(&mut s, q).await, vec!["2", "3"]);
    ok(&mut s, "TRUNCATE d").await;
    assert!(col(&mut s, q).await.is_empty());
    ok(&mut s, "INSERT INTO d VALUES (9, 'zebra')").await;
    assert_eq!(same(&mut s, q).await, vec![vec!["9".to_string()]]);
}

#[tokio::test]
async fn transaction_overlay_rollback_and_same_statement_writes() {
    let db = db();
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE d (id int PRIMARY KEY, tsv tsvector)").await;
    ok(&mut s, "CREATE INDEX d_idx ON d USING gin (tsv)").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, to_tsvector('english', 'cat')), (2, to_tsvector('english', 'dog'))",
    )
    .await;
    let cat = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat') ORDER BY id";
    assert_eq!(col(&mut s, cat).await, vec!["1"]);

    ok(&mut s, "BEGIN").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (3, to_tsvector('english', 'cat'))",
    )
    .await;
    ok(
        &mut s,
        "UPDATE d SET tsv = to_tsvector('english', 'cat') WHERE id = 2",
    )
    .await;
    ok(
        &mut s,
        "UPDATE d SET tsv = to_tsvector('english', 'bird') WHERE id = 1",
    )
    .await;
    assert_eq!(col(&mut s, cat).await, vec!["2", "3"]);
    assert!(uses(&explain(&mut s, cat).await, "Fts Index Scan"));
    // Another session never sees the uncommitted rows.
    let mut other = session(&db);
    assert_eq!(col(&mut other, cat).await, vec!["1"]);
    ok(&mut s, "ROLLBACK").await;
    assert_eq!(col(&mut s, cat).await, vec!["1"]);

    // Commit path.
    ok(&mut s, "BEGIN").await;
    ok(&mut s, "DELETE FROM d WHERE id = 1").await;
    assert!(col(&mut s, cat).await.is_empty());
    assert_eq!(col(&mut other, cat).await, vec!["1"]);
    ok(&mut s, "COMMIT").await;
    assert!(col(&mut other, cat).await.is_empty());

    // TRUNCATE inside a transaction: the hook declines, results stay exact.
    ok(&mut s, "BEGIN").await;
    ok(&mut s, "TRUNCATE d").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (7, to_tsvector('english', 'cat'))",
    )
    .await;
    assert_eq!(col(&mut s, cat).await, vec!["7"]);
    let notes = explain(&mut s, cat).await;
    assert!(uses(&notes, "Seq Scan on d (fts abandoned"), "{notes:?}");
    ok(&mut s, "ROLLBACK").await;
    assert_eq!(col(&mut other, cat).await, Vec::<String>::new());

    // Same-statement writes: a SQL function inserts, then searches.
    ok(
        &mut s,
        "CREATE FUNCTION add_and_count() RETURNS bigint AS $$ \
         INSERT INTO d VALUES (50, to_tsvector('english', 'unicorn')); \
         SELECT count(*) FROM d WHERE tsv @@ to_tsquery('english', 'unicorn'); \
         $$ LANGUAGE sql",
    )
    .await;
    assert_eq!(col(&mut s, "SELECT add_and_count()").await, vec!["1"]);
}

#[tokio::test]
async fn cross_session_and_two_databases_on_one_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let db1: Db = Arc::new(Database::new(storage.clone(), "app"));
    db1.set_index_dir(tmp.path());
    let db2: Db = Arc::new(Database::new(storage.clone(), "app"));
    db2.set_index_dir(tmp.path());
    let mut a = session(&db1);
    let mut a2 = session(&db1);
    let mut b = session(&db2);
    ok(&mut a, "CREATE TABLE d (id int PRIMARY KEY, tsv tsvector)").await;
    ok(&mut a, "CREATE INDEX ON d USING gin (tsv)").await;
    ok(
        &mut a,
        "INSERT INTO d VALUES (1, to_tsvector('english', 'cat'))",
    )
    .await;
    let q = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat') ORDER BY id";
    assert_eq!(col(&mut a, q).await, vec!["1"]);
    assert_eq!(col(&mut b, q).await, vec!["1"]);
    ok(
        &mut a2,
        "INSERT INTO d VALUES (2, to_tsvector('english', 'cats'))",
    )
    .await;
    assert_eq!(col(&mut a, q).await, vec!["1", "2"]);
    ok(
        &mut b,
        "INSERT INTO d VALUES (3, to_tsvector('english', 'cat'))",
    )
    .await;
    assert_eq!(col(&mut a, q).await, vec!["1", "2", "3"]);
    assert_eq!(col(&mut b, q).await, vec!["1", "2", "3"]);
    assert!(uses(&explain(&mut b, q).await, "Fts Index Scan"));
    db1.close();
    assert_eq!(col(&mut b, q).await, vec!["1", "2", "3"]);
    assert_eq!(col(&mut a, q).await, vec!["1", "2", "3"]);
}

#[tokio::test]
async fn rls_filters_index_candidates() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TABLE d (id int PRIMARY KEY, owner text, tsv tsvector)",
    )
    .await;
    ok(&mut s, "CREATE INDEX ON d USING gin (tsv)").await;
    ok(
        &mut s,
        "INSERT INTO d VALUES (1, 'alice', to_tsvector('english', 'cat')), \
         (2, 'bob', to_tsvector('english', 'cat')), (3, 'alice', to_tsvector('english', 'dog'))",
    )
    .await;
    ok(&mut s, "ALTER TABLE d ENABLE ROW LEVEL SECURITY").await;
    ok(
        &mut s,
        "CREATE POLICY own ON d FOR SELECT USING (owner = current_user)",
    )
    .await;
    let mut alice = Session::new(db.clone(), "alice");
    let q = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat') ORDER BY id";
    assert_eq!(col(&mut alice, q).await, vec!["1"]);
    assert!(uses(&explain(&mut alice, q).await, "Fts Index Scan"));
    assert_eq!(
        col(
            &mut alice,
            "SELECT id FROM d WHERE guardian_fts_match(tsv, 'cat') \
             ORDER BY guardian_fts_score(tsv, 'cat') DESC, id LIMIT 5"
        )
        .await,
        vec!["1"]
    );
    assert_eq!(col(&mut s, q).await, vec!["1", "2"]);
}

#[tokio::test]
async fn correlated_subquery_is_not_captured() {
    let db = db();
    let mut s = session(&db);
    seed(&mut s, 60, 3).await;
    ok(&mut s, "CREATE TABLE words (w text)").await;
    ok(
        &mut s,
        "INSERT INTO words VALUES ('cat'), ('zebra'), ('nothing'), ('apple')",
    )
    .await;
    same(
        &mut s,
        "SELECT w, (SELECT count(*) FROM docs d WHERE d.tsv @@ to_tsquery('english', words.w)) \
         FROM words ORDER BY w",
    )
    .await;
    same(
        &mut s,
        "SELECT w FROM words WHERE EXISTS (SELECT 1 FROM docs d \
         WHERE d.tsv @@ to_tsquery('english', 'cat') AND guardian_fts_match(d.tsv, words.w)) ORDER BY w",
    )
    .await;
}

#[tokio::test]
async fn expression_index_and_generated_column() {
    let db = db();
    let mut s = session(&db);
    ok(
        &mut s,
        "CREATE TABLE g (id int PRIMARY KEY, body text, \
         tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED)",
    )
    .await;
    ok(&mut s, "CREATE INDEX g_tsv ON g USING gin (tsv)").await;
    ok(
        &mut s,
        "INSERT INTO g (id, body) VALUES (1, 'The runners are running'), (2, 'a lazy dog'), (3, NULL)",
    )
    .await;
    let q = "SELECT id FROM g WHERE tsv @@ to_tsquery('english', 'run') ORDER BY id";
    assert_eq!(same(&mut s, q).await, vec![vec!["1".to_string()]]);
    assert!(uses(
        &explain(&mut s, q).await,
        "Fts Index Scan using g_tsv"
    ));
    ok(&mut s, "UPDATE g SET body = 'dogs run fast' WHERE id = 2").await;
    assert_eq!(col(&mut s, q).await, vec!["1", "2"]);

    // Expression index; the guardian query config defaults to the
    // expression's ('simple' here: no stemming).
    ok(&mut s, "CREATE TABLE e (id int PRIMARY KEY, body text)").await;
    ok(
        &mut s,
        "CREATE INDEX e_simple ON e USING gin (to_tsvector('simple', body))",
    )
    .await;
    ok(&mut s, "INSERT INTO e VALUES (1, 'running'), (2, 'run')").await;
    let q = "SELECT id FROM e WHERE guardian_fts_match(to_tsvector('simple', body), 'running') ORDER BY id";
    assert_eq!(same(&mut s, q).await, vec![vec!["1".to_string()]]);
    assert!(uses(
        &explain(&mut s, q).await,
        "Fts Index Scan using e_simple"
    ));
    // An explicit config overrides the default.
    let q = "SELECT id FROM e WHERE guardian_fts_match(to_tsvector('simple', body), 'run', 'english') ORDER BY id";
    assert_eq!(same(&mut s, q).await, vec![vec!["2".to_string()]]);
    // Synonym dictionaries feed expression indexes (and redefine them).
    ok(
        &mut s,
        "CREATE TEXT SEARCH DICTIONARY syn (TEMPLATE = synonym, SYNONYMS = 'sprint:dash')",
    )
    .await;
    ok(&mut s, "INSERT INTO e VALUES (3, 'sprint')").await;
    same(
        &mut s,
        "SELECT id FROM e WHERE to_tsvector('simple', body) @@ to_tsquery('simple', 'dash') ORDER BY id",
    )
    .await;
}

// ---------------------------------------------------------------------------
// BM25
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bm25_topk_equals_full_sort() {
    let db = db();
    let mut s = session(&db);
    seed(&mut s, 200, 11).await;
    for q in [
        "cat dog",
        "quick OR brown",
        "appl* OR banana",
        "\"quick brown\" fox",
        "zebra",
    ] {
        for k in [1, 3, 10] {
            let sql = format!(
                "SELECT id, guardian_fts_score(tsv, '{q}') AS s FROM docs \
                 WHERE guardian_fts_match(tsv, '{q}') ORDER BY s DESC, id LIMIT {k}"
            );
            let r = same(&mut s, &sql).await;
            assert!(r.len() <= k);
            let notes = explain(&mut s, &sql).await;
            assert!(
                uses(&notes, "Fts Top-K Scan using docs_tsv_idx") || uses(&notes, "Fts Index Scan"),
                "{notes:?}"
            );
        }
    }
    // Top-k proper on a frequent term.
    let sql = "SELECT id FROM docs WHERE guardian_fts_match(tsv, 'cat OR dog OR fox') \
               ORDER BY guardian_fts_score(tsv, 'cat OR dog OR fox') DESC, id LIMIT 3";
    same(&mut s, sql).await;
    assert!(uses(&explain(&mut s, sql).await, "Fts Top-K Scan"));
    // Scores agree with and without the index, and with ts_rank-free sorts.
    same(
        &mut s,
        "SELECT id, guardian_fts_score(tsv, 'cat') FROM docs ORDER BY id",
    )
    .await;
    // NULL ordering: DESC puts NULLs first unless NULLS LAST.
    let first = same(
        &mut s,
        "SELECT id FROM docs ORDER BY guardian_fts_score(tsv, 'cat') DESC, id LIMIT 3",
    )
    .await;
    assert_eq!(first[0], vec!["5".to_string()], "NULL tsv rows sort first");
    let sql =
        "SELECT id FROM docs ORDER BY guardian_fts_score(tsv, 'cat') DESC NULLS LAST, id LIMIT 4";
    same(&mut s, sql).await;
    assert!(uses(&explain(&mut s, sql).await, "Fts Top-K Scan"));
    // Fewer matches than k: falls back, still exact.
    same(
        &mut s,
        "SELECT id FROM docs ORDER BY guardian_fts_score(tsv, 'nonexistentword') DESC NULLS LAST, id LIMIT 4",
    )
    .await;
    // ts_rank ordering over index candidates.
    same(
        &mut s,
        "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', 'cat | dog') \
         ORDER BY ts_rank(tsv, to_tsquery('english', 'cat | dog')) DESC, id LIMIT 5",
    )
    .await;
    // Score without a covering index is a named 0A000.
    ok(&mut s, "CREATE TABLE plain (id int, tsv tsvector)").await;
    ok(
        &mut s,
        "INSERT INTO plain VALUES (1, to_tsvector('english', 'cat'))",
    )
    .await;
    assert_eq!(
        err_code(&mut s, "SELECT guardian_fts_score(tsv, 'cat') FROM plain").await,
        "0A000"
    );
    // …while guardian_fts_match works without an index.
    assert_eq!(
        col(
            &mut s,
            "SELECT id FROM plain WHERE guardian_fts_match(tsv, 'cats')"
        )
        .await,
        vec!["1"]
    );
}

// ---------------------------------------------------------------------------
// Persistence and lifecycle
// ---------------------------------------------------------------------------

fn fts_dirs(base: &Path) -> Vec<PathBuf> {
    let dir = base.join("app").join("fts");
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|it| it.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

#[tokio::test]
async fn persistence_reopen_mismatch_drop_reindex_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let q = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat') ORDER BY id";
    {
        let db1: Db = Arc::new(Database::new(storage.clone(), "app"));
        db1.set_index_dir(tmp.path());
        let mut s = session(&db1);
        ok(&mut s, "CREATE TABLE d (id int PRIMARY KEY, tsv tsvector)").await;
        ok(&mut s, "CREATE INDEX d_idx ON d USING gin (tsv)").await;
        for i in 0..30 {
            let w = if i % 2 == 0 { "cat" } else { "dog" };
            ok(
                &mut s,
                &format!("INSERT INTO d VALUES ({i}, to_tsvector('english', '{w}'))"),
            )
            .await;
        }
        assert_eq!(col(&mut s, q).await.len(), 15);
        ok(&mut s, "VACUUM").await;
        db1.close();
    }
    assert_eq!(fts_dirs(tmp.path()).len(), 1);

    // Reopen: the committed index matches the view — no rebuild.
    let db2: Db = Arc::new(Database::new(storage.clone(), "app"));
    db2.set_index_dir(tmp.path());
    let mut s = session(&db2);
    let notes = explain(&mut s, q).await;
    assert!(
        notes.iter().any(|n| n.contains("reconcile fast")),
        "{notes:?}"
    );
    assert_eq!(col(&mut s, q).await.len(), 15);
    db2.close();
    drop(s);
    drop(db2);

    // Identity mismatch (corrupt metadata): wiped and rebuilt from rows.
    let dir = fts_dirs(tmp.path()).pop().unwrap();
    std::fs::write(dir.join("meta.json"), b"{ not json").unwrap();
    let db3: Db = Arc::new(Database::new(storage.clone(), "app"));
    db3.set_index_dir(tmp.path());
    let mut s = session(&db3);
    let notes = explain(&mut s, q).await;
    assert!(
        notes
            .iter()
            .any(|n| n.contains("reconcile +30") || n.contains("bulk")),
        "{notes:?}"
    );
    assert_eq!(same(&mut s, q).await.len(), 15);

    // RENAME TABLE keeps the index (same oid, same name, same directory).
    ok(&mut s, "ALTER TABLE d RENAME TO d2").await;
    let q2 = "SELECT id FROM d2 WHERE tsv @@ to_tsquery('english', 'cat') ORDER BY id";
    let notes = explain(&mut s, q2).await;
    assert!(
        uses(&notes, "Fts Index Scan using d_idx on d2"),
        "{notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("reconcile fast") || n.contains("unchanged")),
        "{notes:?}"
    );
    assert_eq!(fts_dirs(tmp.path()).len(), 1);
    // RENAME COLUMN keeps it too (identity is ordinal-based).
    ok(&mut s, "ALTER TABLE d2 RENAME COLUMN tsv TO doc").await;
    let q3 = "SELECT id FROM d2 WHERE doc @@ to_tsquery('english', 'cat') ORDER BY id";
    assert!(uses(
        &explain(&mut s, q3).await,
        "Fts Index Scan using d_idx"
    ));
    assert_eq!(fts_dirs(tmp.path()).len(), 1);

    // REINDEX: forgotten, rebuilt on next use.
    ok(&mut s, "REINDEX INDEX d_idx").await;
    assert!(fts_dirs(tmp.path()).is_empty());
    assert_eq!(col(&mut s, q3).await.len(), 15);
    assert_eq!(fts_dirs(tmp.path()).len(), 1);
    ok(&mut s, "REINDEX TABLE d2").await;
    assert_eq!(col(&mut s, q3).await.len(), 15);
    assert_eq!(err_code(&mut s, "REINDEX INDEX nope").await, "42704");

    // DROP INDEX removes the directory.
    ok(&mut s, "DROP INDEX d_idx").await;
    assert!(fts_dirs(tmp.path()).is_empty());
    assert_eq!(col(&mut s, q3).await.len(), 15);
}

#[tokio::test]
async fn expression_rename_column_rewrites_expression() {
    let db = db();
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE e (id int PRIMARY KEY, body text)").await;
    ok(
        &mut s,
        "CREATE INDEX e_idx ON e USING gin (to_tsvector('english', body))",
    )
    .await;
    ok(&mut s, "INSERT INTO e VALUES (1, 'cats')").await;
    ok(&mut s, "ALTER TABLE e RENAME COLUMN body TO content").await;
    assert_eq!(
        col(
            &mut s,
            "SELECT indexdef FROM pg_indexes WHERE indexname = 'e_idx'"
        )
        .await,
        vec![
            "CREATE INDEX e_idx ON public.e USING gin (to_tsvector('english'::regconfig, content))"
        ]
    );
    let q =
        "SELECT id FROM e WHERE to_tsvector('english', content) @@ to_tsquery('english', 'cat')";
    assert_eq!(col(&mut s, q).await, vec!["1"]);
    assert!(uses(
        &explain(&mut s, q).await,
        "Fts Index Scan using e_idx"
    ));
    // DROP COLUMN cascades to the expression index.
    ok(&mut s, "ALTER TABLE e DROP COLUMN content").await;
    assert!(
        col(
            &mut s,
            "SELECT indexname FROM pg_indexes WHERE indexname = 'e_idx'"
        )
        .await
        .is_empty()
    );
}

#[tokio::test]
async fn peer_catalog_drop_and_startup_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Arc::new(MemoryStorage::new());
    // A stale directory of an index no catalog knows: swept on first load.
    let stale = tmp.path().join("app/fts/idx-9999-0000000000000001");
    std::fs::create_dir_all(&stale).unwrap();
    let a: Db = Arc::new(Database::new(storage.clone(), "app"));
    a.set_index_dir(tmp.path());
    let mut sa = session(&a);
    ok(&mut sa, "CREATE TABLE d (id int PRIMARY KEY, tsv tsvector)").await;
    assert!(!stale.exists(), "stale index directory was not swept");
    ok(&mut sa, "CREATE INDEX d_idx ON d USING gin (tsv)").await;
    ok(
        &mut sa,
        "INSERT INTO d VALUES (1, to_tsvector('english', 'cat'))",
    )
    .await;
    let q = "SELECT id FROM d WHERE tsv @@ to_tsquery('english', 'cat')";
    assert_eq!(col(&mut sa, q).await, vec!["1"]);
    assert_eq!(fts_dirs(tmp.path()).len(), 1);
    // A "peer" (another node sharing the catalog, without this directory)
    // drops the index; this node never runs its DROP.
    let b: Db = Arc::new(Database::new(storage.clone(), "app"));
    let mut sb = session(&b);
    ok(&mut sb, "DROP INDEX d_idx").await;
    assert_eq!(fts_dirs(tmp.path()).len(), 1);
    // The next catalog load here sweeps it.
    assert_eq!(col(&mut sa, q).await, vec!["1"]);
    assert!(fts_dirs(tmp.path()).is_empty());
    assert_eq!(a.fts().open_indexes(), 0);
}

// ---------------------------------------------------------------------------
// Error codes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn errors_are_never_42883() {
    let db = db();
    let mut s = session(&db);
    seed(&mut s, 10, 1).await;
    let cases: &[(&str, &str)] = &[
        (
            "SELECT id FROM docs WHERE guardian_fts_match(tsv, '\"unterminated')",
            "42601",
        ),
        (
            "SELECT id FROM docs WHERE guardian_fts_match(tsv, '\"a b\"~2')",
            "0A000",
        ),
        (
            "SELECT id FROM docs WHERE guardian_fts_match(tsv, 'cat~5')",
            "22023",
        ),
        (
            "SELECT id FROM docs WHERE guardian_fts_match(tsv, 'cat', 'nope')",
            "42704",
        ),
        ("SELECT id FROM docs WHERE guardian_fts_match(tsv)", "0A000"),
        (
            "SELECT guardian_fts_score(tsv, 'cat') FROM docs, edocs",
            "0A000",
        ),
        ("SELECT guardian_fts_score(body, 'cat') FROM docs", "0A000"),
        (
            "SELECT id, guardian_fts_score(tsv, 'cat ^') FROM docs",
            "42601",
        ),
        (
            "SELECT * FROM guardian_fts_score(to_tsvector('cat'), 'cat')",
            "0A000",
        ),
    ];
    for (sql, code) in cases {
        assert_eq!(&err_code(&mut s, sql).await, code, "for `{sql}`");
    }
    // The planner never turns a query error into a wrong answer: the same
    // errors surface with the index disabled.
    ok(&mut s, "SET enable_indexscan = off").await;
    assert_eq!(
        err_code(
            &mut s,
            "SELECT id FROM docs WHERE guardian_fts_match(tsv, '\"unterminated')"
        )
        .await,
        "42601"
    );
}
