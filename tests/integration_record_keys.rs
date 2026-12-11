//! A write touches exactly one record, even when its key is a prefix of others.
//!
//! iroh-docs removes every older entry whose key starts with a written or deleted
//! key, so records need prefix-free keys. The loss was invisible until the
//! in-memory mirror was rebuilt, hence the explicit reload in every check.
mod common;

use common::{TestNode, connect_nodes};
use guardian_db::traits::{CreateDBOptions, DocumentStore, Store};
use iroh_docs::DocTicket;
use serde_json::json;
use std::str::FromStr;
use std::time::Duration;

const KEYS: [&str; 4] = ["a", "ab", "abc", "b"];

/// The stored keys after rebuilding the mirror from iroh-docs.
async fn reloaded<S: Store + ?Sized>(store: &S) -> Vec<String>
where
    S::Error: std::fmt::Debug,
{
    store.load(0).await.expect("reload from iroh-docs");
    let mut keys = store.index().keys().expect("index keys");
    keys.sort();
    keys
}

#[tokio::test]
async fn documents_survive_writes_to_a_prefix_key() {
    let node = TestNode::new("prefix_docs").await.unwrap();
    let docs = node.db.docs("prefix-docs", None).await.unwrap();
    for k in KEYS {
        docs.put(Box::new(json!({"_id": k}))).await.unwrap();
    }
    docs.put(Box::new(json!({"_id": "a", "v": 2})))
        .await
        .unwrap();
    assert_eq!(reloaded(docs.as_ref()).await, KEYS);
    docs.delete("a").await.unwrap();
    assert_eq!(reloaded(docs.as_ref()).await, KEYS[1..]);
}

#[test]
fn documents_survive_a_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    TestNode::run_once(dir.path(), |db| async move {
        let docs = db.docs("prefix-restart", None).await.unwrap();
        for k in KEYS.into_iter().chain(["a"]) {
            docs.put(Box::new(json!({"_id": k}))).await.unwrap();
        }
        docs.delete("ab").await.unwrap();
    });
    TestNode::run_once(dir.path(), |db| async move {
        let docs = db.docs("prefix-restart", None).await.unwrap();
        assert_eq!(reloaded(docs.as_ref()).await, ["a", "abc", "b"]);
    });
}

#[tokio::test]
async fn key_values_survive_writes_to_a_prefix_key() {
    let node = TestNode::new("prefix_kv").await.unwrap();
    let kv = node.db.key_value("prefix-kv", None).await.unwrap();
    for k in KEYS {
        kv.put(k, b"1".to_vec()).await.unwrap();
    }
    kv.put("a", b"2".to_vec()).await.unwrap();
    assert_eq!(reloaded(kv.as_ref()).await, KEYS);
    assert_eq!(kv.get("a").await.unwrap().unwrap(), b"2");
    kv.delete("a").await.unwrap();
    assert_eq!(reloaded(kv.as_ref()).await, KEYS[1..]);
}

#[tokio::test]
async fn vectors_survive_writes_to_a_prefix_key() {
    let node = TestNode::new("prefix_vec").await.unwrap();
    let vs = node.db.vector("prefix-vec", None).await.unwrap();
    for k in KEYS {
        vs.put(k, b"1".to_vec()).await.unwrap();
    }
    vs.put("a", b"2".to_vec()).await.unwrap();
    assert_eq!(reloaded(vs.as_ref()).await, KEYS);
    vs.delete("a").await.unwrap();
    assert_eq!(reloaded(vs.as_ref()).await, KEYS[1..]);
}

