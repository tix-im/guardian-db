//! `GuardianDB::docs`.

use super::{Client, OpenOptions, Target, content_seed, start_node, stop_node};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use guardian_db::guardian::error::GuardianError;
use guardian_db::traits::{AsyncDocumentFilter, Document, DocumentStore};
use serde_json::Value;
use std::hint::black_box;
use std::sync::Arc;

type Store = Arc<dyn DocumentStore<Error = GuardianError>>;

pub struct Documents {
    node: BenchNode,
    store: Store,
}

impl Target for Documents {
    type Client = DocumentClient;
    const PERSISTENT: bool = true;
    const WRITES_BLOCK: bool = true;
    const NOTES: &'static [&'static str] = &[
        "read: DocumentStore::get compares against every key, so it is linear in the number \
         of records",
        "scan: `query` with an _id range filter, which visits every document",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let node = start_node(&options.dir).await?;
        let store = node.db.docs("bench-docs", None).await?;
        Ok(Self { node, store })
    }

    async fn client(&self) -> Result<DocumentClient> {
        Ok(DocumentClient(self.store.clone()))
    }

    async fn close(self) {
        drop(self.store);
        stop_node(self.node).await;
    }
}

pub struct DocumentClient(Store);

impl Client for DocumentClient {
    type Value = Document;

    fn value(&self, index: u64, version: u64, bytes: usize) -> Document {
        let mut document = payload::document(index, bytes);
        if version != 0 {
            document["payload"] = Value::from(payload::text(content_seed(index, version), bytes));
        }
        Box::new(document)
    }

    async fn insert(&mut self, _: u64, value: Document) -> Result<()> {
        self.0.put(value).await?;
        Ok(())
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        Ok(!black_box(self.0.get(&payload::key(index), None).await?).is_empty())
    }

    async fn update(&mut self, index: u64, value: Document) -> Result<()> {
        self.insert(index, value).await
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        let range = payload::key(start)..payload::key(start + count as u64);
        let filter: AsyncDocumentFilter = Box::pin(move |document: &Document| {
            let matches = document
                .downcast_ref::<Value>()
                .and_then(|value| value["_id"].as_str())
                .is_some_and(|id| range.start.as_str() <= id && id < range.end.as_str());
            Box::pin(async move { Ok(matches) })
        });
        Ok(black_box(self.0.query(filter).await?).len())
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        self.0.delete(&payload::key(index)).await?;
        Ok(())
    }
}
