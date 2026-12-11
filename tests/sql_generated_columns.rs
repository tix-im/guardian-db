#![cfg(feature = "sql")]
//! STORED generated columns (`GENERATED ALWAYS AS (expr) STORED`): DDL
//! validation and SQLSTATEs, computation on every row-writing path (INSERT
//! VALUES / SELECT, ON CONFLICT DO UPDATE, UPDATE, BEFORE-trigger ordering,
//! foreign-key referential actions, `Database::patch_row`), ALTER TABLE
//! (ADD backfill, DROP dependency, RENAME, ALTER TYPE), catalog
//! introspection, a tsvector column queried with `@@`, and transactions.

use guardian_db::sql::engine::{Database, Session};
use guardian_db::sql::{ExecResult, MemoryStorage, RelationalStorage};
use std::sync::Arc;

fn db() -> Arc<Database<MemoryStorage>> {
    Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"))
}

async fn session() -> Session<MemoryStorage> {
    Session::new(db(), "guardian")
}

async fn ok(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<ExecResult> {
    s.execute(sql)
        .await
        .unwrap_or_else(|e| panic!("`{sql}` failed: {e}"))
}

async fn rows_text(s: &mut Session<MemoryStorage>, sql: &str) -> Vec<Vec<String>> {
    match ok(s, sql).await.into_iter().next() {
        Some(ExecResult::Rows { rows, .. }) => rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| v.to_text().unwrap_or_else(|| "NULL".into()))
                    .collect()
            })
            .collect(),
        _ => panic!("expected rows from `{sql}`"),
    }
}

async fn scalar(s: &mut Session<MemoryStorage>, sql: &str) -> String {
    rows_text(s, sql)
        .await
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next())
        .unwrap_or_else(|| panic!("`{sql}` returned no rows"))
}

async fn err_info(s: &mut Session<MemoryStorage>, sql: &str) -> (String, String) {
    match s.execute(sql).await {
        Ok(_) => panic!("expected `{sql}` to fail, but it succeeded"),
        Err(e) => (e.sqlstate().to_string(), e.to_string()),
    }
}

async fn err_code(s: &mut Session<MemoryStorage>, sql: &str) -> String {
    err_info(s, sql).await.0
}

fn r(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn generated_qualified_names_functions_and_keyword_rename() {
    let mut s = session().await;
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (other.t.a) STORED)"
        )
        .await,
        "42P17"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (public.other.a) STORED)"
        )
        .await,
        "42P17"
    );
    for expr in [
        "auth.uid()::text",
        "auth.role()",
        "auth.jwt()::text",
        "guardian_fts_score(a, 'x')::text",
    ] {
        assert_eq!(
            err_code(
                &mut s,
                &format!("CREATE TABLE t (a text, b text GENERATED ALWAYS AS ({expr}) STORED)")
            )
            .await,
            "42P17",
            "{expr}"
        );
    }
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (missing_fn(a)) STORED)"
        )
        .await,
        "42883"
    );
    ok(
        &mut s,
        "CREATE TABLE t (a int, b int GENERATED ALWAYS AS (public.t.a + 1) STORED)",
    )
    .await;
    ok(&mut s, "ALTER TABLE t RENAME COLUMN a TO \"null\"").await;
    ok(&mut s, "INSERT INTO t (\"null\") VALUES (2)").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM t").await, "3");
}

#[tokio::test]
async fn generated_known_builtins_preserve_named_unsupported_errors() {
    let mut s = session().await;
    // md5 is immutable and known to scalar dispatch, even though its execution
    // is not implemented. Empty-table DDL must not call it or report 42883.
    ok(
        &mut s,
        "CREATE TABLE hashes (a text, b text GENERATED ALWAYS AS (pg_catalog.md5(a)) STORED)",
    )
    .await;
    let (code, message) = err_info(&mut s, "INSERT INTO hashes (a) VALUES ('fox')").await;
    assert_eq!(code, "0A000");
    assert!(message.contains("md5"), "{message}");
    for expr in [
        "setweight(to_tsvector('english', a), 'A')",
        "pg_catalog.setweight(to_tsvector('english', a), 'A')",
        "phraseto_tsquery(a)",
        "websearch_to_tsquery('english', a)",
    ] {
        let (code, message) = err_info(
            &mut s,
            &format!(
                "CREATE TABLE unsupported (a text, b text GENERATED ALWAYS AS ({expr}) STORED)"
            ),
        )
        .await;
        assert_eq!(code, "0A000", "{expr}: {message}");
        let name = expr
            .split('(')
            .next()
            .unwrap()
            .trim_start_matches("pg_catalog.");
        assert!(message.contains(name), "{expr}: {message}");
    }
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE unknown_fn (a text, b text GENERATED ALWAYS AS (missing_fn(a)) STORED)"
        )
        .await,
        "42883"
    );
}

