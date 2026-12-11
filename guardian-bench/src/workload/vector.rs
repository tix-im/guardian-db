//! `GuardianDB::vector`, which exists only in this fork of guardian-db.
//!
//! The store keeps opaque records and does no similarity search, so this measures the
//! same operations as `kv`, plus the change notification sent on every write.

use super::{Client, OpenOptions, Target, content_seed, start_node, stop_node};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use guardian_db::guardian::error::GuardianError;
use guardian_db::traits::VectorStore;
use std::hint::black_box;
use std::sync::Arc;

type Store = Arc<dyn VectorStore<Error = GuardianError>>;

pub struct Vectors {
    node: BenchNode,
    store: Store,
}

impl Target for Vectors {
    type Client = VectorClient;
    const PERSISTENT: bool = true;
    const WRITES_BLOCK: bool = true;
    const NOTES: &'static [&'static str] = &[
        "scan: the store has no range query; it lists all keys, sorts those from the start \
         key and gets each",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let node = start_node(&options.dir).await?;
        let store = node.db.vector("bench-vector", None).await?;
        Ok(Self { node, store })
    }

    async fn client(&self) -> Result<VectorClient> {
        Ok(VectorClient(self.store.clone()))
    }

    async fn close(self) {
        drop(self.store);
        stop_node(self.node).await;
    }
}

pub struct VectorClient(Store);

impl Client for VectorClient {
    type Value = Vec<u8>;

    fn value(&self, index: u64, version: u64, bytes: usize) -> Vec<u8> {
        payload::bytes(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        self.0.put(&payload::key(index), value).await?;
        Ok(())
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        Ok(black_box(self.0.get(&payload::key(index)).await?).is_some())
    }

    async fn update(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        self.insert(index, value).await
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        let start = payload::key(start);
        let mut keys = self.0.keys();
        keys.retain(|key| *key >= start);
        keys.sort_unstable();
        keys.truncate(count);
        let mut found = 0;
        for key in &keys {
            found += usize::from(black_box(self.0.get(key).await?).is_some());
        }
        Ok(found)
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        self.0.delete(&payload::key(index)).await?;
        Ok(())
    }
}