/// A namespace written by GuardianDB ≤ 0.20.26 holds bare keys: they stay
/// readable, and updating or deleting one leaves its neighbours alone.
#[tokio::test]
async fn bare_key_records_stay_usable() {
    let node = TestNode::new("prefix_legacy").await.unwrap();
    let docs = node.db.docs("prefix-legacy", None).await.unwrap();

    // Write the old format straight to the namespace.
    let ticket = DocTicket::from_str(&docs.share_ticket().await.unwrap()).unwrap();
    let mut raw = node.iroh.docs_client().await.unwrap();
    let author = raw.get_or_init_author().await.unwrap();
    let doc = raw.open_doc(ticket.capability.id()).await.unwrap().unwrap();
    for k in KEYS {
        let value = serde_json::to_vec(&json!({"_id": k, "v": 1})).unwrap();
        raw.set_bytes(&doc, author, k.as_bytes().to_vec(), value)
            .await
            .unwrap();
    }
    assert_eq!(reloaded(docs.as_ref()).await, KEYS);

    docs.put(Box::new(json!({"_id": "a", "v": 2})))
        .await
        .unwrap();
    assert_eq!(reloaded(docs.as_ref()).await, KEYS);
    let got = docs.get("a", None).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0]
            .downcast_ref::<serde_json::Value>()
            .map(|d| d["v"].clone()),
        Some(json!(2))
    );

    // Deleting hides both the updated record and a never-rewritten one for good.
    docs.delete("a").await.unwrap();
    docs.delete("ab").await.unwrap();
    assert_eq!(reloaded(docs.as_ref()).await, KEYS[2..]);
}

/// Deleting on one peer removes only that record on the other.
#[tokio::test]
async fn replicated_deletes_are_exact() {
    let a = TestNode::new("prefix_repl_a").await.unwrap();
    let b = TestNode::new("prefix_repl_b").await.unwrap();
    connect_nodes(&a, &b).await.unwrap();

    let docs_a = a.db.docs("prefix-repl", None).await.unwrap();
    for k in KEYS {
        docs_a.put(Box::new(json!({"_id": k}))).await.unwrap();
    }
    let opts = CreateDBOptions {
        doc_ticket: Some(docs_a.share_ticket().await.unwrap()),
        ..Default::default()
    };
    let docs_b = b.db.docs("prefix-repl", Some(opts)).await.unwrap();
    eventually(docs_b.as_ref(), &KEYS).await;

    // Both directions: B's author deletes a record written by A's author.
    docs_a.delete("a").await.unwrap();
    eventually(docs_b.as_ref(), &KEYS[1..]).await;
    docs_b.delete("ab").await.unwrap();
    eventually(docs_a.as_ref(), &KEYS[2..]).await;
}

async fn eventually(
    store: &dyn DocumentStore<Error = guardian_db::guardian::error::GuardianError>,
    want: &[&str],
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let got = reloaded(store).await;
        if got == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {want:?}, got {got:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(feature = "sql")]
#[tokio::test]
async fn sql_rows_survive_writes_to_a_prefix_id() {
    use guardian_db::sql::engine::Session;
    use guardian_db::sql::{ExecResult, GuardianRelationalStorage, open_sql};

    async fn ids(s: &mut Session<GuardianRelationalStorage>, table: &str) -> Vec<String> {
        let sql = format!("SELECT id FROM {table} ORDER BY id");
        match s.execute(&sql).await.unwrap().pop() {
            Some(ExecResult::Rows { rows, .. }) => {
                rows.iter().map(|r| r[0].to_text().unwrap()).collect()
            }
            _ => panic!("expected rows"),
        }
    }

    let node = TestNode::new("prefix_sql").await.unwrap();
    let db = open_sql(&node.db, "prefix-sql").await.unwrap();
    let mut s = Session::new(db.clone(), "guardian");
    s.execute(
        "CREATE TABLE t (id int PRIMARY KEY, v int); \
         CREATE TABLE tt (id text PRIMARY KEY); \
         INSERT INTO tt VALUES ('x'), ('xy'); \
         INSERT INTO t VALUES (2, 0), (10, 0), (11, 0)",
    )
    .await
    .unwrap();

    for (dml, want) in [
        ("INSERT INTO t VALUES (1, 0)", &["1", "2", "10", "11"][..]),
        (
            "UPDATE t SET v = 1 WHERE id = 1",
            &["1", "2", "10", "11"][..],
        ),
        ("DELETE FROM t WHERE id = 1", &["2", "10", "11"]),
        ("DELETE FROM tt WHERE id = 'x'", &["2", "10", "11"]),
    ] {
        s.execute(dml).await.unwrap();
        db.storage().refresh().await.unwrap();
        assert_eq!(ids(&mut s, "t").await, want, "after {dml}");
    }
    assert_eq!(ids(&mut s, "tt").await, ["xy"]);
}