#[tokio::test]
async fn generated_expressions_wait_for_before_row_triggers() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (10 / a) STORED CHECK (b > 0))").await;
    ok(&mut s, "CREATE FUNCTION fix_a() RETURNS trigger AS $$ BEGIN NEW.a := 2; RETURN NEW; END; $$ LANGUAGE plpgsql").await;
    ok(
        &mut s,
        "CREATE TRIGGER ins BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION fix_a()",
    )
    .await;
    ok(
        &mut s,
        "CREATE TRIGGER upd BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION fix_a()",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 0)").await;
    ok(&mut s, "UPDATE t SET a = 0 WHERE id = 1").await;
    ok(
        &mut s,
        "INSERT INTO t (id, a) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET a = 0",
    )
    .await;
    ok(
        &mut s,
        "INSERT INTO t (id, a) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET a = -1",
    )
    .await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["2", "5"])]
    );
}

#[tokio::test]
async fn alter_type_rejects_duplicate_generated_unique_values() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (a text, b text GENERATED ALWAYS AS (a::text) STORED UNIQUE)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (a) VALUES ('1'), ('01')").await;
    assert_eq!(
        err_code(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE int").await,
        "23505"
    );
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t ORDER BY a").await,
        vec![r(&["01", "01"]), r(&["1", "1"])]
    );
    ok(&mut s, "INSERT INTO t (a) VALUES ('hello')").await;
}

#[tokio::test]
async fn alter_type_rewrite_validates_child_foreign_key() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE parent (id text PRIMARY KEY)").await;
    ok(&mut s, "CREATE TABLE child (a text, b text GENERATED ALWAYS AS (a::text) STORED REFERENCES parent(id))").await;
    ok(&mut s, "INSERT INTO parent VALUES ('01')").await;
    ok(&mut s, "INSERT INTO child (a) VALUES ('01')").await;
    assert_eq!(
        err_code(&mut s, "ALTER TABLE child ALTER COLUMN a TYPE int").await,
        "23503"
    );
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM child").await,
        vec![r(&["01", "01"])]
    );
    ok(&mut s, "INSERT INTO parent VALUES ('text')").await;
    ok(&mut s, "INSERT INTO child (a) VALUES ('text')").await;
}

#[tokio::test]
async fn alter_type_rewrite_validates_parent_foreign_key() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE parent (a text, b text GENERATED ALWAYS AS (a::text) STORED UNIQUE)",
    )
    .await;
    ok(&mut s, "CREATE TABLE child (b text REFERENCES parent(b))").await;
    ok(&mut s, "INSERT INTO parent (a) VALUES ('01')").await;
    ok(&mut s, "INSERT INTO child VALUES ('01')").await;
    assert_eq!(
        err_code(&mut s, "ALTER TABLE parent ALTER COLUMN a TYPE int").await,
        "23503"
    );
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM parent").await,
        vec![r(&["01", "01"])]
    );
    assert_eq!(
        rows_text(&mut s, "SELECT b FROM child").await,
        vec![r(&["01"])]
    );
    ok(&mut s, "INSERT INTO parent (a) VALUES ('text')").await;
}

#[tokio::test]
async fn alter_type_rewrite_relocates_primary_key() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (a text PRIMARY KEY, b text GENERATED ALWAYS AS (a::text) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (a) VALUES ('01')").await;
    ok(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE int").await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["1", "1"])]
    );
    ok(&mut s, "UPDATE t SET a = 2 WHERE a = 1").await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["2", "2"])]
    );
    ok(&mut s, "INSERT INTO t (a) VALUES (1)").await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t ORDER BY a").await,
        vec![r(&["1", "1"]), r(&["2", "2"])]
    );
}

#[tokio::test]
async fn alter_type_rewrite_checks_self_references_against_final_rows() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE t (a text PRIMARY KEY, b text GENERATED ALWAYS AS (a::text) STORED, parent text REFERENCES t(a))").await;
    ok(&mut s, "INSERT INTO t (a) VALUES ('01')").await;
    ok(&mut s, "UPDATE t SET parent = '01' WHERE a = '01'").await;
    assert_eq!(
        err_code(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE int").await,
        "23503"
    );
    assert_eq!(
        rows_text(&mut s, "SELECT a, b, parent FROM t").await,
        vec![r(&["01", "01", "01"])]
    );
}

// ---------------------------------------------------------------------------
// INSERT
// ---------------------------------------------------------------------------

