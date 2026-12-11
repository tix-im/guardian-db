//! Instruction and allocation counts of signing and verifying log entries.
//!
//! Entry signing exists only in this fork of guardian-db.
//!
//! ```bash
//! GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench \
//!     --features callgrind,fork-stores --bench cg_fork_entry_signing
//! ```

use ed25519_dalek::SigningKey;
use guardian_bench::common::{ident, payload};
use guardian_db::log::entry::Entry;
use guardian_db::log::identity::{Identity, Signatures};
use gungraun::Dhat;
use gungraun::prelude::*;
use std::hint::black_box;

/// An entry owned by a fixed key, unlike `ident::identity`, whose key is not accessible.
fn unsigned(payload_bytes: usize) -> (SigningKey, Entry) {
    let seed = payload::bytes(1, 32).try_into().expect("32 bytes");
    let key = SigningKey::from_bytes(&seed);
    let public: String = key
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // `sign_with` and `verify` check the entry against the public key, not these.
    let identity = Identity::new("bench-callgrind", &public, Signatures::new("", ""));
    let entry = ident::entry(&identity, "bench-log", &payload::bytes(2, payload_bytes));
    (key, entry)
}

fn signed(payload_bytes: usize) -> Entry {
    let (key, mut entry) = unsigned(payload_bytes);
    entry.sign_with(&key).expect("sign");
    entry
}

#[library_benchmark]
#[bench::payload_256(args = (256), setup = unsigned)]
#[bench::payload_64k(args = (65_536), setup = unsigned)]
fn sign((key, mut entry): (SigningKey, Entry)) -> (SigningKey, Entry) {
    black_box(&mut entry)
        .sign_with(black_box(&key))
        .expect("sign");
    (key, entry)
}

#[library_benchmark]
#[bench::payload_256(args = (256), setup = signed)]
#[bench::payload_64k(args = (65_536), setup = signed)]
fn verify(entry: Entry) -> Entry {
    black_box(&entry).verify().expect("valid signature");
    entry
}

library_benchmark_group!(name = entry_signing, benchmarks = [sign, verify]);

main!(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default()),
    library_benchmark_groups = entry_signing
);
