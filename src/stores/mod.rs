pub mod base_store;
pub mod document_store;
pub mod event_log_store;
pub mod events;
pub mod graph_store;
pub mod kv_store;
pub mod operation;
pub mod payload_codec;
pub mod sync_observer;
pub mod vector_store;

pub use vector_store::GuardianDBVectorStore;
// Replication is handled natively by Iroh; the legacy replicator module
// (including the vestigial ReplicationInfo type) has been removed.