#[tokio::test]
async fn insert_values_and_select_compute() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a * 2) STORED, \
         c text GENERATED ALWAYS AS ('#' || id::text) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 5), (2, NULL)").await;
    ok(&mut s, "INSERT INTO t VALUES (3, 7, DEFAULT, DEFAULT)").await;
    ok(
        &mut s,
        "INSERT INTO t (id, a) SELECT id + 10, a FROM t WHERE id = 1",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id) VALUES (4)").await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, a, b, c FROM t ORDER BY id").await,
        vec![
            r(&["1", "5", "10", "#1"]),
            r(&["2", "NULL", "NULL", "#2"]),
            r(&["3", "7", "14", "#3"]),
            r(&["4", "NULL", "NULL", "#4"]),
            r(&["11", "5", "10", "#11"]),
        ]
    );
    // RETURNING sees computed values.
    assert_eq!(
        scalar(&mut s, "INSERT INTO t (id, a) VALUES (20, 21) RETURNING b").await,
        "42"
    );
}

#[tokio::test]
async fn explicit_values_rejected_428c9() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .await;
    let (code, msg) = err_info(&mut s, "INSERT INTO t (id, a, b) VALUES (1, 1, 5)").await;
    assert_eq!(code, "428C9");
    assert!(
        msg.contains("cannot insert a non-DEFAULT value into column \"b\""),
        "{msg}"
    );
    assert_eq!(
        err_code(&mut s, "INSERT INTO t VALUES (1, 1, NULL)").await,
        "428C9"
    );
    // INSERT ... SELECT into a generated column fails even with zero rows.
    assert_eq!(
        err_code(&mut s, "INSERT INTO t SELECT 1, 1, 1 WHERE false").await,
        "428C9"
    );
    ok(&mut s, "INSERT INTO t VALUES (1, 1, DEFAULT)").await;
    let (code, msg) = err_info(&mut s, "UPDATE t SET b = 3").await;
    assert_eq!(code, "428C9");
    assert!(
        msg.contains("column \"b\" can only be updated to DEFAULT"),
        "{msg}"
    );
    // Zero-row UPDATE still fails (parse-time check in PostgreSQL).
    assert_eq!(
        err_code(&mut s, "UPDATE t SET b = 3 WHERE id = 999").await,
        "428C9"
    );
    ok(&mut s, "UPDATE t SET b = DEFAULT, a = 10").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM t").await, "11");
    // ON CONFLICT DO UPDATE SET gen = <value> is rejected too.
    assert_eq!(
        err_code(
            &mut s,
            "INSERT INTO t (id, a) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET b = 9"
        )
        .await,
        "428C9"
    );
}

// ---------------------------------------------------------------------------
// DDL validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ddl_validation_codes() {
    let mut s = session().await;
    // VIRTUAL is not supported (sqlparser's PostgreSQL dialect requires
    // STORED; any non-STORED form must fail without silent acceptance).
    let code = err_code(
        &mut s,
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (a) VIRTUAL)",
    )
    .await;
    assert!(code == "0A000" || code == "42601", "{code}");
    let code = err_code(
        &mut s,
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (a))",
    )
    .await;
    assert!(code == "0A000" || code == "42601", "{code}");
    // Volatile / stable functions.
    for expr in [
        "random()",
        "now()",
        "clock_timestamp()",
        "CURRENT_TIMESTAMP",
        "gen_random_uuid()::text",
        "nextval('s')",
        "to_tsvector(a)",
    ] {
        let (code, msg) = err_info(
            &mut s,
            &format!("CREATE TABLE v (a text, b text GENERATED ALWAYS AS ({expr}) STORED)"),
        )
        .await;
        assert_eq!(code, "42P17", "{expr}: {msg}");
        assert!(msg.contains("not immutable"), "{expr}: {msg}");
    }
    // Reference to another generated column / itself.
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (a) STORED, \
             c int GENERATED ALWAYS AS (b + 1) STORED)"
        )
        .await,
        "42P17"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (b + 1) STORED)"
        )
        .await,
        "42P17"
    );
    // Unknown column, other-table reference.
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (zz) STORED)"
        )
        .await,
        "42703"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (other.a) STORED)"
        )
        .await,
        "42P17"
    );
    // Subquery, aggregate, window function.
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS ((SELECT 1)) STORED)"
        )
        .await,
        "0A000"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b bigint GENERATED ALWAYS AS (count(a)) STORED)"
        )
        .await,
        "42803"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b bigint GENERATED ALWAYS AS (row_number() OVER ()) STORED)"
        )
        .await,
        "42P20"
    );
    // Combined with DEFAULT / identity.
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int DEFAULT 1 GENERATED ALWAYS AS (a) STORED)"
        )
        .await,
        "42601"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b serial GENERATED ALWAYS AS (a) STORED)"
        )
        .await,
        "42601"
    );
    // Non-immutable user function vs immutable one.
    ok(
        &mut s,
        "CREATE FUNCTION vol(x int) RETURNS int AS $$ SELECT x $$ LANGUAGE sql",
    )
    .await;
    ok(
        &mut s,
        "CREATE FUNCTION imm(x int) RETURNS int AS $$ SELECT x * 3 $$ LANGUAGE sql IMMUTABLE",
    )
    .await;
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (vol(a)) STORED)"
        )
        .await,
        "42P17"
    );
    ok(
        &mut s,
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (imm(a)) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO v (a) VALUES (2)").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM v").await, "6");
    // A forward reference to a later column is fine; qualified self-table
    // references are canonicalized to plain column names.
    ok(
        &mut s,
        "CREATE TABLE w (b int GENERATED ALWAYS AS (w.a + 1) STORED, a int)",
    )
    .await;
    ok(&mut s, "INSERT INTO w (a) VALUES (1)").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM w").await, "2");
    assert_eq!(
        scalar(
            &mut s,
            "SELECT generation_expression FROM information_schema.columns \
             WHERE table_name = 'w' AND column_name = 'b'"
        )
        .await,
        "a + 1"
    );
}

