//! Access control benchmarks: append checks, grants, revocations and persistence.
//!
//! ```bash
//! cargo bench --bench access_control_benchmarks
//! cargo bench --bench access_control_benchmarks -- acl/simple
//! ```
//!
//! `N` is the number of keys holding the `write` capability. Every controller keeps them
//! in a list and searches it linearly; the key that matches is always the last one.
//!
//! What is and is not covered for `GuardianDBAccessController`:
//! - It is built on a `GuardianDB` instance directly. The other way to build it, through
//!   `GuardianDBAdapter` (which `access_control::create` uses), panics with
//!   `MissingSignature` on the first grant when the default `entry-signing` feature is on.
//! - Grants and revocations are the persistence path: each rewrites the capability's key
//!   list in the backing key-value store.
//! - `save` only describes the controller and stores nothing. It is measured as is.
//! - `load` is not measured because there is no working round trip: it rejects the address
//!   of an existing controller, and a plain name opens a new, empty store.
//!
//! For `IrohAccessController`, `load` is measured on a manifest with one entry added to its
//! access map: the options `save` returns have none, and their serializer then announces
//! five fields but writes four, which makes the stored manifest unreadable.

mod common;
#[path = "common/crit.rs"]
mod crit;

use common::node::{self, BenchNode};
use common::{ident, knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use guardian_db::access_control::acl_guardian::GuardianDBAccessController;
use guardian_db::access_control::acl_iroh::IrohAccessController;
use guardian_db::access_control::acl_simple::SimpleAccessController;
use guardian_db::access_control::manifest::{self, CreateAccessControllerOptions, ManifestParams};
use guardian_db::access_control::traits::AccessController;
use guardian_db::log::access_control::{CanAppendAdditionalContext, LogEntry};
use guardian_db::log::entry::Entry;
use guardian_db::log::identity_provider::GuardianDBIdentityProvider;
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

const WRITE: &str = "write";

struct NoContext;

impl CanAppendAdditionalContext for NoContext {
    fn get_log_entries(&self) -> Vec<Box<dyn LogEntry>> {
        Vec::new()
    }
}

/// `count` keys shaped like identity ids: 64 hex characters.
fn keys(count: usize) -> Vec<String> {
    (0..count)
        .map(|i| blake3::hash(format!("bench-key-{i}").as_bytes()).to_string())
        .collect()
}

/// `count` keys of which the last is `last`.
fn keys_ending_with(count: usize, last: &str) -> Vec<String> {
    let mut keys = keys(count - 1);
    keys.push(last.to_string());
    keys
}

/// An entry to check, and who signed it.
struct Subject {
    id: String,
    entry: Entry,
}

impl Subject {
    fn new(name: &str) -> Self {
        let identity = ident::identity(name);
        Self {
            id: identity.id().to_string(),
            entry: ident::entry(&identity, "bench-log", &payload::bytes(knobs::seed(), 256)),
        }
    }
}

/// Times `operation` alone; `undo` restores the key list after every call, so its length
/// is the same for each measured operation.
async fn timed_with_undo<O, U>(
    iters: u64,
    mut operation: impl FnMut() -> O,
    mut undo: impl FnMut() -> U,
) -> Duration
where
    O: Future<Output = ()>,
    U: Future<Output = ()>,
{
    let mut total = Duration::ZERO;
    for _ in 0..iters {
        let start = Instant::now();
        operation().await;
        total += start.elapsed();
        undo().await;
    }
    total
}

/// `grant` and `revoke` of a key that is not in the list of `count`.
fn grant_revoke(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    runtime: &Runtime,
    controller: &dyn AccessController,
    count: usize,
) {
    let key = blake3::hash(b"bench-extra-key").to_string();
    let grant = || async { controller.grant(WRITE, &key).await.expect("grant") };
    let revoke = || async { controller.revoke(WRITE, &key).await.expect("revoke") };

    group.bench_function(BenchmarkId::new("grant", count), |b| {
        b.iter_custom(|iters| runtime.block_on(timed_with_undo(iters, grant, revoke)))
    });
    runtime.block_on(grant());
    group.bench_function(BenchmarkId::new("revoke", count), |b| {
        b.iter_custom(|iters| runtime.block_on(timed_with_undo(iters, revoke, grant)))
    });
    runtime.block_on(revoke());

    let left = runtime
        .block_on(controller.get_authorized_by_role(WRITE))
        .expect("keys")
        .len();
    assert_eq!(left, count, "grants and revocations did not cancel out");
}

fn simple(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let provider = GuardianDBIdentityProvider::new();
    let allowed = Subject::new("bench-allowed");
    let denied = Subject::new("bench-denied");
    let controller = |keys: Vec<String>| {
        SimpleAccessController::new(Some(HashMap::from([(WRITE.to_string(), keys)])))
    };

    let mut group = c.benchmark_group("acl/simple");
    for count in knobs::sweep(&[1usize], &[1, 100, 10_000], &[1, 100, 1_000, 10_000]) {
        let exact = controller(keys_ending_with(count, &allowed.id));
        let wildcard = controller(keys_ending_with(count, "*"));

        // An accepted entry also has its identity signatures verified; a denied one is
        // turned away before that.
        for (name, controller, subject, accepted) in [
            ("can_append_exact", &exact, &allowed, true),
            ("can_append_wildcard", &wildcard, &allowed, true),
            ("can_append_denied", &exact, &denied, false),
        ] {
            group.bench_function(BenchmarkId::new(name, count), |b| {
                b.to_async(&runtime).iter(|| async {
                    let result = controller
                        .can_append(black_box(&subject.entry), &provider, &NoContext)
                        .await;
                    assert_eq!(result.is_ok(), accepted);
                })
            });
        }
        grant_revoke(&mut group, &runtime, &exact, count);
    }
    group.finish();
}

fn guardian(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());
    let client = node.client.clone();
    let db = Arc::new(node.db);
    let provider = GuardianDBIdentityProvider::new();
    let allowed = Subject::new("bench-allowed");
    let denied = Subject::new("bench-denied");

    for count in knobs::sweep(&[1usize], &[1, 100], &[1, 100, 1_000]) {
        let mut params = CreateAccessControllerOptions::new_empty();
        params.set_type("guardian".to_string());
        params.set_name(node::unique_name("bench-acl"));
        params.set_access(WRITE.to_string(), keys_ending_with(count, &allowed.id));
        let controller = runtime
            .block_on(GuardianDBAccessController::new(
                db.clone(),
                Box::new(params),
            ))
            .expect("controller");

        let mut group = c.benchmark_group("acl/guardian");
        for (name, subject, accepted) in [
            ("can_append_exact", &allowed, true),
            ("can_append_denied", &denied, false),
        ] {
            group.bench_function(BenchmarkId::new(name, count), |b| {
                b.to_async(&runtime).iter(|| async {
                    let result = controller
                        .can_append(black_box(&subject.entry), &provider, &NoContext)
                        .await;
                    assert_eq!(result.is_ok(), accepted);
                })
            });
        }
        group.bench_function(BenchmarkId::new("save_manifest", count), |b| {
            b.to_async(&runtime)
                .iter(|| async { controller.save().await.expect("save") })
        });

        crit::io_bound(&mut group);
        grant_revoke(&mut group, &runtime, &controller, count);
        group.finish();
    }
    runtime.block_on(async {
        let _ = client.shutdown().await;
    });
}

