use crate::access_control::manifest::{CreateAccessControllerOptions, ManifestParams};
use crate::access_control::{
    acl_simple::SimpleAccessController, traits::AccessController,
    traits::Option as AccessControllerOption,
};
use crate::guardian::error::{GuardianError, Result};
use crate::stores::kv_store::GuardianDBKeyValue;
use crate::stores::operation::Operation;
use crate::traits::{BaseGuardianDB, KeyValueStore, Store};
use iroh_blobs::Hash;
use std::sync::Arc;
use tracing::{debug, error, info, instrument, warn};

pub mod acl_guardian;
pub mod acl_iroh;
pub mod acl_simple;
pub mod manifest;
pub mod traits;

/// Creates a new access controller and returns the Hash of its manifest.
///
/// # Arguments
/// * `db` - The BaseGuardianDB instance
/// * `controller_type` - The controller type ("simple", "guardian", "iroh")
/// * `params` - The controller's configuration parameters
/// * `options` - Additional options for creation
///
/// # Returns
/// * `Ok(Hash)` - Hash of the created manifest
/// * `Err(GuardianError)` - Error during creation
#[instrument(skip(db, params, _options), fields(controller_type = %controller_type))]
pub async fn create(
    db: Arc<dyn BaseGuardianDB<Error = GuardianError>>,
    controller_type: &str,
    params: CreateAccessControllerOptions,
    _options: AccessControllerOption,
) -> Result<Hash> {
    info!(target: "access_control_utils", controller_type = %controller_type, "Creating access controller");

    // Validate the controller type.
    let controller_type_normalized = controller_type.to_lowercase();
    match controller_type_normalized.as_str() {
        "simple" | "guardian" | "iroh" => {}
        _ => {
            warn!(target: "access_control_utils", controller_type = %controller_type, "Unknown access controller type");
            return Err(GuardianError::Store(format!(
                "Unknown access controller type: {}",
                controller_type
            )));
        }
    }

    // Create the controller based on its type.
    let controller = create_controller(
        &controller_type_normalized,
        params.clone(),
        Some(db.client().as_ref()),
        Some(db.clone()),
    )
    .await?;

    // Save the controller and obtain the manifest.
    let _manifest_params = controller.save().await?;

    // Ensure the address ends with "/_access".
    let access_address = ensure_address(&controller_type_normalized);

    debug!(target: "access_control_utils",
        controller_type = %controller_type,
        address = %access_address,
        "Access controller created successfully"
    );
    let client = db.client();

    // Create the manifest.
    let manifest_hash = crate::access_control::manifest::create(
        client,
        controller_type_normalized,
        &params,
    )
    .await
    .map_err(|e| {
        error!(target: "access_control_utils", error = %e, "Failed to create manifest in iroh");
        GuardianError::Store(format!(
            "Failed to create access controller manifest: {}",
            e
        ))
    })?;

    info!(target: "access_control_utils",
        hash = %hex::encode(manifest_hash.as_bytes()),
        controller_type = %controller_type,
        address = %access_address,
        "Access controller manifest created in iroh"
    );

    Ok(manifest_hash)
}

/// Resolves an access controller using its manifest address.
///
/// # Arguments
/// * `db` - The BaseGuardianDB instance
/// * `manifest_address` - The controller's manifest address
/// * `params` - Configuration parameters
/// * `options` - Additional options for resolution
///
/// # Returns
/// * `Ok(Arc<dyn AccessController>)` - The resolved access controller
/// * `Err(GuardianError)` - Error during resolution
#[instrument(skip(db, params, _options), fields(manifest_address = %manifest_address))]
pub async fn resolve(
    db: Arc<dyn BaseGuardianDB<Error = GuardianError>>,
    manifest_address: &str,
    params: &CreateAccessControllerOptions,
    _options: AccessControllerOption,
) -> Result<Arc<dyn AccessController>> {
    info!(target: "access_control_utils", manifest_address = %manifest_address, "Resolving access controller");

    // Ensure the address ends with "/_access".
    let access_address = ensure_address(manifest_address);

    // Validate the address.
    if access_address.is_empty() {
        return Err(GuardianError::Store(
            "Manifest address cannot be empty".to_string(),
        ));
    }

    debug!(target: "access_control_utils", address = %access_address, "Loading access controller manifest");

    // Get the client used to load the manifest.
    let client = db.client();

    // Try to load the manifest via the client.
    let manifest_result =
        crate::access_control::manifest::resolve(client, &access_address, params).await;

    let controller_type = match manifest_result {
        Ok(manifest) => {
            debug!(target: "access_control_utils",
                controller_type = %manifest.get_type,
                address = %access_address,
                "Loaded controller type from manifest"
            );
            manifest.get_type
        }
        Err(e) => {
            warn!(target: "access_control_utils",
                error = %e,
                address = %access_address,
                "Failed to load manifest, falling back to inference"
            );
            // Fallback: infer the type as before if loading from Iroh fails.
            infer_controller_type(&access_address, params)
        }
    };

    debug!(target: "access_control_utils",
        controller_type = %controller_type,
        address = %access_address,
        "Controller type determined"
    );

    // Create the controller based on the resolved or inferred type.
    let controller = create_controller(
        &controller_type,
        params.clone(),
        Some(db.client().as_ref()),
        Some(db.clone()),
    )
    .await?;

    // Load the controller state using the address.
    if let Err(e) = controller.load(&access_address).await {
        warn!(target: "access_control_utils",
            error = %e,
            address = %access_address,
            "Failed to load controller state, using defaults"
        );
    }

    info!(target: "access_control_utils",
        controller_type = %controller_type,
        address = %access_address,
        "Access controller resolved successfully"
    );

    Ok(controller)
}

