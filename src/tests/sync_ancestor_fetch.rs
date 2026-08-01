//! T010(d) coverage: event-log sync must fetch missing intermediate DAG
//! ancestors so a partial replica converges to the full verified DAG, and the
//! bounded walk must fail closed without partially applying a batch.

use crate::address::Address;
use crate::address::GuardianDBAddress;
use crate::events::EventBus;
use crate::log::entry::{Entry, EntryOrHash, VerificationPolicy};
use crate::log::identity::{Identity, Signatures};
use crate::log::lamport_clock::LamportClock;
use crate::message_marshaler::PostcardMarshaler;
use crate::messaging::new_channel_factory;
use crate::p2p::network::client::IrohClient;
use crate::p2p::network::config::ClientConfig;
use crate::stores::base_store::BaseStore;
use crate::traits::NewStoreOptions;
use ed25519_dalek::{Signer, SigningKey};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Builds an identity whose public key IS an Ed25519 verifying key and whose
/// identity signature satisfies `GuardianDBIdentityProvider::verify_identity`
/// (so the store's wildcard access controller admits its entries).
fn signing_author(seed: u8) -> (Identity, SigningKey) {
    let mut secret = [0u8; 32];
    secret[0] = seed;
    secret[31] = seed;
    let signer = SigningKey::from_bytes(&secret);
    let pub_key = hex::encode(signer.verifying_key().to_bytes());
    // verify_identity checks a signature over `{id}{type}` where type is "GuardianDB".
    let signed_data = format!("{}{}", pub_key, "GuardianDB");
    let pub_sig = hex::encode(signer.sign(signed_data.as_bytes()).to_bytes());
    let identity = Identity::new(&pub_key, &pub_key, Signatures::new("", &pub_sig));
    (identity, signer)
}