fn iroh(c: &mut Criterion) {
    let runtime = rt::multi_thread();
    let node = runtime.block_on(BenchNode::new());
    let client = Arc::new(node.client.clone());
    let provider = GuardianDBIdentityProvider::new();
    let allowed = Subject::new("bench-allowed");
    let denied = Subject::new("bench-denied");

    for count in knobs::sweep(&[1usize], &[1, 100, 10_000], &[1, 100, 1_000, 10_000]) {
        let mut params = CreateAccessControllerOptions::new_empty();
        params.set_access(WRITE.to_string(), keys_ending_with(count, &allowed.id));
        let controller = IrohAccessController::new(client.clone(), allowed.id.clone(), params)
            .expect("controller");

        let mut group = c.benchmark_group("acl/iroh");
        for (name, subject, accepted) in [
            ("can_append_exact", &allowed, true),
            ("can_append_denied", &denied, false),
        ] {
            group.bench_function(BenchmarkId::new(name, count), |b| {
                b.to_async(&runtime).iter(|| async {
                    let result = controller
                        .can_append(black_box(&subject.entry), &provider, &NoContext)
                        .await;
                    assert_eq!(result.is_ok(), accepted);
                })
            });
        }
        // Stores check appends through the trait object. That implementation looks the
        // key up but, unlike the inherent method above, does not verify the identity.
        group.bench_function(BenchmarkId::new("can_append_dyn", count), |b| {
            let controller: &dyn AccessController = &controller;
            b.to_async(&runtime).iter(|| async {
                controller
                    .can_append(black_box(&allowed.entry), &provider, &NoContext)
                    .await
                    .expect("allowed")
            })
        });
        grant_revoke(&mut group, &runtime, &controller, count);

        crit::io_bound(&mut group);
        // Every save gets a list that was never stored before, otherwise the blob store
        // would already have it.
        group.bench_function(BenchmarkId::new("save", count), |b| {
            let mut revision = 0u64;
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut saving = Duration::ZERO;
                    for _ in 0..iters {
                        revision += 1;
                        let key = payload::key(revision);
                        controller.grant(WRITE, &key).await.expect("grant");
                        let start = Instant::now();
                        controller.save().await.expect("save");
                        saving += start.elapsed();
                        controller.revoke(WRITE, &key).await.expect("revoke");
                    }
                    saving
                })
            })
        });

        // `save` stores the key list; the manifest pointing at it, which `load` starts
        // from, is a second blob. Both reads are answered by the in-memory blob cache.
        let address = runtime.block_on(async {
            let mut params = controller.save().await.expect("save");
            // With an empty access map, as `save` returns it, the encoded manifest cannot
            // be decoded again. `load` ignores the map, so any entry will do.
            params.set_access("read".to_string(), vec!["*".to_string()]);
            let hash = manifest::create(client.clone(), "iroh".to_string(), &params)
                .await
                .expect("manifest");
            hash.to_hex().to_string()
        });
        group.bench_function(BenchmarkId::new("load", count), |b| {
            b.to_async(&runtime).iter(|| async {
                controller.load(black_box(&address)).await.expect("load");
            })
        });
        let loaded = runtime
            .block_on(controller.get_authorized_by_role(WRITE))
            .expect("keys");
        assert_eq!(loaded.len(), count, "load changed the key list");
        group.finish();
    }
    runtime.block_on(node.shutdown());
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = simple, guardian, iroh
}
criterion_main!(benches);
