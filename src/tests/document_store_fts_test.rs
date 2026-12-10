//! Native document-store full-text search (RFC 0006 §5): write-path hooks,
//! query features, index location policy, persistence and spec changes.

use crate::address::{Address, GuardianDBAddress};
use crate::events::EventBus;
use crate::log::identity::{Identity, Signatures};
use crate::message_marshaler::PostcardMarshaler;
use crate::messaging::new_channel_factory;
use crate::p2p::network::client::IrohClient;
use crate::p2p::network::config::ClientConfig;
use crate::stores::document_store::GuardianDBDocumentStore;
use crate::stores::operation::Operation;
use crate::stores::payload_codec::{PayloadCodec, RecordCtx, SharedPayloadCodec};
use crate::traits::{
    FullTextSearch, NewStoreOptions, SearchOptions, Store, TextField, TextIndexSpec,
};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn identity() -> Arc<Identity> {
    Arc::new(Identity::new(
        "fts-user",
        "fts-public-key",
        Signatures::new("fts-id-sig", "fts-pub-sig"),
    ))
}

fn address(name: &str) -> Arc<dyn Address + Send + Sync> {
    let hash: [u8; 32] = blake3::hash(name.as_bytes()).into();
    Arc::new(GuardianDBAddress::new(
        iroh_blobs::Hash::from(hash),
        name.to_string(),
    ))
}

