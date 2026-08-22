use std::collections::HashMap;
use std::sync::Arc;

use crate::address::Address;
use crate::data_store::Datastore;
use crate::events::EventBus;
use crate::guardian::error::{GuardianError, Result};
use crate::log::identity::Identity;
use crate::p2p::network::client::IrohClient;
use crate::stores::base_store::BaseStore;
use crate::stores::graph_store::index::new_graph_index;
use crate::stores::operation::{self, Operation};
use crate::traits::{self, GraphStore, Store};
use tracing::{Span, instrument};

pub mod index;

const NODE_PREFIX: &str = "node:";
const EDGE_PREFIX: &str = "edge:";

/// `GraphStore` trait implementation for `GuardianDBGraphStore`.
#[async_trait::async_trait]
impl GraphStore for GuardianDBGraphStore {
    async fn put_node(
        &self,
        id: &str,
        value: Vec<u8>,
    ) -> std::result::Result<Operation, Self::Error> {
        GuardianDBGraphStore::put_node(self, id, value).await
    }

    async fn delete_node(&self, id: &str) -> std::result::Result<Operation, Self::Error> {
        GuardianDBGraphStore::delete_node(self, id).await
    }

    async fn get_node(&self, id: &str) -> std::result::Result<Option<Vec<u8>>, Self::Error> {
        GuardianDBGraphStore::get_node(self, id)
    }

    fn all_nodes(&self) -> HashMap<String, Vec<u8>> {
        GuardianDBGraphStore::all_nodes(self)
    }

    async fn put_edge(
        &self,
        id: &str,
        value: Vec<u8>,
    ) -> std::result::Result<Operation, Self::Error> {
        GuardianDBGraphStore::put_edge(self, id, value).await
    }

    async fn delete_edge(&self, id: &str) -> std::result::Result<Operation, Self::Error> {
        GuardianDBGraphStore::delete_edge(self, id).await
    }

    async fn get_edge(&self, id: &str) -> std::result::Result<Option<Vec<u8>>, Self::Error> {
        GuardianDBGraphStore::get_edge(self, id)
    }

    fn all_edges(&self) -> HashMap<String, Vec<u8>> {
        GuardianDBGraphStore::all_edges(self)
    }
}

#[derive(Clone)]
pub struct GuardianDBGraphStore {
    basestore: Arc<BaseStore>,
    span: Span,
}

// Store trait implementation (which is inherited by GraphStore).
#[async_trait::async_trait]
impl Store for GuardianDBGraphStore {
    type Error = GuardianError;

    #[allow(deprecated)]
    fn events(&self) -> &dyn crate::events::EmitterInterface {
        self.basestore.events()
    }

    async fn close(&self) -> std::result::Result<(), Self::Error> {
        self.basestore.close().await
    }

    fn address(&self) -> &dyn crate::address::Address {
        Store::address(self.basestore.as_ref())
    }

    fn index(&self) -> Box<dyn crate::traits::StoreIndex<Error = GuardianError> + Send + Sync> {
        self.basestore.index()
    }

    fn store_type(&self) -> &str {
        "graph"
    }

    fn cache(&self) -> Arc<dyn Datastore> {
        self.basestore.cache()
    }

    async fn drop(&self) -> std::result::Result<(), Self::Error> {
        Ok(())
    }

    async fn load(&self, amount: usize) -> std::result::Result<(), Self::Error> {
        self.basestore.load(Some(amount as isize)).await
    }

    async fn sync(
        &self,
        heads: Vec<crate::log::entry::Entry>,
    ) -> std::result::Result<(), Self::Error> {
        self.basestore.sync(heads).await
    }

    async fn load_more_from(&self, _amount: u64, entries: Vec<crate::log::entry::Entry>) {
        let _ = self.basestore.load_more_from(entries);
    }

    async fn load_from_snapshot(&self) -> std::result::Result<(), Self::Error> {
        self.basestore.load_from_snapshot().await
    }

    fn op_log(&self) -> Arc<parking_lot::RwLock<crate::log::Log>> {
        self.basestore.op_log()
    }

    fn client(&self) -> Arc<crate::p2p::network::client::IrohClient> {
        self.basestore.client()
    }

    fn db_name(&self) -> &str {
        self.basestore.db_name()
    }

    fn identity(&self) -> &Identity {
        self.basestore.identity()
    }

    fn access_controller(&self) -> &dyn crate::access_control::traits::AccessController {
        self.basestore.access_controller()
    }

    async fn add_operation(
        &self,
        op: Operation,
        on_progress_callback: Option<tokio::sync::mpsc::Sender<crate::log::entry::Entry>>,
    ) -> std::result::Result<crate::log::entry::Entry, Self::Error> {
        self.basestore.add_operation(op, on_progress_callback).await
    }