async fn build_signed_entry(
    client: &IrohClient,
    identity: &Identity,
    signer: &SigningKey,
    log_id: &str,
    payload: &[u8],
    next: &[EntryOrHash<'_>],
    time: u64,
) -> Entry {
    let mut entry = Entry::new(
        identity.clone(),
        log_id,
        payload,
        next,
        Some(LamportClock::new(identity.pub_key()).set_time(time)),
    );
    entry.sig = Some(
        signer
            .sign(&entry.signing_bytes().unwrap())
            .to_bytes()
            .to_vec(),
    );
    // Persist the blob so a later `Entry::from_hash` (the ancestor fetch) resolves it.
    let hash = Entry::hash_entry(client, &entry).await.unwrap();
    entry.set_hash(&hash);
    entry
}

async fn create_replica_store() -> Result<(Arc<BaseStore>, TempDir), Box<dyn std::error::Error>> {
    let temp_dir = TempDir::new()?;
    let client_config = ClientConfig {
        data_store_path: Some(temp_dir.path().to_path_buf()),
        ..ClientConfig::development()
    };
    let client = Arc::new(IrohClient::new(client_config).await?);

    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let unique = format!("sync-ancestor-{}", counter);
    let hash_bytes: [u8; 32] = blake3::hash(unique.as_bytes()).into();
    let address: Arc<dyn Address + Send + Sync> = Arc::new(GuardianDBAddress::new(
        iroh_blobs::Hash::from(hash_bytes),
        unique,
    ));

    // The store's own identity is unused by the sync path in these tests (entries
    // are authored by `signing_author`); a placeholder is sufficient.
    let identity = Arc::new(Identity::new(
        "replica-b",
        "replica-b",
        Signatures::new("", ""),
    ));

    let event_bus = EventBus::new();
    let backend = client.backend().clone();
    let pubsub = Arc::new(backend.create_pubsub_interface().await?);
    let message_marshaler = Arc::new(PostcardMarshaler::new());
    let channel_factory = new_channel_factory(client.clone()).await?;
    let payload_emitter = crate::events::PayloadEmitter::new(&event_bus).await?;
    let direct_channel = channel_factory(Arc::new(payload_emitter), None)
        .await
        .map_err(|e| format!("Failed to create DirectChannel: {}", e))?;

    let options = NewStoreOptions {
        event_bus: Some(event_bus),
        pubsub: Some(pubsub),
        message_marshaler: Some(message_marshaler),
        direct_channel: Some(direct_channel),
        directory: temp_dir.path().join("cache").to_string_lossy().to_string(),
        index: Some(Box::new(
            |_data: &[u8]| -> Box<
                dyn crate::traits::StoreIndex<Error = crate::guardian::error::GuardianError>,
            > { Box::new(crate::stores::base_store::noop_index::NoopIndex) },
        )),
        ..Default::default()
    };

    let base_store = BaseStore::new(client, identity, address, Some(options)).await?;
    Ok((base_store, temp_dir))
}

#[tokio::test]
async fn sync_fetches_missing_intermediate_ancestors() {
    let (store, _temp_dir) = create_replica_store().await.expect("create replica store");
    let client = store.client();
    let (author, signer) = signing_author(1);

    // Author a three-entry chain e0 <- e1 <- e2; all blobs land in B's content
    // store but none are integrated into B's oplog yet.
    let e0 = build_signed_entry(&client, &author, &signer, "chain", b"e0", &[], 1).await;
    let e1 = build_signed_entry(
        &client,
        &author,
        &signer,
        "chain",
        b"e1",
        &[EntryOrHash::Hash(*e0.hash())],
        2,
    )
    .await;
    let e2 = build_signed_entry(
        &client,
        &author,
        &signer,
        "chain",
        b"e2",
        &[EntryOrHash::Hash(*e1.hash())],
        3,
    )
    .await;

    assert!(store.with_oplog(|oplog| oplog.is_empty()));

    // Replica B receives ONLY the head e2; the intermediate e1 and root e0 are
    // missing and must be fetched during sync.
    store.sync(vec![e2.clone()]).await.expect("sync heads");

    // After sync the full DAG is present, integrated in dependency order.
    assert!(
        store.with_oplog(|oplog| oplog.has(e0.hash())),
        "root e0 missing"
    );
    assert!(
        store.with_oplog(|oplog| oplog.has(e1.hash())),
        "intermediate e1 missing"
    );
    assert!(
        store.with_oplog(|oplog| oplog.has(e2.hash())),
        "head e2 missing"
    );
    assert_eq!(store.with_oplog(|oplog| oplog.len()), 3);

    // Every integrated entry verifies under the strict policy.
    store.with_oplog(|oplog| {
        for entry in oplog.values() {
            entry
                .verify_with_policy(VerificationPolicy::RequireSigned)
                .expect("integrated entry must verify");
        }
    });
}

#[tokio::test]
async fn ancestor_fetch_bound_fails_closed_without_partial_apply() {
    let (store, _temp_dir) = create_replica_store().await.expect("create replica store");
    let client = store.client();
    let (author, signer) = signing_author(2);

    let e0 = build_signed_entry(&client, &author, &signer, "chain", b"e0", &[], 1).await;
    let e1 = build_signed_entry(
        &client,
        &author,
        &signer,
        "chain",
        b"e1",
        &[EntryOrHash::Hash(*e0.hash())],
        2,
    )
    .await;
    let e2 = build_signed_entry(
        &client,
        &author,
        &signer,
        "chain",
        b"e2",
        &[EntryOrHash::Hash(*e1.hash())],
        3,
    )
    .await;

    // A bound of 1 cannot fetch both missing ancestors (e1 and e0), so the walk
    // must error rather than integrate a partial, parentless batch.
    let result = store
        .fetch_missing_ancestors_bounded(vec![e2.clone()], 1)
        .await;
    assert!(result.is_err(), "bounded walk should hit the fetch cap");

    // The oplog is untouched: fetch fully stages before any integration.
    assert!(store.with_oplog(|oplog| oplog.is_empty()));
}