fn unique_name() -> String {
    format!(
        "fts-docstore-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

/// Reversible test codec (not encryption): flips every bit.
#[derive(Debug)]
struct BitFlip;

impl PayloadCodec for BitFlip {
    fn encode(&self, _: &RecordCtx<'_>, p: &[u8]) -> crate::guardian::error::Result<Vec<u8>> {
        Ok(p.iter().map(|b| !b).collect())
    }
    fn decode(&self, _: &RecordCtx<'_>, s: &[u8]) -> crate::guardian::error::Result<Vec<u8>> {
        Ok(s.iter().map(|b| !b).collect())
    }
    fn codec_id(&self) -> &str {
        "test-bitflip"
    }
}

async fn open_store(
    client: &Arc<IrohClient>,
    dir: &Path,
    name: &str,
    codec: Option<SharedPayloadCodec>,
) -> GuardianDBDocumentStore {
    let event_bus = EventBus::new();
    let pubsub = Arc::new(
        client
            .backend()
            .clone()
            .create_pubsub_interface()
            .await
            .unwrap(),
    );
    let channel_factory = new_channel_factory(client.clone()).await.unwrap();
    let payload_emitter = crate::events::PayloadEmitter::new(&event_bus)
        .await
        .unwrap();
    let direct_channel = channel_factory(Arc::new(payload_emitter), None)
        .await
        .unwrap();
    let options = NewStoreOptions {
        event_bus: Some(event_bus),
        pubsub: Some(pubsub),
        message_marshaler: Some(Arc::new(PostcardMarshaler::new())),
        direct_channel: Some(direct_channel),
        directory: dir.join("instance").to_string_lossy().to_string(),
        payload_codec: codec,
        ..Default::default()
    };
    GuardianDBDocumentStore::new(client.clone(), identity(), address(name), options)
        .await
        .unwrap()
}

async fn client(dir: &Path) -> Arc<IrohClient> {
    let cfg = ClientConfig {
        data_store_path: Some(dir.join("iroh")),
        ..ClientConfig::development()
    };
    Arc::new(IrohClient::new(cfg).await.unwrap())
}

fn spec() -> TextIndexSpec {
    TextIndexSpec::new("articles", "english")
        .field(TextField::new("/title").boost(2.0))
        .field(TextField::new("/body"))
        .field(TextField::new("/meta/tags"))
}

async fn keys(store: &GuardianDBDocumentStore, q: &str) -> Vec<String> {
    let mut k: Vec<String> = store
        .search("articles", q, SearchOptions::default().limit(100))
        .await
        .unwrap()
        .into_iter()
        .map(|h| h.key)
        .collect();
    k.sort();
    k
}

fn article(id: &str, title: &str, body: &str, tags: &[&str]) -> serde_json::Value {
    json!({"_id": id, "title": title, "body": body, "meta": {"tags": tags}})
}

#[derive(Debug)]
struct RejectBatchKey;

impl PayloadCodec for RejectBatchKey {
    fn encode(&self, ctx: &RecordCtx<'_>, p: &[u8]) -> crate::guardian::error::Result<Vec<u8>> {
        if ctx.key == "rejected" {
            return Err(crate::guardian::error::GuardianError::Store(
                "injected batch encode failure".into(),
            ));
        }
        Ok(p.to_vec())
    }

    fn decode(&self, _: &RecordCtx<'_>, s: &[u8]) -> crate::guardian::error::Result<Vec<u8>> {
        Ok(s.to_vec())
    }

    fn codec_id(&self) -> &str {
        "test-reject-batch-key"
    }
}

#[tokio::test]
async fn concrete_put_all_partial_failure_keeps_applied_keys_searchable() {
    let tmp = TempDir::new().unwrap();
    let c = client(tmp.path()).await;
    let mut store = open_store(
        &c,
        tmp.path(),
        &unique_name(),
        Some(Arc::new(RejectBatchKey)),
    )
    .await;
    store.ensure_text_index(spec()).await.unwrap();

    // Call the concrete batch implementation, not the wrapper's put loop.
    let err = store
        .put_all(vec![
            article("applied", "searchable", "successful prefix", &[]),
            article("rejected", "searchable", "failed key", &[]),
            article("later", "searchable", "unattempted suffix", &[]),
        ])
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("injected batch encode failure"),
        "{err}"
    );
    // No sync or ensure: the batch itself must feed its successfully applied keys.
    assert_eq!(keys(&store, "searchable").await, vec!["applied"]);
    store.close().await.unwrap();
}

#[tokio::test]
async fn every_write_path_feeds_the_index() {
    let tmp = TempDir::new().unwrap();
    let c = client(tmp.path()).await;
    let mut store = open_store(&c, tmp.path(), &unique_name(), None).await;

    // Docs written before the index exists are caught up by ensure.
    store
        .put(article(
            "a",
            "Rust search engines",
            "tantivy is fast",
            &["rust"],
        ))
        .await
        .unwrap();
    store.ensure_text_index(spec()).await.unwrap();
    assert_eq!(keys(&store, "tantivy").await, vec!["a"]);

    // put_impl, put_all, put_batch, and the Store::add_operation path.
    store
        .put_impl(article("b", "Gardening", "tomatoes and basil", &[]))
        .await
        .unwrap();
    store
        .put_all(vec![
            article("c", "Cooking basil pesto", "", &["food"]),
            article("d", "Nothing", "irrelevant", &[]),
        ])
        .await
        .unwrap();
    store
        .put_batch(vec![article("e", "Basil varieties", "", &[])])
        .await
        .unwrap();
    let op_doc = serde_json::to_vec(&article("f", "Operation basil", "", &[])).unwrap();
    store
        .add_operation(
            Operation::new(Some("f".into()), "PUT".into(), Some(op_doc)),
            None,
        )
        .await
        .unwrap();
    assert_eq!(keys(&store, "basil").await, vec!["b", "c", "e", "f"]);

    // Update replaces the old text.
    store
        .put(article("b", "Gardening", "only roses now", &[]))
        .await
        .unwrap();
    assert_eq!(keys(&store, "basil").await, vec!["c", "e", "f"]);
    assert_eq!(keys(&store, "rose").await, vec!["b"]);

    // Deletes through every path.
    store.delete("c").await.unwrap();
    store.delete_impl("e").await.unwrap();
    store
        .add_operation(Operation::new(Some("f".into()), "DEL".into(), None), None)
        .await
        .unwrap();
    assert!(keys(&store, "basil").await.is_empty());

    // A full refresh from iroh-docs leaves everything consistent.
    store.sync_index_from_docs().await.unwrap();
    assert_eq!(keys(&store, "tantivy OR rose").await, vec!["a", "b"]);
    store.close().await.unwrap();
}

#[tokio::test]
async fn query_features_snippets_and_documents() {
    let tmp = TempDir::new().unwrap();
    let c = client(tmp.path()).await;
    let mut store = open_store(&c, tmp.path(), &unique_name(), None).await;
    store.ensure_text_index(spec()).await.unwrap();
    store
        .put_all(vec![
            article("t", "Search", "nothing else", &[]),
            article(
                "b",
                "Other",
                "a long body about search and <html> engines",
                &[],
            ),
            article("g", "Tagged", "plain", &["search"]),
        ])
        .await
        .unwrap();

    // Field scoping through full path and alias.
    assert_eq!(keys(&store, "title:search").await, vec!["t"]);
    assert_eq!(keys(&store, "meta.tags:search").await, vec!["g"]);
    assert_eq!(keys(&store, "tags:search").await, vec!["g"]);
    assert_eq!(keys(&store, "search -tags:search").await, vec!["b", "t"]);
    assert_eq!(keys(&store, "engin*").await, vec!["b"]);
    assert_eq!(
        keys(&store, "\"search engines\"").await,
        Vec::<String>::new()
    );
    assert!(
        store
            .search("articles", "nope:x", SearchOptions::default())
            .await
            .is_err()
    );
    assert!(
        store
            .search("missing", "x", SearchOptions::default())
            .await
            .is_err()
    );

    // The title boost (2.0) ranks the title hit first.
    let hits = store
        .search(
            "articles",
            "search",
            SearchOptions::default().with_documents(true).snippets(true),
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].key, "t");
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));
    let b = hits.iter().find(|h| h.key == "b").unwrap();
    assert_eq!(b.document.as_ref().unwrap()["title"], "Other");
    let snip = &b.snippets["/body"];
    assert!(snip.contains("<b>search</b>"), "{snip}");
    assert!(snip.contains("&lt;html&gt;"), "{snip}");
    assert!(!b.snippets.contains_key("/title"));
    assert!(hits[0].snippets["/title"].contains("<b>Search</b>"));

    // Paging slices the ranked list.
    let page = store
        .search(
            "articles",
            "search",
            SearchOptions::default().offset(1).limit(1),
        )
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].key, hits[1].key);
    assert!(page[0].document.is_none() && page[0].snippets.is_empty());
    store.close().await.unwrap();
}

