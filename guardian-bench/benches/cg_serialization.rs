//! Instruction and allocation counts of the serialization paths.
//!
//! Deterministic: callgrind simulates the CPU, so the counts do not depend on the load or
//! speed of the machine. Needs valgrind and the matching runner
//! (`cargo install gungraun-runner --version 0.20.0`).
//!
//! ```bash
//! GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench --features callgrind --bench cg_serialization
//! cargo run -p guardian-bench -- collect --callgrind-home target/gungraun --out counts.json
//! ```

use base64::{Engine as _, engine::general_purpose::STANDARD};
use guardian_bench::common::{ident, payload};
use guardian_db::guardian::serializer;
use guardian_db::log::entry::Entry;
use guardian_db::stores::operation::{Operation, parse_operation};
use gungraun::Dhat;
use gungraun::prelude::*;
use std::hint::black_box;

// Inputs are built in `setup` functions, which are not counted. Benchmark functions return
// what they consumed or produced, so that dropping it is not counted either.

fn entry(payload_bytes: usize) -> Entry {
    let identity = ident::identity("bench-callgrind");
    ident::entry(&identity, "bench-log", &payload::bytes(1, payload_bytes))
}

fn encoded_entry(payload_bytes: usize) -> Vec<u8> {
    serializer::serialize(&entry(payload_bytes)).expect("serialize")
}

fn entries(count: usize) -> Vec<Entry> {
    ident::entries(&ident::identity("bench-callgrind"), "bench-log", count, 256)
}

fn encoded_entries(count: usize) -> Vec<u8> {
    serializer::serialize(&entries(count)).expect("serialize")
}

fn operation(payload_bytes: usize) -> Operation {
    Operation::new(
        Some(payload::key(1)),
        "PUT".to_string(),
        Some(payload::bytes(1, payload_bytes)),
    )
}

/// An entry as `add_operation` writes it: base64 over the encoded operation.
fn operation_entry(payload_bytes: usize) -> Entry {
    let encoded = STANDARD.encode(operation(payload_bytes).marshal().expect("marshal"));
    ident::entry(
        &ident::identity("bench-callgrind"),
        "bench-log",
        encoded.as_bytes(),
    )
}

#[library_benchmark]
#[bench::payload_64(args = (64), setup = entry)]
#[bench::payload_1k(args = (1024), setup = entry)]
#[bench::payload_64k(args = (65_536), setup = entry)]
fn entry_serialize(entry: Entry) -> (Entry, Vec<u8>) {
    let encoded = serializer::serialize(black_box(&entry)).expect("serialize");
    (entry, encoded)
}

#[library_benchmark]
#[bench::payload_64(args = (64), setup = encoded_entry)]
#[bench::payload_1k(args = (1024), setup = encoded_entry)]
#[bench::payload_64k(args = (65_536), setup = encoded_entry)]
fn entry_deserialize(encoded: Vec<u8>) -> (Vec<u8>, Entry) {
    let entry = serializer::deserialize(black_box(&encoded)).expect("deserialize");
    (encoded, entry)
}

#[library_benchmark]
#[bench::entries_100(args = (100), setup = entries)]
fn snapshot_serialize(entries: Vec<Entry>) -> (Vec<Entry>, Vec<u8>) {
    let encoded = serializer::serialize(black_box(&entries)).expect("serialize");
    (entries, encoded)
}

#[library_benchmark]
#[bench::entries_100(args = (100), setup = encoded_entries)]
fn snapshot_deserialize(encoded: Vec<u8>) -> (Vec<u8>, Vec<Entry>) {
    let entries = serializer::deserialize(black_box(&encoded)).expect("deserialize");
    (encoded, entries)
}

#[library_benchmark]
#[bench::payload_1k(args = (1024), setup = operation)]
fn operation_marshal(operation: Operation) -> (Operation, Vec<u8>) {
    let encoded = black_box(&operation).marshal().expect("marshal");
    (operation, encoded)
}

#[library_benchmark]
#[bench::payload_1k(args = (1024), setup = operation_entry)]
fn operation_parse(entry: Entry) -> Operation {
    parse_operation(black_box(entry)).expect("parse operation")
}

library_benchmark_group!(
    name = serialization,
    benchmarks = [
        entry_serialize,
        entry_deserialize,
        snapshot_serialize,
        snapshot_deserialize,
        operation_marshal,
        operation_parse
    ]
);

main!(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default()),
    library_benchmark_groups = serialization
);