#[tokio::test]
async fn identity_columns_route_to_sequences() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text)",
    )
    .await;
    ok(
        &mut s,
        "CREATE TABLE u (id bigint GENERATED BY DEFAULT AS IDENTITY, v text)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (v) VALUES ('a'), ('b')").await;
    ok(&mut s, "INSERT INTO u (v) VALUES ('a')").await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, v FROM t ORDER BY id").await,
        vec![r(&["1", "a"]), r(&["2", "b"])]
    );
    assert_eq!(scalar(&mut s, "SELECT id FROM u").await, "1");
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE x (id text GENERATED ALWAYS AS IDENTITY)"
        )
        .await,
        "22023"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE x (id int GENERATED ALWAYS AS IDENTITY (START WITH 10))"
        )
        .await,
        "0A000"
    );
}

#[tokio::test]
async fn never_sidecar_routable_codes() {
    // None of the new errors may be 42883 / 42704 / 42P01.
    let mut s = session().await;
    for sql in [
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (other.a) STORED)",
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (random()) STORED)",
        "CREATE TABLE v (a int, b int GENERATED ALWAYS AS (a) VIRTUAL)",
    ] {
        let code = err_code(&mut s, sql).await;
        assert!(
            !["42883", "42704", "42P01"].contains(&code.as_str()),
            "{sql}: {code}"
        );
    }
}

// ---------------------------------------------------------------------------
// UPDATE, ON CONFLICT, triggers, constraints
// ---------------------------------------------------------------------------

#[tokio::test]
async fn update_and_on_conflict_recompute() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, price int, qty int, \
         total int GENERATED ALWAYS AS (price * qty) STORED)",
    )
    .await;
    ok(
        &mut s,
        "INSERT INTO t (id, price, qty) VALUES (1, 10, 2), (2, 5, 5)",
    )
    .await;
    ok(&mut s, "UPDATE t SET qty = qty + 1 WHERE id = 1").await;
    assert_eq!(
        scalar(&mut s, "SELECT total FROM t WHERE id = 1").await,
        "30"
    );
    assert_eq!(
        scalar(
            &mut s,
            "UPDATE t SET price = 7 WHERE id = 2 RETURNING total"
        )
        .await,
        "35"
    );
    // ON CONFLICT DO UPDATE recomputes; `excluded.total` is the computed
    // value of the proposed row.
    ok(
        &mut s,
        "INSERT INTO t (id, price, qty) VALUES (1, 100, 1) \
         ON CONFLICT (id) DO UPDATE SET price = excluded.price, qty = excluded.total",
    )
    .await;
    assert_eq!(
        rows_text(&mut s, "SELECT price, qty, total FROM t WHERE id = 1").await,
        vec![r(&["100", "100", "10000"])]
    );
    // DO NOTHING leaves the row; a fresh insert through ON CONFLICT computes.
    ok(
        &mut s,
        "INSERT INTO t (id, price, qty) VALUES (3, 2, 2) ON CONFLICT DO NOTHING",
    )
    .await;
    assert_eq!(
        scalar(&mut s, "SELECT total FROM t WHERE id = 3").await,
        "4"
    );
    // UPDATE ... FROM is not supported by this engine; the error must not be
    // a silent success that skips generation.
    if s.execute("UPDATE t SET qty = 1 FROM t AS o WHERE o.id = t.id AND t.id = 3")
        .await
        .is_ok()
    {
        assert_eq!(
            scalar(&mut s, "SELECT total FROM t WHERE id = 3").await,
            "2"
        );
    }
}

#[tokio::test]
async fn constraints_see_generated_values() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, \
         b int NOT NULL GENERATED ALWAYS AS (a * 10) STORED CHECK (b < 100), \
         c int GENERATED ALWAYS AS (a % 3) STORED UNIQUE)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    assert_eq!(
        err_code(&mut s, "INSERT INTO t (id, a) VALUES (2, NULL)").await,
        "23502"
    );
    assert_eq!(
        err_code(&mut s, "INSERT INTO t (id, a) VALUES (3, 20)").await,
        "23514"
    );
    assert_eq!(
        err_code(&mut s, "INSERT INTO t (id, a) VALUES (4, 4)").await,
        "23505"
    );
    assert_eq!(err_code(&mut s, "UPDATE t SET a = 50").await, "23514");
    // Indexed lookups on a generated column work.
    ok(&mut s, "CREATE INDEX t_b ON t (b)").await;
    assert_eq!(scalar(&mut s, "SELECT id FROM t WHERE b = 10").await, "1");
}