    fn span(&self) -> Arc<tracing::Span> {
        Arc::new(self.span.clone())
    }

    fn tracer(&self) -> Arc<crate::traits::TracerWrapper> {
        self.basestore.tracer()
    }

    fn event_bus(&self) -> Arc<EventBus> {
        self.basestore.event_bus()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl GuardianDBGraphStore {
    /// Getter to access the internal BaseStore.
    pub fn basestore(&self) -> &BaseStore {
        &self.basestore
    }

    /// Returns a reference to the tracing span used for instrumentation.
    pub fn span(&self) -> &Span {
        &self.span
    }

    /// Instantiates a new GraphStore, adapted to use the native Iroh client.
    #[instrument(level = "debug", skip(iroh_client, identity, addr, options))]
    pub async fn new(
        iroh_client: Arc<IrohClient>,
        identity: Arc<Identity>,
        addr: Arc<dyn Address + Send + Sync>,
        mut options: traits::NewStoreOptions,
    ) -> Result<Self> {
        if addr.to_string().is_empty() {
            return Err(GuardianError::Store(
                "Invalid address provided, cannot create GraphStore".to_string(),
            ));
        }

        // CRITICAL: Configure the index BEFORE creating the BaseStore.
        options.index = Some(Box::new(new_graph_index));

        let basestore = BaseStore::new(iroh_client, identity, addr.clone(), Some(options))
            .await
            .map_err(|e| {
                GuardianError::Store(format!(
                    "Failed to initialize base store for GraphStore: {}",
                    e
                ))
            })?;

        let span = tracing::info_span!("graph_store", address = %addr.to_string());

        Ok(GuardianDBGraphStore { basestore, span })
    }

    #[instrument(level = "debug", skip(self, value))]
    pub async fn put_node(&self, id: &str, value: Vec<u8>) -> Result<Operation> {
        let op = Operation::new(
            Some(format!("{NODE_PREFIX}{id}")),
            "PUT_NODE".to_string(),
            Some(value),
        );
        self.commit(op).await
    }

    #[instrument(level = "debug", skip(self))]
    pub async fn delete_node(&self, id: &str) -> Result<Operation> {
        let op = Operation::new(
            Some(format!("{NODE_PREFIX}{id}")),
            "DEL_NODE".to_string(),
            None,
        );
        self.commit(op).await
    }

    #[instrument(level = "debug", skip(self))]
    pub fn get_node(&self, id: &str) -> Result<Option<Vec<u8>>> {
        self.get_by_key(&format!("{NODE_PREFIX}{id}"))
    }

    #[instrument(level = "debug", skip(self))]
    pub fn all_nodes(&self) -> HashMap<String, Vec<u8>> {
        self.basestore
            .with_index(|index| index.entries_with_prefix(NODE_PREFIX))
            .flatten()
            .unwrap_or_default()
    }

    #[instrument(level = "debug", skip(self, value))]
    pub async fn put_edge(&self, id: &str, value: Vec<u8>) -> Result<Operation> {
        let op = Operation::new(
            Some(format!("{EDGE_PREFIX}{id}")),
            "PUT_EDGE".to_string(),
            Some(value),
        );
        self.commit(op).await
    }

    #[instrument(level = "debug", skip(self))]
    pub async fn delete_edge(&self, id: &str) -> Result<Operation> {
        let op = Operation::new(
            Some(format!("{EDGE_PREFIX}{id}")),
            "DEL_EDGE".to_string(),
            None,
        );
        self.commit(op).await
    }

    #[instrument(level = "debug", skip(self))]
    pub fn get_edge(&self, id: &str) -> Result<Option<Vec<u8>>> {
        self.get_by_key(&format!("{EDGE_PREFIX}{id}"))
    }

    #[instrument(level = "debug", skip(self))]
    pub fn all_edges(&self) -> HashMap<String, Vec<u8>> {
        self.basestore
            .with_index(|index| index.entries_with_prefix(EDGE_PREFIX))
            .flatten()
            .unwrap_or_default()
    }

    async fn commit(&self, op: Operation) -> Result<Operation> {
        let entry = self
            .add_operation(op, None)
            .await
            .map_err(|e| GuardianError::Store(format!("Failed to add operation to log: {}", e)))?;
        operation::parse_operation(entry).map_err(|e| {
            GuardianError::Store(format!("Failed to parse newly created entry: {}", e))
        })
    }

    fn get_by_key(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let indexed = self
            .basestore
            .with_index(|index| index.get_bytes(key).unwrap_or(None));
        Ok(indexed.flatten())
    }
}