/// Ensures an access controller address ends with "/_access".
/// If the suffix is not present, it is appended.
///
/// # Arguments
/// * `address` - The address to validate/fix
///
/// # Returns
/// * `String` - The address with a guaranteed "/_access" suffix
pub fn ensure_address(address: &str) -> String {
    // Trim surrounding whitespace.
    let address = address.trim();
    // If the address is empty, return just "_access".
    if address.is_empty() {
        return "_access".to_string();
    }
    // Check the last segment.
    // `split('/').next_back()` is more efficient than last() for a DoubleEndedIterator.
    // E.g. "foo/bar/_access".split('/').next_back() -> Some("_access")
    // E.g. "foo/bar/_access/".split('/').next_back() -> Some("")
    if address.split('/').next_back() == Some("_access") {
        return address.to_string();
    }
    // Handle the presence or absence of a trailing slash.
    if address.ends_with('/') {
        format!("{}{}", address, "_access")
    } else {
        format!("{}/{}", address, "_access")
    }
}

/// Helper function to create a controller based on its type.
///
/// # Arguments
/// * `controller_type` - The controller type ("simple", "guardian", "iroh")
/// * `params` - Configuration parameters
/// * `client` - Iroh client (optional, required for the "iroh" type)
/// * `guardian_db` - GuardianDB instance (optional, required for the "guardian" type)
///
/// # Returns
/// * `Ok(Arc<dyn AccessController>)` - The created controller
/// * `Err(GuardianError)` - Error during creation
#[instrument(skip(params, client, guardian_db))]
async fn create_controller(
    controller_type: &str,
    params: CreateAccessControllerOptions,
    client: Option<&crate::p2p::network::client::IrohClient>,
    guardian_db: Option<Arc<dyn BaseGuardianDB<Error = GuardianError>>>,
) -> Result<Arc<dyn AccessController>> {
    debug!(target: "access_control_utils", controller_type = %controller_type, "Creating access controller instance");

    match controller_type {
        "simple" => {
            let initial_keys = if params.get_all_access().is_empty() {
                // If no permissions are defined, create default permissions.
                let mut default_permissions = std::collections::HashMap::new();
                default_permissions.insert("write".to_string(), vec!["*".to_string()]);
                Some(default_permissions)
            } else {
                Some(params.get_all_access())
            };
            let controller = SimpleAccessController::new(initial_keys);
            Ok(Arc::new(controller) as Arc<dyn AccessController>)
        }
        "iroh" => {
            debug!(target: "access_control_utils", "Creating irohAccessController");

            // Check that the client was provided.
            let client = client.ok_or_else(|| {
                GuardianError::Store("Iroh client is required for IrohAccessController".to_string())
            })?;

            // Determine identity_id from the parameters or use a default.
            let identity_id = if let Some(write_keys) = params.get_access("write") {
                if !write_keys.is_empty() {
                    write_keys[0].clone()
                } else {
                    "*".to_string()
                }
            } else {
                "*".to_string()
            };

            debug!(target: "access_control_utils",
                identity_id = %identity_id,
                "Creating irohAccessController with identity"
            );

            // Create the IrohAccessController.
            let controller = crate::access_control::acl_iroh::IrohAccessController::new(
                Arc::new(client.clone()),
                identity_id,
                params,
            ).map_err(|e| {
                error!(target: "access_control_utils", error = %e, "Failed to create irohAccessController");
                GuardianError::Store(format!("Failed to create irohAccessController: {}", e))
            })?;

            info!(target: "access_control_utils", "irohAccessController created successfully");
            Ok(Arc::new(controller) as Arc<dyn AccessController>)
        }
        "guardian" => {
            debug!(target: "access_control_utils", "Creating GuardianDBAccessController");

            // Check that the GuardianDB instance was provided.
            let guardian_db_instance = guardian_db.ok_or_else(|| {
                GuardianError::Store(
                    "GuardianDB instance is required for GuardianDBAccessController".to_string(),
                )
            })?;

            // Create an adapter that implements GuardianDBKVStoreProvider.
            let kv_provider = GuardianDBAdapter::new(guardian_db_instance);

            debug!(target: "access_control_utils", "Creating GuardianDBAccessController with adapter");

            // Create the GuardianDBAccessController.
            let controller = crate::access_control::acl_guardian::GuardianDBAccessController::new(
                Arc::new(kv_provider),
                Box::new(params),
            ).await.map_err(|e| {
                error!(target: "access_control_utils", error = %e, "Failed to create GuardianDBAccessController");
                GuardianError::Store(format!("Failed to create GuardianDBAccessController: {}", e))
            })?;

            info!(target: "access_control_utils", "GuardianDBAccessController created successfully");
            Ok(Arc::new(controller) as Arc<dyn AccessController>)
        }
        _ => {
            error!(target: "access_control_utils", controller_type = %controller_type, "Unsupported access controller type");
            Err(GuardianError::Store(format!(
                "Unsupported access controller type: {}",
                controller_type
            )))
        }
    }
}

