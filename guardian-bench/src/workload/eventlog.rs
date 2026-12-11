//! `GuardianDB::log`.

use super::{Client, OpenOptions, Target, content_seed, start_node, stop_node};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use guardian_db::guardian::error::GuardianError;
use guardian_db::stores::operation::Operation;
use guardian_db::traits::{EventLogStore, StreamOptions};
use iroh_blobs::Hash;
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::{Arc, RwLock};

type Store = Arc<dyn EventLogStore<Error = GuardianError>>;

pub struct EventLog {
    node: BenchNode,
    store: Store,
    hashes: Hashes,
}

/// Entry hash by record index: a log has no keys, entries are addressed by content.
type Hashes = Arc<RwLock<HashMap<u64, Hash>>>;

impl Target for EventLog {
    type Client = EventLogClient;
    const PERSISTENT: bool = true;
    const NOTES: &'static [&'static str] = &[
        "update and delete: the log is append-only, so both append an entry; the log grows",
        "insert: the whole log is re-serialised on every append, so its cost grows with the \
         log; compare only runs with equal --records and --ops",
        "scan: the most recent entries (`list` with `amount`), regardless of the start key",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let node = start_node(&options.dir).await?;
        let store = node.db.log("bench-log", None).await?;
        Ok(Self {
            node,
            store,
            hashes: Hashes::default(),
        })
    }

    async fn client(&self) -> Result<EventLogClient> {
        Ok(EventLogClient {
            store: self.store.clone(),
            hashes: self.hashes.clone(),
        })
    }

    async fn close(self) {
        drop(self.store);
        stop_node(self.node).await;
    }
}

pub struct EventLogClient {
    store: Store,
    hashes: Hashes,
}

impl EventLogClient {
    /// What `EventLogStore::add` does, except that `add` does not return the hash needed
    /// to read the entry back.
    async fn append(&self, value: Vec<u8>) -> Result<Hash> {
        let operation = Operation::new(None, "ADD".to_string(), Some(value));
        Ok(*self.store.add_operation(operation, None).await?.hash())
    }
}

impl Client for EventLogClient {
    type Value = Vec<u8>;

    fn value(&self, index: u64, version: u64, bytes: usize) -> Vec<u8> {
        payload::bytes(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: Vec<u8>) -> Result<()> {
        let hash = self.append(value).await?;
        self.hashes
            .write()
            .expect("hash map lock")
            .insert(index, hash);
        Ok(())
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        let hash = self
            .hashes
            .read()
            .expect("hash map lock")
            .get(&index)
            .copied();
        match hash {
            Some(hash) => {
                black_box(self.store.get(&hash).await?);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn update(&mut self, _: u64, value: Vec<u8>) -> Result<()> {
        self.append(value).await?;
        Ok(())
    }

    async fn scan(&mut self, _: u64, count: usize) -> Result<usize> {
        let options = StreamOptions {
            amount: Some(i32::try_from(count)?),
            ..Default::default()
        };
        Ok(black_box(self.store.list(Some(options)).await?).len())
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        self.append(payload::key(index).into_bytes()).await?;
        Ok(())
    }
}
