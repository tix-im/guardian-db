//! Fixtures shared by the `cg_*` benches.

use guardian_db::log::identity::{Identity, Signatures};
use iroh::SecretKey;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The signing key behind [`fixed_identity`].
pub fn fixed_key() -> SecretKey {
    SecretKey::from_bytes(&[7; 32])
}

/// A valid identity that is the same in every run. The number of steps needed to verify a
/// signature depends on the key and the signature, so random keys would move the counts by
/// up to 2% between runs of the same code.
pub fn fixed_identity() -> Identity {
    let key = fixed_key();
    let public = hex(key.public().as_bytes());
    let signature = hex(&key
        .sign(format!("{public}GuardianDB").as_bytes())
        .to_bytes());
    Identity::new(&public, &public, Signatures::new(&signature, &signature))
}