/// Helper function to infer the controller type based on the address/parameters.
///
/// # Arguments
/// * `address` - The manifest address
/// * `params` - Configuration parameters
///
/// # Returns
/// * `String` - The inferred controller type
pub fn infer_controller_type(address: &str, params: &CreateAccessControllerOptions) -> String {
    // Check for an explicit type in the parameters.
    let explicit_type = params.get_type();
    if !explicit_type.is_empty() {
        return explicit_type.to_string();
    }
    // Infer based on the address.
    if address.contains("/guardian/") || address.contains("guardian_") {
        return "guardian".to_string();
    }
    if address.contains("/iroh/") || address.contains("iroh_") {
        return "iroh".to_string();
    }
    // Default to SimpleAccessController.
    "simple".to_string()
}

/// Validates an access controller address.
///
/// # Arguments
/// * `address` - The address to validate
///
/// # Returns
/// * `Ok(())` - Valid address
/// * `Err(GuardianError)` - Invalid address
pub fn validate_address(address: &str) -> Result<()> {
    if address.trim().is_empty() {
        return Err(GuardianError::Store("Address cannot be empty".to_string()));
    }
    // Check for invalid characters.
    if address.contains("..") || address.contains("//") {
        return Err(GuardianError::Store(
            "Address contains invalid path components".to_string(),
        ));
    }
    // Check the maximum length.
    if address.len() > 1000 {
        return Err(GuardianError::Store(
            "Address is too long (max 1000 characters)".to_string(),
        ));
    }

    Ok(())
}

/// Lists the available access controller types.
///
/// # Returns
/// * `Vec<String>` - List of available types
pub fn list_available_types() -> Vec<String> {
    vec![
        "simple".to_string(),
        "guardian".to_string(),
        "iroh".to_string(),
    ]
}

/// Checks whether a controller type is supported.
///
/// # Arguments
/// * `controller_type` - The type to check
///
/// # Returns
/// * `bool` - true if supported, false otherwise
pub fn is_supported_type(controller_type: &str) -> bool {
    list_available_types().contains(&controller_type.to_lowercase())
}

/// Adapter that allows using a BaseGuardianDB where a GuardianDBKVStoreProvider
/// is expected.
pub struct GuardianDBAdapter {
    base_db: Arc<dyn BaseGuardianDB<Error = GuardianError>>,
}

impl GuardianDBAdapter {
    /// Wraps a BaseGuardianDB instance in the adapter.
    pub fn new(base_db: Arc<dyn BaseGuardianDB<Error = GuardianError>>) -> Self {
        Self { base_db }
    }
}

#[async_trait::async_trait]
impl crate::traits::GuardianDBKVStoreProvider for GuardianDBAdapter {
    type Error = GuardianError;

    async fn key_value(
        &self,
        address: &str,
        options: &mut crate::traits::CreateDBOptions,
    ) -> std::result::Result<
        Box<dyn crate::traits::KeyValueStore<Error = GuardianError>>,
        Self::Error,
    > {
        options.store_type = Some("keyvalue".to_string());
        // Create the store, or reopen it (with its records) if it already exists.
        let store = match self.base_db.create(address, "keyvalue", options).await {
            Ok(store) => store,
            Err(GuardianError::DatabaseAlreadyExists(existing)) => {
                self.base_db.open(&existing, options).await?
            }
            Err(e) => return Err(e),
        };

        Ok(Box::new(KeyValueStoreAdapter::new(store)))
    }
}

