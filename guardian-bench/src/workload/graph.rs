//! `GuardianDB::graph`, which exists only in this fork of guardian-db.

use super::{Client, OpenOptions, Target, content_seed, start_node, stop_node};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use guardian_db::guardian::error::GuardianError;
use guardian_db::traits::GraphStore;
use std::hint::black_box;
use std::sync::Arc;

type Store = Arc<dyn GraphStore<Error = GuardianError>>;

pub struct Graph {
    node: BenchNode,
    store: Store,
}

impl Target for Graph {
    type Client = GraphClient;
    const PERSISTENT: bool = true;
    const NOTES: &'static [&'static str] = &[
        "records are graph nodes; inserting one also adds an edge to the previous record",
        "every write appends to an oplog that is re-serialised as a whole, so the cost grows \
         with the number of writes; compare only runs with equal --records and --ops",
        "scan: the store has no range query; it copies all nodes and takes those from the \
         start key on",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let node = start_node(&options.dir).await?;
        let store = node.db.graph("bench-graph", None).await?;
        Ok(Self { node, store })
    }

    async fn client(&self) -> Result<GraphClient> {
        Ok(GraphClient(self.store.clone()))
    }

    async fn close(self) {
        drop(self.store);
        stop_node(self.node).await;
    }
}

pub struct GraphClient(Store);

impl Client for GraphClient {
    type Value = Vec<u8>;

    fn value(&self, index: u64, version: u64, bytes: usize) -> Vec<u8> {
        payload::bytes(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        let id = payload::key(index);
        self.0.put_node(&id, value).await?;
        if let Some(previous) = index.checked_sub(1) {
            let edge = format!("{id}->{}", payload::key(previous));
            self.0.put_edge(&edge, b"follows".to_vec()).await?;
        }
        Ok(())
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        Ok(black_box(self.0.get_node(&payload::key(index)).await?).is_some())
    }

    async fn update(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        self.0.put_node(&payload::key(index), value).await?;
        Ok(())
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        let start = payload::key(start);
        let mut nodes: Vec<_> = self
            .0
            .all_nodes()
            .into_iter()
            .filter(|(id, _)| *id >= start)
            .collect();
        nodes.sort_unstable();
        nodes.truncate(count);
        Ok(black_box(nodes).len())
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        self.0.delete_node(&payload::key(index)).await?;
        Ok(())
    }
}
