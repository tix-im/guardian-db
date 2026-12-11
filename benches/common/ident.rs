//! Identities and log entries built without a running node.

use guardian_db::log::entry::Entry;
use guardian_db::log::identity::{DefaultIdentificator, Identificator, Identity};

/// A fresh identity with random ed25519 keys.
pub fn identity(id: &str) -> Identity {
    DefaultIdentificator::new().create(id)
}

/// An unhashed entry carrying `payload`, as produced right before it is appended.
pub fn entry(identity: &Identity, log_id: &str, payload: &[u8]) -> Entry {
    Entry::new(identity.clone(), log_id, payload, &[], None)
}

/// `count` entries of `payload_bytes` each, the shape of a persisted oplog snapshot.
pub fn entries(
    identity: &Identity,
    log_id: &str,
    count: usize,
    payload_bytes: usize,
) -> Vec<Entry> {
    (0..count)
        .map(|i| {
            entry(
                identity,
                log_id,
                &super::payload::bytes(i as u64, payload_bytes),
            )
        })
        .collect()
}