/// Adapter that exposes a generic "keyvalue" Store as a KeyValueStore.
///
/// Everything is delegated to the underlying store, so records are persisted and
/// replicated like those of any other key-value store.
pub struct KeyValueStoreAdapter {
    store: Arc<dyn Store<Error = GuardianError>>,
}

impl KeyValueStoreAdapter {
    /// Wraps a generic Store in the adapter.
    pub fn new(store: Arc<dyn Store<Error = GuardianError>>) -> Self {
        Self { store }
    }

    /// The concrete store. Reads must go through it, not through `index()`,
    /// which mirrors records in their stored (payload-codec encoded) form.
    fn kv(&self) -> Option<&GuardianDBKeyValue> {
        self.store.as_any().downcast_ref()
    }

    fn require_kv(&self) -> Result<&GuardianDBKeyValue> {
        self.kv().ok_or_else(|| {
            GuardianError::Store(format!(
                "Incorrect store type. Expected: keyvalue, found: {}",
                self.store.store_type()
            ))
        })
    }
}

#[async_trait::async_trait]
impl Store for KeyValueStoreAdapter {
    type Error = GuardianError;

    #[allow(deprecated)]
    fn events(&self) -> &dyn crate::events::EmitterInterface {
        self.store.events()
    }

    async fn close(&self) -> Result<()> {
        self.store.close().await
    }

    fn address(&self) -> &dyn crate::address::Address {
        self.store.address()
    }

    fn index(&self) -> Box<dyn crate::traits::StoreIndex<Error = GuardianError> + Send + Sync> {
        self.store.index()
    }

    fn store_type(&self) -> &str {
        self.store.store_type()
    }

    fn cache(&self) -> Arc<dyn crate::data_store::Datastore> {
        self.store.cache()
    }

    async fn drop(&self) -> Result<()> {
        Store::drop(self.store.as_ref()).await
    }

    async fn load(&self, amount: usize) -> Result<()> {
        self.store.load(amount).await
    }

    async fn sync(&self, heads: Vec<crate::log::entry::Entry>) -> Result<()> {
        self.store.sync(heads).await
    }

    async fn load_more_from(&self, amount: u64, entries: Vec<crate::log::entry::Entry>) {
        self.store.load_more_from(amount, entries).await
    }

    async fn load_from_snapshot(&self) -> Result<()> {
        self.store.load_from_snapshot().await
    }

    fn op_log(&self) -> Arc<parking_lot::RwLock<crate::log::Log>> {
        self.store.op_log()
    }

    fn client(&self) -> Arc<crate::p2p::network::client::IrohClient> {
        self.store.client()
    }

    fn db_name(&self) -> &str {
        self.store.db_name()
    }

    fn identity(&self) -> &crate::log::identity::Identity {
        self.store.identity()
    }

    fn access_controller(&self) -> &dyn AccessController {
        self.store.access_controller()
    }

    async fn add_operation(
        &self,
        op: Operation,
        on_progress_callback: Option<crate::traits::ProgressCallback>,
    ) -> Result<crate::log::entry::Entry> {
        self.store.add_operation(op, on_progress_callback).await
    }

    fn span(&self) -> Arc<tracing::Span> {
        self.store.span()
    }

    fn tracer(&self) -> Arc<crate::traits::TracerWrapper> {
        self.store.tracer()
    }

    fn event_bus(&self) -> Arc<crate::events::EventBus> {
        self.store.event_bus()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl KeyValueStore for KeyValueStoreAdapter {
    fn keys(&self) -> Vec<String> {
        self.kv().map(|kv| kv.keys()).unwrap_or_default()
    }

    fn all(&self) -> std::collections::HashMap<String, Vec<u8>> {
        self.kv().map(|kv| kv.all()).unwrap_or_default()
    }

    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.require_kv()?.get_impl(key).await
    }

    async fn put(&self, key: &str, value: Vec<u8>) -> Result<Operation> {
        self.require_kv()?.put_impl(key, value).await
    }

    /// Deleting a missing key is not an error.
    async fn delete(&self, key: &str) -> Result<Operation> {
        let kv = self.require_kv()?;
        if !kv.contains_key(key) {
            return Ok(Operation::new(Some(key.into()), "DEL".into(), None));
        }
        kv.delete_impl(key).await
    }

    async fn share_ticket(&self) -> Result<String> {
        self.require_kv()?.share_ticket().await
    }
}
