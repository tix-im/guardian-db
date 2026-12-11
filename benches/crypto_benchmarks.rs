//! Cryptography benchmarks: ed25519 primitives and identity handling.
//!
//! ```bash
//! cargo bench --bench crypto_benchmarks
//! cargo bench --bench crypto_benchmarks -- ed25519/sign
//! ```

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::{ident, knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use guardian_db::log::identity::{DefaultIdentificator, Identificator, Identity};
use guardian_db::log::identity_provider::{
    CreateIdentityOptions, GuardianDBIdentityProvider, IdentityProvider, InMemoryKeystore,
};
use std::hint::black_box;
use std::sync::Arc;

const KI: usize = 1024;

fn signing_key(seed: u64) -> SigningKey {
    let mut secret = [0u8; 32];
    secret.copy_from_slice(&payload::bytes(seed, 32));
    SigningKey::from_bytes(&secret)
}

/// Raw `ed25519_dalek` operations at the message sizes the log signs.
fn ed25519(c: &mut Criterion) {
    let mut group = c.benchmark_group("crypto/ed25519");

    group.bench_function("keygen", |b| {
        let mut seed = knobs::seed();
        b.iter(|| {
            seed = seed.wrapping_add(1);
            black_box(signing_key(seed)).verifying_key()
        })
    });

    let key = signing_key(knobs::seed());
    let verifying: VerifyingKey = key.verifying_key();
    for size in knobs::sweep(
        &[64],
        &[64, KI, 64 * KI],
        &[32, 64, 256, KI, 64 * KI, 1024 * KI],
    ) {
        let message = payload::bytes(size as u64, size);
        let signature: Signature = key.sign(&message);
        group.throughput(Throughput::Bytes(size as u64));

        group.bench_with_input(
            BenchmarkId::new("sign", payload::size_label(size)),
            &message,
            |b, message| b.iter(|| key.sign(black_box(message))),
        );
        group.bench_with_input(
            BenchmarkId::new("verify", payload::size_label(size)),
            &message,
            |b, message| {
                b.iter(|| {
                    verifying
                        .verify(black_box(message), black_box(&signature))
                        .expect("valid signature")
                })
            },
        );
    }
    group.finish();
}

/// The legacy `DefaultIdentificator`: creating an identity (two keypairs and two
/// signatures) and its hex-string sign/verify helpers.
fn default_identificator(c: &mut Criterion) {
    let mut group = c.benchmark_group("crypto/default_identificator");

    group.bench_function("create", |b| {
        b.iter(|| DefaultIdentificator::new().create(black_box("bench-identity")))
    });

    let mut identificator = DefaultIdentificator::new();
    let identity = identificator.create("bench-identity");
    // `create` stores the signing keys under the identity id.
    let keys = identificator
        .get(identity.id())
        .expect("keys stored under the identity id");
    let message = payload::text(knobs::seed(), 256);
    let signature = identificator.sign(&message, keys);

    group.bench_function("sign", |b| {
        b.iter(|| identificator.sign(black_box(&message), black_box(keys)))
    });
    group.bench_function("verify", |b| {
        b.iter(|| {
            assert!(identificator.verify(
                black_box(&message),
                black_box(&signature),
                keys.pub_key()
            ))
        })
    });
    group.finish();
}

/// `GuardianDBIdentityProvider`, the provider a `GuardianDB` instance signs with.
fn identity_provider(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let provider = GuardianDBIdentityProvider::new();
    let identity = ident::identity("bench-identity");
    let message = payload::bytes(knobs::seed(), 256);

    let mut group = c.benchmark_group("crypto/identity_provider");
    group.bench_function("new", |b| b.iter(GuardianDBIdentityProvider::new));
    group.bench_function("get_id", |b| {
        let options = CreateIdentityOptions {
            identity_keys_path: String::new(),
            id_type: "GuardianDB".to_string(),
            keystore: Arc::new(InMemoryKeystore::new()),
            id: "bench-identity".to_string(),
        };
        b.to_async(&runtime)
            .iter(|| async { provider.get_id(black_box(&options)).await.expect("id") })
    });
    group.bench_function("sign", |b| {
        b.to_async(&runtime).iter(|| async {
            provider
                .sign(black_box(&identity), black_box(&message))
                .await
                .expect("sign")
        })
    });
    group.bench_function("verify_identity", |b| {
        b.to_async(&runtime).iter(|| async {
            provider
                .verify_identity(black_box(&identity))
                .await
                .expect("valid identity")
        })
    });
    group.finish();
}

/// Verifying many identities one after another.
///
/// There is no batch-verification API in the library (and `ed25519_dalek`'s `batch`
/// feature is not enabled): a peer validating a synced batch of entries checks each
/// signature in turn, which is what this measures.
fn sequential_verification(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let provider = GuardianDBIdentityProvider::new();

    let mut group = c.benchmark_group("crypto/sequential_verify");
    for count in knobs::sweep(&[16], &[16, 256, 4096], &[16, 256, 4096, 16_384]) {
        let identities: Vec<Identity> = (0..count)
            .map(|i| ident::identity(&format!("bench-identity-{i}")))
            .collect();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::new("identities", count),
            &identities,
            |b, identities| {
                b.to_async(&runtime).iter(|| async {
                    for identity in identities {
                        provider
                            .verify_identity(black_box(identity))
                            .await
                            .expect("valid identity");
                    }
                })
            },
        );
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = ed25519, default_identificator, identity_provider, sequential_verification
}
criterion_main!(benches);
