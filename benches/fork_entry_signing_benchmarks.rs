//! Signed oplog entries. Fork-only: upstream guardian-db has no per-entry signatures.
//!
//! ```bash
//! cargo bench --bench fork_entry_signing_benchmarks
//! cargo bench --bench fork_entry_signing_benchmarks -- fork/entry_signing/verify
//! ```
//!
//! An entry's signature covers its payload and the hashes of the older entries it refers
//! to. A store writes up to 64 of those (2 KiB) into each entry, so all entries here carry
//! 64 as well; for small payloads they are most of what is signed.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::BenchNode;
use common::{knobs, payload, rt};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ed25519_dalek::{Signer, SigningKey};
use guardian_db::guardian::serializer::serialize;
use guardian_db::log::entry::{Entry, EntryOrHash, VerificationPolicy};
use guardian_db::log::identity::{Identity, Signatures};
use guardian_db::log::{Log, LogOptions};
use guardian_db::p2p::network::client::IrohClient;
use iroh_blobs::Hash;
use std::hint::black_box;
use std::sync::Arc;

const KI: usize = 1024;
const LOG_ID: &str = "bench";

/// Ancestor references per entry, `BaseStore`'s default.
const REFERENCES: usize = 64;

/// A signing key and the identity it signs for: the entry's public key must be the
/// identity's.
fn author() -> (Identity, SigningKey) {
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&payload::bytes(knobs::seed(), 32));
    let key = SigningKey::from_bytes(&secret);
    let public = hex::encode(key.verifying_key().to_bytes());
    let signature = key.sign(format!("{public}GuardianDB").as_bytes());
    let signature = hex::encode(signature.to_bytes());
    let identity = Identity::new(&public, &public, Signatures::new("", &signature));
    (identity, key)
}

fn unsigned_entry(identity: &Identity, index: u64, payload_bytes: usize) -> Entry {
    let parents: Vec<EntryOrHash> = (0..REFERENCES)
        .map(|i| EntryOrHash::Hash(Hash::new(i.to_le_bytes())))
        .collect();
    let data = payload::bytes(index, payload_bytes);
    Entry::new(identity.clone(), LOG_ID, &data, &parents, None)
}

/// The operations on a single entry, by payload size, and checking many entries one after
/// another, as a peer does with the entries it receives.
fn entry_signing(c: &mut Criterion) {
    let (identity, key) = author();

    let mut group = c.benchmark_group("fork/entry_signing");
    for size in knobs::sweep(&[64], &[64, KI, 64 * KI], &[64, KI, 64 * KI, 1024 * KI]) {
        let label = payload::size_label(size);
        let mut entry = unsigned_entry(&identity, 0, size);
        let signed_bytes = entry.signing_bytes().expect("signing bytes").len();
        group.throughput(Throughput::Bytes(signed_bytes as u64));

        group.bench_function(BenchmarkId::new("signing_bytes", &label), |b| {
            b.iter(|| black_box(&entry).signing_bytes().expect("signing bytes"))
        });
        group.bench_function(BenchmarkId::new("sign_with", &label), |b| {
            b.iter(|| black_box(&mut entry).sign_with(&key).expect("sign"))
        });
        entry.sign_with(&key).expect("sign");
        // The default policy, a build-time choice of the `entry-signing` feature...
        group.bench_function(BenchmarkId::new("verify", &label), |b| {
            b.iter(|| black_box(&entry).verify().expect("valid signature"))
        });
        // ...and the strict one, which is independent of features.
        group.bench_function(BenchmarkId::new("verify_with_policy", &label), |b| {
            b.iter(|| {
                black_box(&entry)
                    .verify_with_policy(VerificationPolicy::RequireSigned)
                    .expect("valid signature")
            })
        });
    }

    for count in knobs::sweep(&[16], &[16, 256, 4096], &[16, 256, 4096, 16_384]) {
        let entries: Vec<Entry> = (0..count)
            .map(|i| {
                let mut entry = unsigned_entry(&identity, i, 256);
                entry.sign_with(&key).expect("sign");
                entry
            })
            .collect();
        group.throughput(Throughput::Elements(count));
        group.bench_function(BenchmarkId::new("verify_sequential", count), |b| {
            b.iter(|| {
                for entry in &entries {
                    black_box(entry).verify().expect("valid signature");
                }
            })
        });
    }
    group.finish();
}

/// Signs and appends one entry the way a store does. The hash is computed in memory where
/// a store would write the entry to the blob store to obtain it.
fn append(log: &mut Log, data: &[u8], key: &SigningKey) {
    let mut entry = log.prepare_append(data, Some(REFERENCES));
    entry.sign_with(key).expect("sign");
    entry.set_hash(&Hash::new(serialize(&entry).expect("serialize entry")));
    log.commit_prepared_entry(entry).expect("commit");
}

fn log_with(client: &Arc<IrohClient>, identity: &Identity, entries: &[Arc<Entry>]) -> Log {
    let options = LogOptions::new().id(LOG_ID).entries(entries);
    Log::new(client.clone(), identity.clone(), options)
}

/// Appending one signed entry to a log of a given length, without a store around it.
///
/// - `prepare_sign_commit` is the CPU work: collecting the references, signing, hashing
///   and the verification that is part of every commit.
/// - `append_signed` is the library's all-in-one call. It also writes the entry to the blob
///   store, from a thread and a runtime it starts for this one write.
fn log_append(c: &mut Criterion) {
    let rt = rt::multi_thread();
    let node = rt.block_on(BenchNode::new());
    let client = Arc::new(node.client.clone());
    let (identity, key) = author();
    let data = payload::text(0, 256);

    let mut group = c.benchmark_group("fork/log_append");
    group.throughput(Throughput::Elements(1));
    for length in knobs::sweep(&[16], &[100, 1_000], &[100, 1_000, 10_000]) {
        let mut log = log_with(&client, &identity, &[]);
        for i in 0..length {
            append(&mut log, &payload::bytes(i, 256), &key);
        }
        let entries = log.values();
        assert_eq!(entries.len() as u64, length);

        // A log cannot be cloned, so each iteration gets one rebuilt from the entries.
        group.bench_function(BenchmarkId::new("prepare_sign_commit", length), |b| {
            b.iter_batched_ref(
                || log_with(&client, &identity, &entries),
                |log| append(log, data.as_bytes(), &key),
                BatchSize::LargeInput,
            )
        });
        group.bench_function(BenchmarkId::new("append_signed", length), |b| {
            b.iter_batched_ref(
                || log_with(&client, &identity, &entries),
                |log| {
                    log.append_signed(&data, Some(REFERENCES), &key)
                        .expect("append")
                        .hash()
                        .to_owned()
                },
                BatchSize::LargeInput,
            )
        });
    }
    group.finish();
    rt.block_on(node.shutdown());
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = entry_signing, log_append
}
criterion_main!(benches);
