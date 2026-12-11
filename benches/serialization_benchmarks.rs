//! Serialization benchmarks: Postcard, BLAKE3, CBOR and oplog operations.
//!
//! Everything here is synchronous CPU work on in-memory values; no node is started.
//!
//! ```bash
//! cargo bench --bench serialization_benchmarks
//! cargo bench --bench serialization_benchmarks -- postcard_entry
//! ```

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::{ident, knobs, payload};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use guardian_db::access_control::manifest::CreateAccessControllerOptions;
use guardian_db::guardian::{cbor, serializer};
use guardian_db::log::entry::Entry;
use guardian_db::stores::operation::{Operation, parse_operation};
use std::collections::HashMap;
use std::hint::black_box;

const KI: usize = 1024;
const MI: usize = 1024 * 1024;

/// Postcard encoding of a single `Entry` (the unit written to the blob store on every
/// append) and of `Vec<Entry>` (the shape of the cached oplog snapshot).
fn postcard_entry(c: &mut Criterion) {
    let identity = ident::identity("bench-serialization");

    let mut group = c.benchmark_group("serialization/postcard_entry");
    for size in knobs::sweep(&[64], &[64, KI, 64 * KI], &[64, KI, 16 * KI, 64 * KI, MI]) {
        let entry = ident::entry(&identity, "bench-log", &payload::bytes(size as u64, size));
        let encoded = serializer::serialize(&entry).expect("serialize entry");
        group.throughput(Throughput::Bytes(encoded.len() as u64));

        group.bench_with_input(
            BenchmarkId::new("serialize", payload::size_label(size)),
            &entry,
            |b, entry| b.iter(|| serializer::serialize(black_box(entry)).expect("serialize")),
        );
        group.bench_with_input(
            BenchmarkId::new("deserialize", payload::size_label(size)),
            &encoded,
            |b, encoded| {
                b.iter(|| {
                    serializer::deserialize::<Entry>(black_box(encoded)).expect("deserialize")
                })
            },
        );
    }
    group.finish();

    let mut group = c.benchmark_group("serialization/postcard_entries");
    for count in knobs::sweep(&[10], &[10, 100, 1000], &[10, 100, 1000, 10_000]) {
        let entries = ident::entries(&identity, "bench-log", count, 256);
        let encoded = serializer::serialize(&entries).expect("serialize entries");
        group.throughput(Throughput::Elements(count as u64));

        group.bench_with_input(
            BenchmarkId::new("serialize", count),
            &entries,
            |b, entries| b.iter(|| serializer::serialize(black_box(entries)).expect("serialize")),
        );
        group.bench_with_input(
            BenchmarkId::new("deserialize", count),
            &encoded,
            |b, encoded| {
                b.iter(|| {
                    serializer::deserialize::<Vec<Entry>>(black_box(encoded)).expect("deserialize")
                })
            },
        );
    }
    group.finish();
}

/// BLAKE3 over raw payloads, and the combined serialize-then-hash used for entry ids.
fn blake3_hashing(c: &mut Criterion) {
    let mut group = c.benchmark_group("serialization/blake3");
    for size in knobs::sweep(
        &[64],
        &[64, KI, 64 * KI, MI],
        &[64, KI, 16 * KI, 64 * KI, MI, 16 * MI],
    ) {
        let data = payload::bytes(size as u64, size);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(
            BenchmarkId::new("hash", payload::size_label(size)),
            &data,
            |b, data| b.iter(|| blake3::hash(black_box(data))),
        );
    }
    group.finish();

    let identity = ident::identity("bench-serialization");
    let mut group = c.benchmark_group("serialization/serialize_and_hash");
    for size in knobs::sweep(&[64], &[64, KI, 64 * KI], &[64, KI, 64 * KI, MI]) {
        let entry = ident::entry(&identity, "bench-log", &payload::bytes(size as u64, size));
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(
            BenchmarkId::new("entry", payload::size_label(size)),
            &entry,
            |b, entry| b.iter(|| serializer::serialize_and_hash(black_box(entry)).expect("hash")),
        );
    }
    group.finish();
}

/// CBOR encoding of access-controller options, the manifest format persisted by
/// `IrohAccessController`.
fn cbor_manifest(c: &mut Criterion) {
    let mut group = c.benchmark_group("serialization/cbor_acl_options");
    for keys in knobs::sweep(&[1], &[1, 100, 1000], &[1, 100, 1000, 10_000]) {
        let writers: Vec<String> = (0..keys)
            .map(|i| hex::encode(payload::bytes(i as u64, 32)))
            .collect();
        let mut access = HashMap::new();
        access.insert("write".to_string(), writers);
        let options = CreateAccessControllerOptions::new_simple("iroh".to_string(), access);
        let encoded = cbor::to_vec(&options).expect("cbor encode");
        group.throughput(Throughput::Elements(keys as u64));

        group.bench_with_input(BenchmarkId::new("encode", keys), &options, |b, options| {
            b.iter(|| cbor::to_vec(black_box(options)).expect("cbor encode"))
        });
        group.bench_with_input(BenchmarkId::new("decode", keys), &encoded, |b, encoded| {
            b.iter(|| {
                cbor::from_slice::<CreateAccessControllerOptions>(black_box(encoded))
                    .expect("cbor decode")
            })
        });
    }
    group.finish();
}

/// Oplog operations: turning a write into an entry payload (Postcard, then base64, as
/// `BaseStore::add_operation` does) and parsing it back when the entry is replayed
/// into an index.
fn operation_codec(c: &mut Criterion) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let identity = ident::identity("bench-serialization");

    let mut group = c.benchmark_group("serialization/operation");
    for size in knobs::sweep(&[64], &[64, KI, 64 * KI], &[64, KI, 64 * KI, MI]) {
        let operation = Operation::new(
            Some(payload::key(1)),
            "PUT".to_string(),
            Some(payload::bytes(size as u64, size)),
        );
        let encoded = STANDARD.encode(operation.marshal().expect("marshal operation"));
        let entry = ident::entry(&identity, "bench-log", encoded.as_bytes());
        group.throughput(Throughput::Bytes(size as u64));

        group.bench_with_input(
            BenchmarkId::new("marshal", payload::size_label(size)),
            &operation,
            |b, operation| {
                b.iter(|| STANDARD.encode(black_box(operation).marshal().expect("marshal")))
            },
        );
        group.bench_with_input(
            BenchmarkId::new("parse", payload::size_label(size)),
            &entry,
            |b, entry| {
                // `parse_operation` consumes the entry; cloning it is setup, not work.
                b.iter_batched(
                    || entry.clone(),
                    |entry| parse_operation(entry).expect("parse operation"),
                    BatchSize::SmallInput,
                )
            },
        );
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = postcard_entry, blake3_hashing, cbor_manifest, operation_codec
}
criterion_main!(benches);