#[tokio::test]
async fn generated_after_before_triggers() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a * 2) STORED, \
         seen int)",
    )
    .await;
    // The BEFORE trigger rewrites the input column and tries to override the
    // generated column; the generated value follows the trigger-final input
    // and the override is discarded. `seen` records what the trigger saw.
    ok(
        &mut s,
        "CREATE FUNCTION bump() RETURNS trigger AS $$ BEGIN \
         NEW.seen := NEW.b; NEW.a := NEW.a + 100; NEW.b := -1; RETURN NEW; END; \
         $$ LANGUAGE plpgsql",
    )
    .await;
    ok(
        &mut s,
        "CREATE TRIGGER trg BEFORE INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION bump()",
    )
    .await;
    // AFTER trigger observes the final generated value.
    ok(&mut s, "CREATE TABLE log (id int, b int)").await;
    ok(
        &mut s,
        "CREATE FUNCTION logit() RETURNS trigger AS $$ BEGIN \
         INSERT INTO log VALUES (NEW.id, NEW.b); RETURN NEW; END; $$ LANGUAGE plpgsql",
    )
    .await;
    ok(
        &mut s,
        "CREATE TRIGGER trg_after AFTER INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION logit()",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    // BEFORE INSERT sees NULL for the generated column (not computed yet).
    assert_eq!(
        rows_text(&mut s, "SELECT a, b, seen FROM t").await,
        vec![r(&["101", "202", "NULL"])]
    );
    ok(&mut s, "UPDATE t SET a = 5").await;
    // BEFORE UPDATE sees the value recomputed after SET (5 * 2).
    assert_eq!(
        rows_text(&mut s, "SELECT a, b, seen FROM t").await,
        vec![r(&["105", "210", "10"])]
    );
    assert_eq!(
        rows_text(&mut s, "SELECT id, b FROM log ORDER BY b").await,
        vec![r(&["1", "202"]), r(&["1", "210"])]
    );
}

#[tokio::test]
async fn on_conflict_with_before_update_trigger() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .await;
    ok(
        &mut s,
        "CREATE FUNCTION tenx() RETURNS trigger AS $$ BEGIN \
         NEW.a := NEW.a * 10; RETURN NEW; END; $$ LANGUAGE plpgsql",
    )
    .await;
    ok(
        &mut s,
        "CREATE TRIGGER trg BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION tenx()",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    ok(
        &mut s,
        "INSERT INTO t (id, a) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET a = excluded.a",
    )
    .await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["20", "21"])]
    );
}

// ---------------------------------------------------------------------------
// Foreign-key referential actions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fk_actions_recompute_child_generated_columns() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE p (id int PRIMARY KEY)").await;
    ok(
        &mut s,
        "CREATE TABLE c_cascade (id int PRIMARY KEY, \
         pid int REFERENCES p (id) ON UPDATE CASCADE, \
         tag text GENERATED ALWAYS AS ('p' || coalesce(pid::text, 'none')) STORED)",
    )
    .await;
    ok(
        &mut s,
        "CREATE TABLE c_null (id int PRIMARY KEY, \
         pid int REFERENCES p (id) ON DELETE SET NULL, \
         tag text GENERATED ALWAYS AS ('p' || coalesce(pid::text, 'none')) STORED)",
    )
    .await;
    ok(
        &mut s,
        "CREATE TABLE c_default (id int PRIMARY KEY, \
         pid int DEFAULT 0 REFERENCES p (id) ON DELETE SET DEFAULT, \
         tag text GENERATED ALWAYS AS ('p' || coalesce(pid::text, 'none')) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO p VALUES (0), (1), (2)").await;
    ok(&mut s, "INSERT INTO c_cascade (id, pid) VALUES (1, 1)").await;
    ok(&mut s, "INSERT INTO c_null (id, pid) VALUES (1, 2)").await;
    ok(&mut s, "INSERT INTO c_default (id, pid) VALUES (1, 2)").await;

    ok(&mut s, "UPDATE p SET id = 10 WHERE id = 1").await;
    assert_eq!(
        rows_text(&mut s, "SELECT pid, tag FROM c_cascade").await,
        vec![r(&["10", "p10"])]
    );
    ok(&mut s, "DELETE FROM p WHERE id = 2").await;
    assert_eq!(
        rows_text(&mut s, "SELECT pid, tag FROM c_null").await,
        vec![r(&["NULL", "pnone"])]
    );
    assert_eq!(
        rows_text(&mut s, "SELECT pid, tag FROM c_default").await,
        vec![r(&["0", "p0"])]
    );
}