#[tokio::test]
async fn codec_stores_default_to_ram_and_index_plaintext() {
    let tmp = TempDir::new().unwrap();
    let c = client(tmp.path()).await;
    let mut store = open_store(&c, tmp.path(), &unique_name(), Some(Arc::new(BitFlip))).await;
    store
        .put(article("x", "Secret plans", "attack at dawn", &[]))
        .await
        .unwrap();
    store.ensure_text_index(spec()).await.unwrap();
    let stats = store.text_index_stats("articles").unwrap();
    assert!(stats.dir.is_none(), "codec store must default to RAM");
    assert_eq!(keys(&store, "dawn").await, vec!["x"]);
    let hit = &store
        .search(
            "articles",
            "dawn",
            SearchOptions::default().with_documents(true),
        )
        .await
        .unwrap()[0];
    assert_eq!(hit.document.as_ref().unwrap()["title"], "Secret plans");

    // Explicit opt-in puts it on disk.
    store
        .ensure_text_index(spec().store_on_disk(true))
        .await
        .unwrap();
    let stats = store.text_index_stats("articles").unwrap();
    assert!(stats.dir.as_ref().is_some_and(|d| d.exists()));
    assert_eq!(keys(&store, "dawn").await, vec!["x"]);
    store.close().await.unwrap();
}

#[tokio::test]
async fn spec_changes_restart_and_drop() {
    let tmp = TempDir::new().unwrap();
    let c = client(tmp.path()).await;
    let name = unique_name();
    let mut store = open_store(&c, tmp.path(), &name, None).await;
    let docs: Vec<_> = (0..20)
        .map(|i| article(&format!("k{i}"), &format!("title {i}"), "shared body", &[]))
        .collect();
    store.put_all(docs).await.unwrap();

    store.ensure_text_index(spec()).await.unwrap();
    let first = store.text_index_stats("articles").unwrap();
    assert_eq!(first.last_reconcile.added, 20);
    assert_eq!(first.docs_analyzed, 20);
    let dir = first.dir.clone().expect("on-disk index");
    assert!(dir.ends_with(Path::new("articles")));

    // Same spec: no-op. Boost change: same engine, nothing re-analyzed.
    store.ensure_text_index(spec()).await.unwrap();
    let mut boosted = spec();
    boosted.fields[1].boost = 5.0;
    store.ensure_text_index(boosted.clone()).await.unwrap();
    assert_eq!(
        store.text_index_stats("articles").unwrap().docs_analyzed,
        20
    );
    assert_eq!(store.text_indexes().await.unwrap(), vec![boosted]);

    // Changed fields: rebuild.
    let narrowed = TextIndexSpec::new("articles", "english").field(TextField::new("/title"));
    store.ensure_text_index(narrowed.clone()).await.unwrap();
    let rebuilt = store.text_index_stats("articles").unwrap();
    assert_eq!(rebuilt.last_reconcile.added, 20);
    assert!(keys(&store, "shared").await.is_empty());
    assert_eq!(keys(&store, "title:3").await, vec!["k3"]);

    // A second store in the same instance directory gets its own index.
    let mut other = open_store(&c, tmp.path(), &unique_name(), None).await;
    other.ensure_text_index(narrowed.clone()).await.unwrap();
    other.put(article("o1", "title 3", "", &[])).await.unwrap();
    let other_dir = other.text_index_stats("articles").unwrap().dir.unwrap();
    assert_ne!(other_dir, dir);
    assert_eq!(
        other
            .search("articles", "3", SearchOptions::default())
            .await
            .unwrap()
            .into_iter()
            .map(|h| h.key)
            .collect::<Vec<_>>(),
        vec!["o1"]
    );
    assert_eq!(keys(&store, "3").await, vec!["k3"]);

    // Restart: the on-disk index is reused, nothing is re-analyzed.
    store
        .put(article("k3", "title three", "", &[]))
        .await
        .unwrap();
    store.close().await.unwrap();
    drop(store);
    let store = open_store(&c, tmp.path(), &name, None).await;
    store.ensure_text_index(narrowed.clone()).await.unwrap();
    let reopened = store.text_index_stats("articles").unwrap();
    assert_eq!(reopened.dir.as_ref(), Some(&dir));
    assert!(reopened.last_reconcile.fast_path, "{reopened:?}");
    assert_eq!(reopened.docs_analyzed, 0);
    assert_eq!(reopened.engine.committed_docs, 20);
    assert_eq!(keys(&store, "three").await, vec!["k3"]);

    // Dropping the index deletes its files; dropping the store deletes all.
    store.drop_text_index("articles").await.unwrap();
    assert!(!dir.exists());
    assert!(store.text_indexes().await.unwrap().is_empty());
    other.drop().await.unwrap();
    assert!(!other_dir.exists());
    store.close().await.unwrap();
}
