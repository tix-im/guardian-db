//! Two-node integration tests for native document-store full-text search
//! (RFC 0006 §5): a peer's search reflects replicated puts, updates and
//! deletes; codec stores keep their index in RAM; stores never share indexes.
mod common;

use common::{TestNode, connect_nodes, init_test_logging, wait_for_propagation};
use guardian_db::guardian::error::GuardianError;
use guardian_db::stores::payload_codec::{PayloadCodec, RecordCtx};
use guardian_db::traits::{
    CreateDBOptions, DocumentStore, FullTextSearch, SearchOptions, TextField, TextIndexSpec,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn spec() -> TextIndexSpec {
    TextIndexSpec::new("notes", "english")
        .field(TextField::new("/title").boost(2.0))
        .field(TextField::new("/body"))
}

fn note(id: &str, title: &str, body: &str) -> Box<serde_json::Value> {
    Box::new(json!({"_id": id, "title": title, "body": body}))
}

fn fts(store: &Arc<dyn DocumentStore<Error = GuardianError>>) -> &dyn FullTextSearch {
    store
        .full_text()
        .expect("document store has full-text search")
}

async fn keys(store: &Arc<dyn DocumentStore<Error = GuardianError>>, q: &str) -> Vec<String> {
    let mut k: Vec<String> = fts(store)
        .search("notes", q, SearchOptions::default().limit(100))
        .await
        .expect("search")
        .into_iter()
        .map(|h| h.key)
        .collect();
    k.sort();
    k
}

/// Poll `q` on `store` until it returns `want` (replication is eventual).
async fn eventually(store: &Arc<dyn DocumentStore<Error = GuardianError>>, q: &str, want: &[&str]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        // Explicit sync too, in case no live event fires.
        let _ = store.sync(Vec::new()).await;
        let got = keys(store, q).await;
        if got == want {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("search {q:?}: expected {want:?}, got {got:?}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Reversible test codec (not encryption): flips every bit.
#[derive(Debug)]
struct BitFlip;

impl PayloadCodec for BitFlip {
    fn encode(&self, _: &RecordCtx<'_>, p: &[u8]) -> guardian_db::guardian::error::Result<Vec<u8>> {
        Ok(p.iter().map(|b| !b).collect())
    }
    fn decode(&self, _: &RecordCtx<'_>, s: &[u8]) -> guardian_db::guardian::error::Result<Vec<u8>> {
        Ok(s.iter().map(|b| !b).collect())
    }
    fn codec_id(&self) -> &str {
        "test-bitflip"
    }
}

/// Fail during the write loop, after the first key has reached storage.
#[derive(Debug)]
struct RejectSecondKey;

impl PayloadCodec for RejectSecondKey {
    fn encode(
        &self,
        ctx: &RecordCtx<'_>,
        p: &[u8],
    ) -> guardian_db::guardian::error::Result<Vec<u8>> {
        if ctx.key == "rejected" {
            return Err(GuardianError::Store("injected batch encode failure".into()));
        }
        Ok(p.to_vec())
    }

    fn decode(&self, _: &RecordCtx<'_>, s: &[u8]) -> guardian_db::guardian::error::Result<Vec<u8>> {
        Ok(s.to_vec())
    }

    fn codec_id(&self) -> &str {
        "test-reject-second-key"
    }
}

#[tokio::test]
async fn put_all_partial_failure_keeps_applied_keys_searchable() {
    let node = TestNode::new("fts_partial_batch").await.expect("node");
    let docs = node
        .db
        .docs(
            "fts-partial",
            Some(CreateDBOptions {
                payload_codec: Some(Arc::new(RejectSecondKey)),
                ..Default::default()
            }),
        )
        .await
        .expect("store");
    fts(&docs).ensure_text_index(spec()).await.unwrap();

    let err = docs
        .put_all(vec![
            note("applied", "searchable", "successful prefix"),
            note("rejected", "searchable", "failed key"),
            note("unattempted", "searchable", "unattempted suffix"),
        ])
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("injected batch encode failure"),
        "{err}"
    );
    // No sync or ensure here: the batch's own feed must expose its prefix.
    assert_eq!(keys(&docs, "searchable").await, vec!["applied"]);
    assert_eq!(docs.get("applied", None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn peer_search_follows_replicated_writes() {
    init_test_logging();
    let a = TestNode::new("fts_a").await.expect("node a");
    let b = TestNode::new("fts_b").await.expect("node b");
    connect_nodes(&a, &b).await.expect("connect");

    let docs_a = a.db.docs("fts-shared", None).await.expect("docs a");
    docs_a
        .put(note(
            "n1",
            "Replicated search",
            "written before the peer joined",
        ))
        .await
        .expect("put n1");
    let docs_b = b.db.docs("fts-shared", None).await.expect("docs b");
    wait_for_propagation().await;
    a.db.connect_to_peer(b.iroh.node_id()).await.expect("a->b");
    b.db.connect_to_peer(a.iroh.node_id()).await.expect("b->a");

    fts(&docs_a)
        .ensure_text_index(spec())
        .await
        .expect("ensure a");
    fts(&docs_b)
        .ensure_text_index(spec())
        .await
        .expect("ensure b");
    // Idempotent on every open.
    fts(&docs_b)
        .ensure_text_index(spec())
        .await
        .expect("ensure b again");

    eventually(&docs_b, "replicated", &["n1"]).await;

    // Put.
    docs_a
        .put(note(
            "n2",
            "Gossip protocols",
            "anti-entropy and reconciliation",
        ))
        .await
        .expect("put n2");
    eventually(&docs_b, "gossip", &["n2"]).await;

    // Update: the old text disappears, the new one is found.
    docs_a
        .put(note(
            "n2",
            "Willow protocol",
            "range-based set reconciliation",
        ))
        .await
        .expect("update n2");
    eventually(&docs_b, "willow", &["n2"]).await;
    eventually(&docs_b, "gossip", &[]).await;

    // Delete.
    docs_a.delete("n1").await.expect("delete n1");
    eventually(&docs_b, "replicated", &[]).await;

    // Field scoping, snippets and documents on the replica.
    let hits = fts(&docs_b)
        .search(
            "notes",
            "body:reconciliation",
            SearchOptions::default().with_documents(true).snippets(true),
        )
        .await
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, "n2");
    assert_eq!(
        hits[0].document.as_ref().unwrap()["title"],
        "Willow protocol"
    );
    assert!(
        hits[0].snippets["/body"].contains("<b>reconciliation</b>"),
        "{:?}",
        hits[0].snippets
    );
    assert!(keys(&docs_b, "title:reconciliation").await.is_empty());
}

#[tokio::test]
async fn codec_store_index_is_ram_and_stores_do_not_collide() {
    init_test_logging();
    let node = TestNode::new("fts_single").await.expect("node");

    let plain_1 = node.db.docs("fts-one", None).await.expect("store one");
    let plain_2 = node.db.docs("fts-two", None).await.expect("store two");
    let opts = CreateDBOptions {
        payload_codec: Some(Arc::new(BitFlip)),
        ..Default::default()
    };
    let secret = node
        .db
        .docs("fts-secret", Some(opts))
        .await
        .expect("codec store");

    for s in [&plain_1, &plain_2, &secret] {
        fts(s).ensure_text_index(spec()).await.expect("ensure");
    }
    plain_1
        .put(note("same-key", "apples", "red fruit"))
        .await
        .unwrap();
    plain_2
        .put(note("same-key", "oranges", "orange fruit"))
        .await
        .unwrap();
    secret
        .put(note("s1", "classified", "the eagle has landed"))
        .await
        .unwrap();

    assert_eq!(keys(&plain_1, "apples").await, vec!["same-key"]);
    assert!(keys(&plain_1, "oranges").await.is_empty());
    assert_eq!(keys(&plain_2, "oranges").await, vec!["same-key"]);
    assert!(keys(&plain_2, "apples").await.is_empty());
    assert_eq!(keys(&secret, "eagle").await, vec!["s1"]);

    let d1 = fts(&plain_1)
        .text_index_stats("notes")
        .unwrap()
        .dir
        .unwrap();
    let d2 = fts(&plain_2)
        .text_index_stats("notes")
        .unwrap()
        .dir
        .unwrap();
    assert_ne!(d1, d2, "stores must not share an index directory");
    assert!(d1.exists() && d2.exists());
    assert!(
        fts(&secret)
            .text_index_stats("notes")
            .unwrap()
            .dir
            .is_none(),
        "codec stores default to a RAM index"
    );
}
