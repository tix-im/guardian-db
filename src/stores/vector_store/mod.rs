use crate::access_control::acl_simple::SimpleAccessController;
use crate::access_control::traits::AccessController;
use crate::address::Address;
use crate::data_store::Datastore;
use crate::events::EventBus;
use crate::events::EventEmitter;
use crate::guardian::error::{GuardianError, Result};
use crate::log::identity::Identity;
use crate::log::lamport_clock::LamportClock;
use crate::p2p::network::core::docs::WillowDocs;
use crate::stores::operation::Operation;
use crate::stores::payload_codec::{RecordCtx, SharedPayloadCodec, codec_or_identity};
use crate::traits::{
    NewStoreOptions, Store, StoreIndex, TracerWrapper, VectorStore, VectorStoreDelta,
};
use bytes::Bytes;
use iroh_docs::{AuthorId, Capability, api::Doc, store::Query};
use opentelemetry::trace::{TracerProvider, noop::NoopTracerProvider};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{Span, debug, info, instrument, warn};

pub mod index;

// Cache key used to persist the iroh-docs document's NamespaceId.
const NAMESPACE_CACHE_KEY: &[u8] = b"_iroh_docs_namespace_id";
// Cache key used to persist whether this replica holds the namespace write secret.
// Stored as a single byte: 1 = write-capable, 0 = read-only.
const WRITABLE_CACHE_KEY: &[u8] = b"_iroh_docs_writable";

// Capacity of the per-store delta broadcast channel. Lagging receivers drop the
// oldest deltas rather than blocking writers; consumers resync via `all()`.
const DELTA_CHANNEL_CAPACITY: usize = 1024;

/// StoreIndex implementation for the Vector Store.
///
/// Maintains a thread-safe in-memory index that mirrors the state of the
/// iroh-docs document. It is updated atomically after each put/delete
/// operation, serving as a synchronous cache for StoreIndex queries.
pub struct VectorIndex {
    /// Internal index that maps ids to (stored-form) record bytes.
    index: Arc<RwLock<HashMap<String, Vec<u8>>>>,
}