#[tokio::test]
async fn fk_on_generated_column_rejects_writing_actions() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE p (id int PRIMARY KEY)").await;
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE c (a int, g int GENERATED ALWAYS AS (a + 1) STORED \
             REFERENCES p (id) ON UPDATE CASCADE)"
        )
        .await,
        "42601"
    );
    assert_eq!(
        err_code(
            &mut s,
            "CREATE TABLE c (a int, g int GENERATED ALWAYS AS (a + 1) STORED \
             REFERENCES p (id) ON DELETE SET NULL)"
        )
        .await,
        "42601"
    );
    // A plain FK (and ON DELETE CASCADE) on a generated column is allowed
    // and checked against the computed value.
    ok(
        &mut s,
        "CREATE TABLE c (a int, g int GENERATED ALWAYS AS (a + 1) STORED \
         REFERENCES p (id) ON DELETE CASCADE)",
    )
    .await;
    ok(&mut s, "INSERT INTO p VALUES (5)").await;
    ok(&mut s, "INSERT INTO c (a) VALUES (4)").await;
    assert_eq!(
        err_code(&mut s, "INSERT INTO c (a) VALUES (1)").await,
        "23503"
    );
    ok(&mut s, "DELETE FROM p WHERE id = 5").await;
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM c").await, "0");
}

// ---------------------------------------------------------------------------
// ALTER TABLE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn alter_add_generated_backfills() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE t (id int PRIMARY KEY, a int)").await;
    ok(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, NULL)").await;
    ok(
        &mut s,
        "ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (a * 100) STORED",
    )
    .await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, b FROM t ORDER BY id").await,
        vec![r(&["1", "100"]), r(&["2", "200"]), r(&["3", "NULL"])]
    );
    ok(&mut s, "INSERT INTO t (id, a) VALUES (4, 4)").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM t WHERE id = 4").await, "400");
    // A backfill that violates NOT NULL fails the ALTER and leaves no column.
    assert_eq!(
        err_code(
            &mut s,
            "ALTER TABLE t ADD COLUMN c int NOT NULL GENERATED ALWAYS AS (a) STORED"
        )
        .await,
        "23502"
    );
    assert_eq!(
        scalar(
            &mut s,
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_name = 't' AND column_name = 'c'"
        )
        .await,
        "0"
    );
    // Validation applies on ADD too.
    assert_eq!(
        err_code(
            &mut s,
            "ALTER TABLE t ADD COLUMN d int GENERATED ALWAYS AS (b + 1) STORED"
        )
        .await,
        "42P17"
    );
}

#[tokio::test]
async fn alter_add_generated_in_transaction_rolls_back() {
    let mut s = session().await;
    ok(&mut s, "CREATE TABLE t (id int PRIMARY KEY, a int)").await;
    ok(&mut s, "INSERT INTO t VALUES (1, 1)").await;
    ok(&mut s, "BEGIN").await;
    ok(
        &mut s,
        "ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (a + 1) STORED",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (2, 2)").await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, b FROM t ORDER BY id").await,
        vec![r(&["1", "2"]), r(&["2", "3"])]
    );
    ok(&mut s, "ROLLBACK").await;
    assert_eq!(scalar(&mut s, "SELECT count(*) FROM t").await, "1");
    assert_eq!(
        err_code(&mut s, "SELECT b FROM t").await,
        "42703",
        "the column must be gone after ROLLBACK"
    );
}

#[tokio::test]
async fn drop_column_dependencies() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    let (code, msg) = err_info(&mut s, "ALTER TABLE t DROP COLUMN a").await;
    assert_eq!(code, "2BP01");
    assert!(
        msg.contains("cannot drop column a of table t because other objects depend on it"),
        "{msg}"
    );
    // Dropping the generated column itself is fine.
    ok(
        &mut s,
        "ALTER TABLE t ADD COLUMN c int GENERATED ALWAYS AS (a * 3) STORED",
    )
    .await;
    ok(&mut s, "ALTER TABLE t DROP COLUMN c").await;
    // CASCADE drops the dependent generated column too.
    ok(&mut s, "ALTER TABLE t DROP COLUMN a CASCADE").await;
    assert_eq!(
        rows_text(
            &mut s,
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 't' ORDER BY ordinal_position"
        )
        .await,
        vec![r(&["id"])]
    );
    ok(&mut s, "INSERT INTO t (id) VALUES (2)").await;
}