impl Default for VectorIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl VectorIndex {
    pub fn new() -> Self {
        Self {
            index: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Gets a value from the index.
    pub fn get_value(&self, key: &str) -> Option<Vec<u8>> {
        let guard = self.index.read();
        guard.get(key).cloned()
    }

    /// Gets all key-value pairs.
    pub fn get_all(&self) -> HashMap<String, Vec<u8>> {
        let guard = self.index.read();
        guard.clone()
    }

    /// Counts the number of entries.
    pub fn len(&self) -> usize {
        let guard = self.index.read();
        guard.len()
    }

    /// Checks whether the index is empty.
    pub fn is_empty(&self) -> bool {
        let guard = self.index.read();
        guard.is_empty()
    }

    /// Inserts a key-value pair into the index.
    pub fn insert(&self, key: String, value: Vec<u8>) {
        let mut guard = self.index.write();
        guard.insert(key, value);
    }

    /// Removes a key from the index.
    pub fn remove(&self, key: &str) {
        let mut guard = self.index.write();
        guard.remove(key);
    }

    /// Clears the entire index.
    pub fn clear_all(&self) {
        let mut guard = self.index.write();
        guard.clear();
    }
}

impl StoreIndex for VectorIndex {
    type Error = GuardianError;

    fn contains_key(&self, key: &str) -> std::result::Result<bool, Self::Error> {
        let guard = self.index.read();
        Ok(guard.contains_key(key))
    }

    fn get_bytes(&self, key: &str) -> std::result::Result<Option<Vec<u8>>, Self::Error> {
        let guard = self.index.read();
        Ok(guard.get(key).cloned())
    }

    fn keys(&self) -> std::result::Result<Vec<String>, Self::Error> {
        let guard = self.index.read();
        Ok(guard.keys().cloned().collect())
    }

    fn len(&self) -> std::result::Result<usize, Self::Error> {
        let guard = self.index.read();
        Ok(guard.len())
    }

    fn is_empty(&self) -> std::result::Result<bool, Self::Error> {
        let guard = self.index.read();
        Ok(guard.is_empty())
    }

    /// No-op for the iroh-docs-based implementation: the local index is updated
    /// directly after each put/delete, with no OpLog replay.
    fn update_index(
        &mut self,
        _log: &crate::log::Log,
        _entries: &[crate::log::entry::Entry],
    ) -> std::result::Result<(), Self::Error> {
        Ok(())
    }

    fn clear(&mut self) -> std::result::Result<(), Self::Error> {
        let mut guard = self.index.write();
        guard.clear();
        Ok(())
    }
}

/// Rebuilds the in-memory index from the current state of the iroh-docs document.
///
/// Shared between `sync_index_from_docs` (manual load/sync) and the reactive
/// live-sync task. When `delta_tx` is `Some`, the changed ids (relative to the
/// pre-refresh index) are broadcast as [`VectorStoreDelta`]s: ids that appeared
/// or whose stored bytes changed are `deleted: false`, ids that vanished are
/// `deleted: true`. The initial load / manual sync passes `None` so it emits no
/// deltas.
async fn refresh_vector_index(
    docs: &WillowDocs,
    doc: &Doc,
    client: &Arc<crate::p2p::network::client::IrohClient>,
    index: &Arc<VectorIndex>,
    delta_tx: Option<&broadcast::Sender<VectorStoreDelta>>,
) -> Result<usize> {
    let entries = docs
        .get_many(doc, Query::single_latest_per_key().build())
        .await?;

    // Snapshot the previous state so we can diff and emit deltas.
    let previous = if delta_tx.is_some() {
        index.get_all()
    } else {
        HashMap::new()
    };

    let mut rebuilt: HashMap<String, Vec<u8>> = HashMap::new();
    for entry in &entries {
        let key = String::from_utf8_lossy(entry.key()).to_string();

        // Entries with content_len == 0 are deletion markers.
        if entry.content_len() == 0 {
            continue;
        }

        // Read the content bytes via the blob store using the content_hash.
        let hash_str = entry.content_hash().to_hex();
        match client.cat_bytes(&hash_str).await {
            Ok(value) => {
                rebuilt.insert(key, value);
            }
            Err(e) => {
                warn!("Failed to read content for id from iroh-docs: {:?}", e);
            }
        }
    }

    let count = rebuilt.len();

    // Replace the index contents in one shot.
    index.clear_all();
    for (key, value) in &rebuilt {
        index.insert(key.clone(), value.clone());
    }

    // Diff and broadcast changed ids (only when a sender is provided).
    if let Some(tx) = delta_tx {
        for (key, value) in &rebuilt {
            let changed = match previous.get(key) {
                Some(old) => old != value,
                None => true,
            };
            if changed {
                let _ = tx.send(VectorStoreDelta {
                    key: key.clone(),
                    deleted: false,
                });
            }
        }
        for key in previous.keys() {
            if !rebuilt.contains_key(key) {
                let _ = tx.send(VectorStoreDelta {
                    key: key.clone(),
                    deleted: true,
                });
            }
        }
    }

    debug!(
        "Vector index synchronized from iroh-docs: {} entries",
        count
    );
    Ok(count)
}

/// Vector Store implementation for GuardianDB using iroh-docs (WillowDocs).
///
/// Mirrors [`crate::stores::kv_store::GuardianDBKeyValue`]: same iroh-docs
/// backend, same payload-codec value handling, and the same in-memory index
/// rebuild logic. It stores one opaque record (`Vec<u8>`) per id — the
/// application layer is responsible for (de)serializing vector records — and
/// additionally exposes a change-notification stream via a broadcast channel.
///
/// `store_type()` returns `"vector"`.
pub struct GuardianDBVectorStore {
    /// WillowDocs backend (iroh-docs).
    docs: WillowDocs,
    /// iroh-docs document handle for this vector namespace.
    doc_handle: Doc,
    /// AuthorId for write operations (mapped from the Identity).
    author_id: AuthorId,
    /// Access controller for permission validation.
    access_controller: Arc<dyn AccessController>,
    /// Event bus for reactive notifications.
    event_bus: Arc<EventBus>,
    /// Reference to the IrohClient (for reading blobs and Store trait compatibility).
    client: Arc<crate::p2p::network::client::IrohClient>,
    /// Cryptographic identity of the store.
    identity: Arc<Identity>,
    /// Store address (cached to resolve lifetime issues).
    cached_address: Arc<dyn Address + Send + Sync>,
    /// Database name.
    db_name: String,
    /// Local cache (sled) — used to persist the NamespaceId across reloads.
    cache: Arc<dyn Datastore>,
    /// Local in-memory index mirroring the iroh-docs state.
    index: Arc<VectorIndex>,
    /// Span for structured tracing.
    span: Span,
    /// Tracer for telemetry.
    tracer: Arc<TracerWrapper>,
    /// Event emission interface (for Store trait compatibility).
    emitter_interface: Arc<dyn crate::events::EmitterInterface + Send + Sync>,
    /// Empty log for compatibility with the Store trait (op_log()).
    empty_log: Arc<RwLock<crate::log::Log>>,
    /// Whether this replica may originate writes.
    writable: bool,
    /// Transforms record values on the way to and from iroh-docs.
    payload_codec: SharedPayloadCodec,
    /// Broadcasts a [`VectorStoreDelta`] on each local put/delete and on each id
    /// changed by a remote live-sync refresh.
    delta_tx: broadcast::Sender<VectorStoreDelta>,
}

#[async_trait::async_trait]
impl Store for GuardianDBVectorStore {
    type Error = GuardianError;

    #[allow(deprecated)]
    fn events(&self) -> &dyn crate::events::EmitterInterface {
        self.emitter_interface.as_ref()
    }

    async fn close(&self) -> Result<()> {
        debug!("Starting Vector store close operation (iroh-docs backend)");
        if let Err(e) = self.docs.close_doc(&self.doc_handle).await {
            warn!("Failed to close iroh-docs document: {:?}", e);
        }
        debug!("Vector store close completed");
        Ok(())
    }

    fn address(&self) -> &dyn Address {
        self.cached_address.as_ref()
    }

    fn index(&self) -> Box<dyn StoreIndex<Error = GuardianError> + Send + Sync> {
        Box::new(VectorIndex {
            index: self.index.index.clone(),
        })
    }

    fn store_type(&self) -> &str {
        "vector"
    }

    fn cache(&self) -> Arc<dyn Datastore> {
        self.cache.clone()
    }

    async fn drop(&self) -> Result<()> {
        debug!("Starting Vector store drop operation (iroh-docs backend)");
        self.index.clear_all();

        let namespace_id = self.doc_handle.id();
        if let Err(e) = self.docs.drop_doc(namespace_id).await {
            warn!("Failed to drop iroh-docs document: {:?}", e);
        }

        if let Err(e) = self.cache.delete(NAMESPACE_CACHE_KEY).await {
            warn!("Failed to remove namespace from cache: {:?}", e);
        }

        debug!("Vector store drop completed");
        Ok(())
    }

    async fn load(&self, _amount: usize) -> Result<()> {
        self.sync_index_from_docs().await?;
        Ok(())
    }

    async fn sync(&self, _heads: Vec<crate::log::entry::Entry>) -> Result<()> {
        self.sync_index_from_docs().await?;
        Ok(())
    }

    async fn load_more_from(&self, _amount: u64, _entries: Vec<crate::log::entry::Entry>) {}

    async fn load_from_snapshot(&self) -> Result<()> {
        self.sync_index_from_docs().await?;
        Ok(())
    }

    fn op_log(&self) -> Arc<RwLock<crate::log::Log>> {
        self.empty_log.clone()
    }

    fn client(&self) -> Arc<crate::p2p::network::client::IrohClient> {
        self.client.clone()
    }

    fn db_name(&self) -> &str {
        &self.db_name
    }

    fn identity(&self) -> &Identity {
        &self.identity
    }

    fn access_controller(&self) -> &dyn crate::access_control::traits::AccessController {
        self.access_controller.as_ref()
    }

    /// Translates an Operation into iroh-docs operations (set_bytes/del).
    /// Returns a synthetic Entry for compatibility with the Store trait.
    async fn add_operation(
        &self,
        op: Operation,
        _on_progress_callback: Option<tokio::sync::mpsc::Sender<crate::log::entry::Entry>>,
    ) -> Result<crate::log::entry::Entry> {
        self.ensure_writable()?;

        let key = op.key().cloned().unwrap_or_default();

        match op.op() {
            "PUT" => {
                let stored = self.encode_value(&key, op.value().to_vec())?;
                self.docs
                    .set_bytes(
                        &self.doc_handle,
                        self.author_id,
                        Bytes::from(key.clone().into_bytes()),
                        Bytes::from(stored.clone()),
                    )
                    .await?;

                self.index.insert(key.clone(), stored);
                self.emit_delta(&key, false);
            }
            "DEL" => {
                self.docs
                    .del(
                        &self.doc_handle,
                        self.author_id,
                        Bytes::from(key.clone().into_bytes()),
                    )
                    .await?;

                self.index.remove(&key);
                self.emit_delta(&key, true);
            }
            other => {
                return Err(GuardianError::Store(format!(
                    "Unknown operation: {}",
                    other
                )));
            }
        }

        let payload = crate::guardian::serializer::serialize(&op).unwrap_or_default();
        let clock = LamportClock::new(self.identity.pub_key());
        let entry_arc = crate::log::entry::Entry::create(
            &self.client,
            (*self.identity).clone(),
            "",
            &payload,
            &[],
            Some(clock),
        );
        let entry = (*entry_arc).clone();

        Ok(entry)
    }

    fn span(&self) -> Arc<tracing::Span> {
        Arc::new(self.span.clone())
    }

    fn tracer(&self) -> Arc<TracerWrapper> {
        self.tracer.clone()
    }

    fn event_bus(&self) -> Arc<EventBus> {
        self.event_bus.clone()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl GuardianDBVectorStore {
    /// Returns a reference to the tracing span used for instrumentation.
    pub fn span(&self) -> &Span {
        &self.span
    }

    /// Returns the NamespaceId of the underlying iroh-docs document.
    pub fn namespace_id(&self) -> iroh_docs::NamespaceId {
        self.doc_handle.id()
    }

    /// Returns the AuthorId used for write operations.
    pub fn author_id(&self) -> AuthorId {
        self.author_id
    }
}

// `VectorStore` trait implementation for `GuardianDBVectorStore`.
#[async_trait::async_trait]
impl VectorStore for GuardianDBVectorStore {
    fn all(&self) -> HashMap<String, Vec<u8>> {
        self.decode_map(self.index.get_all())
    }

    async fn put(&self, key: &str, value: Vec<u8>) -> Result<Operation> {
        self.put_impl(key, value).await
    }

    async fn delete(&self, key: &str) -> Result<Operation> {
        self.delete_impl(key).await
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.get_impl(key).await
    }

    fn keys(&self) -> Vec<String> {
        GuardianDBVectorStore::keys(self)
    }

    fn subscribe(&self) -> broadcast::Receiver<VectorStoreDelta> {
        self.delta_tx.subscribe()
    }
}

impl GuardianDBVectorStore {
    /// Generates both the read-only and read-write `DocTicket`s for this store's namespace.
    pub async fn share_tickets(&self) -> Result<(String, String)> {
        let read_ticket = self.docs.share_doc(&self.doc_handle, false).await?;
        let write_ticket = self.docs.share_doc(&self.doc_handle, true).await?;
        Ok((read_ticket.to_string(), write_ticket.to_string()))
    }

    /// Generates a write-capable `DocTicket` for this store's iroh-docs namespace.
    pub async fn share_ticket(&self) -> Result<String> {
        let ticket = self.docs.share_doc(&self.doc_handle, true).await?;
        Ok(ticket.to_string())
    }

    /// Returns whether this replica may originate writes.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Returns a new receiver for the change-notification stream.
    pub fn subscribe(&self) -> broadcast::Receiver<VectorStoreDelta> {
        self.delta_tx.subscribe()
    }

    fn emit_delta(&self, key: &str, deleted: bool) {
        let _ = self.delta_tx.send(VectorStoreDelta {
            key: key.to_string(),
            deleted,
        });
    }

    fn ensure_writable(&self) -> Result<()> {
        if self.writable {
            Ok(())
        } else {
            Err(GuardianError::Store(
                "store is read-only: this replica cannot originate writes".to_string(),
            ))
        }
    }

    async fn persist_writable(cache: &dyn Datastore, writable: bool) {
        if let Err(e) = cache.put(WRITABLE_CACHE_KEY, &[writable as u8]).await {
            warn!("Failed to persist writability flag: {:?}", e);
        }
    }

    async fn load_writable(cache: &dyn Datastore) -> bool {
        match cache.get(WRITABLE_CACHE_KEY).await {
            Ok(Some(bytes)) if !bytes.is_empty() => bytes[0] != 0,
            _ => true,
        }
    }

    /// Encodes an application payload into the bytes to store for `key`.
    fn encode_value(&self, key: &str, plaintext: Vec<u8>) -> Result<Vec<u8>> {
        let address = self.cached_address.to_string();
        let ctx = RecordCtx::new(&address, key);
        self.payload_codec.encode(&ctx, &plaintext)
    }

    /// Decodes stored bytes back into an application payload for `key`.
    fn decode_value(&self, key: &str, stored: Vec<u8>) -> Result<Vec<u8>> {
        let address = self.cached_address.to_string();
        let ctx = RecordCtx::new(&address, key);
        self.payload_codec.decode(&ctx, &stored)
    }

    /// Decodes every entry of a stored map, dropping the ones this node cannot read.
    fn decode_map(&self, stored: HashMap<String, Vec<u8>>) -> HashMap<String, Vec<u8>> {
        let address = self.cached_address.to_string();
        let mut out = HashMap::with_capacity(stored.len());
        let mut undecodable = 0usize;
        for (key, value) in stored {
            let ctx = RecordCtx::new(&address, &key);
            match self.payload_codec.decode(&ctx, &value) {
                Ok(plaintext) => {
                    out.insert(key, plaintext);
                }
                Err(_) => undecodable += 1,
            }
        }
        if undecodable > 0 {
            warn!(
                codec = self.payload_codec.codec_id(),
                skipped = undecodable,
                "Skipped records that could not be decoded with the configured payload codec"
            );
        }
        out
    }

    /// Returns the number of records in the store (including undecodable ones).
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Checks whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Checks whether an id exists in the store.
    pub fn contains_key(&self, key: &str) -> bool {
        self.index.get_value(key).is_some()
    }

    /// Returns all ids in the store (never decoded).
    pub fn keys(&self) -> Vec<String> {
        self.index.get_all().keys().cloned().collect()
    }

    /// Returns all records in the store, decoded.
    pub fn all(&self) -> HashMap<String, Vec<u8>> {
        self.decode_map(self.index.get_all())
    }

    /// Synchronizes the local index with the current state of the iroh-docs document.
    /// Emits no deltas (used on init and manual load/sync).
    pub async fn sync_index_from_docs(&self) -> Result<usize> {
        refresh_vector_index(
            &self.docs,
            &self.doc_handle,
            &self.client,
            &self.index,
            None,
        )
        .await
    }

    /// Keeps the in-memory index synchronized with the iroh-docs namespace as
    /// REMOTE entries arrive via Willow sync, emitting a [`VectorStoreDelta`]
    /// for each id that changes.
    fn spawn_live_index_sync(&self) {
        let docs = self.docs.clone();
        let doc = self.doc_handle.clone();
        let client = self.client.clone();
        let index = self.index.clone();
        let delta_tx = self.delta_tx.clone();

        tokio::spawn(async move {
            let mut stream = match doc.subscribe().await {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        "Failed to subscribe to iroh-docs doc events (vector): {:?}",
                        e
                    );
                    return;
                }
            };

            use futures::StreamExt;
            use iroh_docs::engine::LiveEvent;
            while let Some(event) = stream.next().await {
                let is_remote = matches!(
                    event,
                    Ok(LiveEvent::InsertRemote { .. })
                        | Ok(LiveEvent::ContentReady { .. })
                        | Ok(LiveEvent::PendingContentReady)
                        | Ok(LiveEvent::SyncFinished(_))
                );
                if is_remote
                    && let Err(e) =
                        refresh_vector_index(&docs, &doc, &client, &index, Some(&delta_tx)).await
                {
                    warn!("Failed to update vector index via live sync: {:?}", e);
                }
            }
            debug!("Live index sync terminated for vector store");
        });
    }

    /// Adds or updates a record for a specific id.
    #[instrument(level = "debug", skip(self, value))]
    pub async fn put_impl(&self, key: &str, value: Vec<u8>) -> Result<Operation> {
        self.ensure_writable()?;

        if key.is_empty() {
            return Err(GuardianError::Store("The key cannot be empty".to_string()));
        }

        if value.is_empty() {
            return Err(GuardianError::Store(
                "The value cannot be empty".to_string(),
            ));
        }

        let stored = self.encode_value(key, value.clone())?;

        self.docs
            .set_bytes(
                &self.doc_handle,
                self.author_id,
                Bytes::from(key.as_bytes().to_vec()),
                Bytes::from(stored.clone()),
            )
            .await
            .map_err(|e| {
                GuardianError::Store(format!("Error writing id '{}' to iroh-docs: {}", key, e))
            })?;

        self.index.insert(key.to_string(), stored);
        self.emit_delta(key, false);

        debug!("PUT id='{}' ({} bytes) via iroh-docs", key, value.len());

        Ok(Operation::new(
            Some(key.to_string()),
            "PUT".to_string(),
            Some(value),
        ))
    }

    /// Removes the record associated with a specific id.
    #[instrument(level = "debug", skip(self))]
    pub async fn delete_impl(&self, key: &str) -> Result<Operation> {
        self.ensure_writable()?;

        if key.is_empty() {
            return Err(GuardianError::Store("The key cannot be empty".to_string()));
        }

        if !self.contains_key(key) {
            return Err(GuardianError::Store(format!("Key '{}' not found", key)));
        }

        let deleted = self
            .docs
            .del(
                &self.doc_handle,
                self.author_id,
                Bytes::from(key.as_bytes().to_vec()),
            )
            .await
            .map_err(|e| {
                GuardianError::Store(format!("Error deleting id '{}' in iroh-docs: {}", key, e))
            })?;

        self.index.remove(key);
        self.emit_delta(key, true);

        debug!(
            "DEL id='{}' ({} entries removed) via iroh-docs",
            key, deleted
        );

        Ok(Operation::new(
            Some(key.to_string()),
            "DEL".to_string(),
            None,
        ))
    }

    /// Gets the record associated with a specific id, decoded.
    #[instrument(level = "debug", skip(self))]
    pub async fn get_impl(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if key.is_empty() {
            return Err(GuardianError::Store("The key cannot be empty".to_string()));
        }

        match self.index.get_value(key) {
            Some(stored) => self.decode_value(key, stored).map(Some),
            None => Ok(None),
        }
    }

    pub fn get_type(&self) -> &'static str {
        "vector"
    }

    /// Creates a new GuardianDBVectorStore instance using iroh-docs as the backend.
    #[instrument(level = "debug", skip(client, identity, addr, options))]
    pub async fn new(
        client: Arc<crate::p2p::network::client::IrohClient>,
        identity: Arc<Identity>,
        addr: Arc<dyn Address + Send + Sync>,
        options: Option<NewStoreOptions>,
    ) -> Result<Self> {
        let opts = options.unwrap_or_default();

        // --- 1. Initialize iroh-docs ---
        if !client.has_docs_client().await {
            client.init_docs().await.map_err(|e| {
                GuardianError::Store(format!("Failed to initialize iroh-docs: {}", e))
            })?;
        }

        let mut docs = client.docs_client().await.ok_or_else(|| {
            GuardianError::Store("iroh-docs not available after initialization".to_string())
        })?;

        // --- 2. Get the AuthorId ---
        let author_id = docs.get_or_init_author().await.map_err(|e| {
            GuardianError::Store(format!("Failed to initialize iroh-docs author: {}", e))
        })?;

        // --- 3. Configure the components ---
        let db_name = addr.get_path().to_string();
        let span = tracing::info_span!("vector_store", address = %addr.to_string());

        let event_bus = opts.event_bus.unwrap_or_default();
        let event_bus = Arc::new(event_bus);

        let access_controller = opts.access_controller.unwrap_or_else(|| {
            let mut default_access = HashMap::new();
            default_access.insert("write".to_string(), vec!["*".to_string()]);
            Arc::new(SimpleAccessController::new(Some(default_access))) as Arc<dyn AccessController>
        });
        let access_controller_for_registry = access_controller.clone();

        let tracer = opts.tracer.unwrap_or_else(|| {
            Arc::new(TracerWrapper::Noop(
                NoopTracerProvider::new().tracer("berty.guardian-db"),
            ))
        });

        let cache: Arc<dyn Datastore> = if let Some(cache) = opts.cache {
            cache
        } else {
            let cache_dir = if opts.directory.is_empty() {
                format!("./GuardianDB/{}/cache", addr)
            } else {
                format!("{}/cache", opts.directory)
            };
            Self::create_cache(addr.as_ref(), &cache_dir)?
        };

        let emitter_interface: Arc<dyn crate::events::EmitterInterface + Send + Sync> =
            Arc::new(EventEmitter::new());

        // --- 4. Create, open or import the iroh-docs document ---
        let store_key = addr
            .to_string()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string();

        let requested_read_only = opts.read_only.unwrap_or(false);

        let resolved_ticket: Option<String> = match opts.doc_ticket.clone() {
            Some(t) => Some(t),
            None => client.backend().resolve_shared_ticket(&store_key).await,
        };

        let (doc_handle, doc_is_writable) = if let Some(ticket_str) = resolved_ticket.as_ref() {
            let ticket = ticket_str
                .parse::<iroh_docs::DocTicket>()
                .map_err(|e| GuardianError::Store(format!("Invalid DocTicket: {}", e)))?;
            let ticket_writable = matches!(ticket.capability, Capability::Write(_));
            let doc = docs.import_doc(ticket).await?;
            let ns_id = doc.id();
            cache
                .put(NAMESPACE_CACHE_KEY, ns_id.as_bytes())
                .await
                .map_err(|e| {
                    GuardianError::Store(format!("Failed to persist imported NamespaceId: {}", e))
                })?;
            Self::persist_writable(cache.as_ref(), ticket_writable).await;
            info!(
                writable = ticket_writable,
                "Imported shared iroh-docs document via ticket: {:?}", ns_id
            );
            (doc, ticket_writable)
        } else {
            match cache.get(NAMESPACE_CACHE_KEY).await {
                Ok(Some(namespace_bytes)) if namespace_bytes.len() == 32 => {
                    let mut ns_bytes = [0u8; 32];
                    ns_bytes.copy_from_slice(&namespace_bytes);
                    let namespace_id = iroh_docs::NamespaceId::from(ns_bytes);

                    match docs.open_doc(namespace_id).await? {
                        Some(doc) => {
                            let writable = Self::load_writable(cache.as_ref()).await;
                            info!(
                                writable,
                                "Reopened existing iroh-docs document: {:?}", namespace_id
                            );
                            (doc, writable)
                        }
                        None if requested_read_only => {
                            return Err(GuardianError::Store(format!(
                                "Read-only store '{}' cannot create a namespace and the cached \
                                 namespace {:?} was not found; no ticket available to import",
                                store_key, namespace_id
                            )));
                        }
                        None => {
                            warn!(
                                "Cached namespace {:?} not found, creating new document",
                                namespace_id
                            );
                            let doc = docs.create_doc().await?;
                            let ns_id = doc.id();
                            cache
                                .put(NAMESPACE_CACHE_KEY, ns_id.as_bytes())
                                .await
                                .map_err(|e| {
                                    GuardianError::Store(format!(
                                        "Failed to persist NamespaceId: {}",
                                        e
                                    ))
                                })?;
                            Self::persist_writable(cache.as_ref(), true).await;
                            info!("Created new iroh-docs document: {:?}", ns_id);
                            (doc, true)
                        }
                    }
                }
                _ if requested_read_only => {
                    return Err(GuardianError::Store(format!(
                        "Read-only store '{}' cannot create a namespace and none was available \
                         to import (no ticket, no cached namespace)",
                        store_key
                    )));
                }
                _ => {
                    let doc = docs.create_doc().await?;
                    let ns_id = doc.id();
                    cache
                        .put(NAMESPACE_CACHE_KEY, ns_id.as_bytes())
                        .await
                        .map_err(|e| {
                            GuardianError::Store(format!("Failed to persist NamespaceId: {}", e))
                        })?;
                    Self::persist_writable(cache.as_ref(), true).await;
                    info!("Created new iroh-docs document: {:?}", ns_id);
                    (doc, true)
                }
            }
        };

        let writable = doc_is_writable && !requested_read_only;

        // --- 5. Create an empty Log for compatibility with the Store trait ---
        let empty_log = {
            use crate::log::{AdHocAccess, Log, LogOptions};
            let log_opts = LogOptions {
                id: Some(&db_name),
                access: AdHocAccess,
                entries: &[],
                heads: &[],
                clock: None,
                sort_fn: None,
            };
            Arc::new(RwLock::new(Log::new(
                client.clone(),
                (*identity).clone(),
                log_opts,
            )))
        };

        // --- 6. Create the instance and synchronize the index ---
        let index = Arc::new(VectorIndex::new());
        let cached_address = addr.clone();
        let (delta_tx, _) = broadcast::channel(DELTA_CHANNEL_CAPACITY);

        let store = GuardianDBVectorStore {
            docs,
            doc_handle,
            author_id,
            access_controller,
            event_bus,
            client,
            identity,
            cached_address,
            db_name,
            cache,
            index,
            span,
            tracer,
            emitter_interface,
            empty_log,
            writable,
            payload_codec: codec_or_identity(opts.payload_codec),
            delta_tx,
        };

        match store.sync_index_from_docs().await {
            Ok(count) => {
                if count > 0 {
                    info!(
                        "Vector store initialized with {} entries from iroh-docs",
                        count
                    );
                }
            }
            Err(e) => {
                warn!(
                    "Failed to sync index on initialization: {:?}. Store will start empty.",
                    e
                );
            }
        }

        store.spawn_live_index_sync();

        match store.share_tickets().await {
            Ok((read_ticket, write_ticket)) => {
                store
                    .client
                    .backend()
                    .register_ticket_provider(
                        store_key,
                        read_ticket,
                        write_ticket,
                        access_controller_for_registry,
                    )
                    .await;
            }
            Err(e) => {
                warn!(
                    "Failed to generate share tickets, store not registered for exchange: {:?}",
                    e
                );
            }
        }

        info!(
            "GuardianDBVectorStore initialized with iroh-docs backend (namespace={:?}, author={:?})",
            store.doc_handle.id(),
            store.author_id
        );

        Ok(store)
    }

    /// Creates a sled-based cache to persist the NamespaceId.
    fn create_cache(address: &dyn Address, cache_dir: &str) -> Result<Arc<dyn Datastore>> {
        use crate::cache::level_down::LevelDownCache;
        use crate::cache::{Cache, CacheMode, Options};

        let cache_options = Options {
            span: None,
            max_cache_size: Some(100 * 1024 * 1024),
            cache_mode: CacheMode::Auto,
        };

        let cache_manager = LevelDownCache::new(Some(&cache_options));
        let address_string = address.to_string();
        let parsed_address = crate::address::parse(&address_string)
            .map_err(|e| GuardianError::Store(format!("Failed to parse address: {}", e)))?;

        let boxed_datastore = cache_manager
            .load(cache_dir, &parsed_address)
            .map_err(|e| GuardianError::Store(format!("Failed to create cache: {}", e)))?;

        struct DatastoreWrapper {
            inner: Box<dyn Datastore + Send + Sync>,
        }

        #[async_trait::async_trait]
        impl Datastore for DatastoreWrapper {
            async fn get(&self, key: &[u8]) -> crate::guardian::error::Result<Option<Vec<u8>>> {
                self.inner.get(key).await
            }
            async fn put(&self, key: &[u8], value: &[u8]) -> crate::guardian::error::Result<()> {
                self.inner.put(key, value).await
            }
            async fn has(&self, key: &[u8]) -> crate::guardian::error::Result<bool> {
                self.inner.has(key).await
            }
            async fn delete(&self, key: &[u8]) -> crate::guardian::error::Result<()> {
                self.inner.delete(key).await
            }
            async fn query(
                &self,
                query: &crate::data_store::Query,
            ) -> crate::guardian::error::Result<crate::data_store::Results> {
                self.inner.query(query).await
            }
            async fn list_keys(
                &self,
                prefix: &[u8],
            ) -> crate::guardian::error::Result<Vec<crate::data_store::Key>> {
                self.inner.list_keys(prefix).await
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        Ok(Arc::new(DatastoreWrapper {
            inner: boxed_datastore,
        }))
    }
}