#[tokio::test]
async fn rename_column_rewrites_expression() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    ok(&mut s, "ALTER TABLE t RENAME COLUMN a TO base").await;
    assert_eq!(
        scalar(
            &mut s,
            "SELECT generation_expression FROM information_schema.columns \
             WHERE table_name = 't' AND column_name = 'b'"
        )
        .await,
        "base + 1"
    );
    ok(&mut s, "INSERT INTO t (id, base) VALUES (2, 41)").await;
    ok(&mut s, "UPDATE t SET base = 9 WHERE id = 1").await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, b FROM t ORDER BY id").await,
        vec![r(&["1", "10"]), r(&["2", "42"])]
    );
    // Renaming the generated column itself and a mixed-case rename.
    ok(&mut s, "ALTER TABLE t RENAME COLUMN b TO plus_one").await;
    ok(&mut s, "ALTER TABLE t RENAME COLUMN base TO \"Base\"").await;
    ok(&mut s, "INSERT INTO t (id, \"Base\") VALUES (3, 2)").await;
    assert_eq!(
        scalar(&mut s, "SELECT plus_one FROM t WHERE id = 3").await,
        "3"
    );
    // RENAME TABLE keeps the (unqualified) expression valid.
    ok(&mut s, "ALTER TABLE t RENAME TO t2").await;
    ok(&mut s, "INSERT INTO t2 (id, \"Base\") VALUES (4, 6)").await;
    assert_eq!(
        scalar(&mut s, "SELECT plus_one FROM t2 WHERE id = 4").await,
        "7"
    );
}

#[tokio::test]
async fn alter_type_revalidates_and_recomputes() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b text GENERATED ALWAYS AS (a::text || '!') STORED, \
         c int GENERATED ALWAYS AS (a / 2) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 5)").await;
    assert_eq!(
        rows_text(&mut s, "SELECT b, c FROM t").await,
        vec![r(&["5!", "2"])]
    );
    // Retype the referenced column: stored values are recomputed.
    ok(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE numeric").await;
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["5", "5!"])]
    );
    // Retype the generated column itself: recomputed with the new type.
    ok(&mut s, "ALTER TABLE t ALTER COLUMN c TYPE text").await;
    let c = scalar(&mut s, "SELECT c FROM t").await;
    assert!(c.starts_with("2.5"), "{c}");
    ok(&mut s, "INSERT INTO t (id, a) VALUES (2, 7)").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM t WHERE id = 2").await, "7!");
    // DEFAULT cannot be attached to a generated column.
    assert_eq!(
        err_code(&mut s, "ALTER TABLE t ALTER COLUMN b SET DEFAULT 'x'").await,
        "42601"
    );
}

// ---------------------------------------------------------------------------
// Introspection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn catalog_views_report_generated_columns() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int DEFAULT 3, \
         b int GENERATED ALWAYS AS (a * 2) STORED)",
    )
    .await;
    assert_eq!(
        rows_text(
            &mut s,
            "SELECT column_name, column_default, is_generated, generation_expression \
             FROM information_schema.columns WHERE table_name = 't' ORDER BY ordinal_position"
        )
        .await,
        vec![
            r(&["id", "NULL", "NEVER", "NULL"]),
            r(&["a", "3", "NEVER", "NULL"]),
            r(&["b", "NULL", "ALWAYS", "a * 2"]),
        ]
    );
    assert_eq!(
        rows_text(
            &mut s,
            "SELECT a.attname, a.attgenerated, a.atthasdef FROM pg_attribute a \
             JOIN pg_class c ON c.oid = a.attrelid \
             WHERE c.relname = 't' ORDER BY a.attnum"
        )
        .await,
        vec![r(&["id", "", "f"]), r(&["a", "", "t"]), r(&["b", "s", "t"]),]
    );
    assert_eq!(
        scalar(
            &mut s,
            "SELECT d.adsrc FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid \
             WHERE c.relname = 't' AND d.adnum = 3"
        )
        .await,
        "a * 2"
    );
}

// ---------------------------------------------------------------------------
// Full-text search over a generated tsvector column
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tsvector_generated_column() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE docs (id int PRIMARY KEY, body text, \
         tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', body)) STORED)",
    )
    .await;
    ok(
        &mut s,
        "INSERT INTO docs (id, body) VALUES \
         (1, 'The quick brown foxes jumped'), \
         (2, 'A lazy dog sleeps'), \
         (3, NULL)",
    )
    .await;
    assert_eq!(
        scalar(&mut s, "SELECT tsv::text FROM docs WHERE id = 1").await,
        "'brown':3 'fox':4 'jump':5 'quick':2"
    );
    assert_eq!(
        rows_text(
            &mut s,
            "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', 'fox & jump') ORDER BY id"
        )
        .await,
        vec![r(&["1"])]
    );
    ok(
        &mut s,
        "UPDATE docs SET body = 'foxes everywhere' WHERE id = 2",
    )
    .await;
    assert_eq!(
        rows_text(
            &mut s,
            "SELECT id FROM docs WHERE tsv @@ to_tsquery('english', 'fox') ORDER BY id"
        )
        .await,
        vec![r(&["1"]), r(&["2"])]
    );
    assert_eq!(
        scalar(&mut s, "SELECT count(*) FROM docs WHERE tsv IS NULL").await,
        "1"
    );
    // GIN index over the generated column is accepted.
    ok(&mut s, "CREATE INDEX docs_tsv ON docs USING gin (tsv)").await;
    assert_eq!(
        scalar(
            &mut s,
            "SELECT count(*) FROM docs WHERE tsv @@ plainto_tsquery('english', 'lazy dog')"
        )
        .await,
        "0"
    );
}

// ---------------------------------------------------------------------------
// Transactions, patch_row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn transaction_rollback_discards_generated_writes() {
    let mut s = session().await;
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    ok(&mut s, "BEGIN").await;
    ok(&mut s, "UPDATE t SET a = 50").await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (2, 2)").await;
    assert_eq!(scalar(&mut s, "SELECT sum(b) FROM t").await, "104");
    ok(&mut s, "ROLLBACK").await;
    assert_eq!(
        rows_text(&mut s, "SELECT id, a, b FROM t").await,
        vec![r(&["1", "1", "2"])]
    );
    ok(&mut s, "BEGIN").await;
    ok(&mut s, "UPDATE t SET a = 7").await;
    ok(&mut s, "COMMIT").await;
    assert_eq!(scalar(&mut s, "SELECT b FROM t").await, "14");
}

#[tokio::test]
async fn patch_row_recomputes_generated_columns() {
    let db = db();
    let mut s = Session::new(db.clone(), "guardian");
    ok(
        &mut s,
        "CREATE TABLE t (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a + 1) STORED)",
    )
    .await;
    ok(&mut s, "INSERT INTO t (id, a) VALUES (1, 1)").await;
    let catalog = db.catalog_snapshot().await.unwrap();
    let collection = catalog
        .tables()
        .find(|t| t.name == "t")
        .unwrap()
        .storage_collection
        .clone();
    let docs = db.storage().scan(&collection).await.unwrap();
    let (rid, _) = docs.first().cloned().unwrap();
    db.patch_row(&collection, &rid, &[("a".into(), serde_json::json!(41))])
        .await
        .unwrap();
    assert_eq!(
        rows_text(&mut s, "SELECT a, b FROM t").await,
        vec![r(&["41", "42"])]
    );
}

/// Storage that counts row deletes, to observe what a rewrite persists.
#[derive(Default)]
struct CountingStorage {
    inner: MemoryStorage,
    deletes: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl RelationalStorage for CountingStorage {
    async fn scan(
        &self,
        c: &str,
    ) -> guardian_db::relational::Result<Vec<(String, serde_json::Value)>> {
        self.inner.scan(c).await
    }
    async fn get(
        &self,
        c: &str,
        id: &str,
    ) -> guardian_db::relational::Result<Option<serde_json::Value>> {
        self.inner.get(c, id).await
    }
    async fn put(
        &self,
        c: &str,
        id: &str,
        doc: &serde_json::Value,
    ) -> guardian_db::relational::Result<()> {
        self.inner.put(c, id, doc).await
    }
    async fn delete(&self, c: &str, id: &str) -> guardian_db::relational::Result<()> {
        self.deletes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.delete(c, id).await
    }
    async fn truncate(&self, c: &str) -> guardian_db::relational::Result<()> {
        self.inner.truncate(c).await
    }
    async fn load_catalog(&self) -> guardian_db::relational::Result<Option<serde_json::Value>> {
        self.inner.load_catalog().await
    }
    async fn save_catalog(&self, c: &serde_json::Value) -> guardian_db::relational::Result<()> {
        self.inner.save_catalog(c).await
    }
}

/// A type rewrite deletes only rows whose key moved: storage applies mutations
/// one at a time, so deleting everything first could lose the table.
#[tokio::test]
async fn alter_type_rewrite_deletes_only_moved_rows() {
    let storage = Arc::new(CountingStorage::default());
    let db = Arc::new(Database::new(storage.clone(), "app"));
    let mut s = Session::new(db, "guardian");
    s.execute(
        "CREATE TABLE t (id int PRIMARY KEY, a text, b text GENERATED ALWAYS AS (a::text) STORED)",
    )
    .await
    .unwrap();
    s.execute("INSERT INTO t (id, a) VALUES (1, '01'), (2, '2')")
        .await
        .unwrap();
    s.execute("ALTER TABLE t ALTER COLUMN a TYPE int")
        .await
        .unwrap();
    assert_eq!(
        storage.deletes.load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    match s
        .execute("SELECT b FROM t ORDER BY id")
        .await
        .unwrap()
        .pop()
    {
        Some(ExecResult::Rows { rows, .. }) => {
            let got: Vec<_> = rows.iter().map(|r| r[0].to_text().unwrap()).collect();
            assert_eq!(got, ["1", "2"]);
        }
        _ => panic!("expected rows"),
    }
}
