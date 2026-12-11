//! Instruction and allocation counts of `SimpleAccessController::can_append`.
//!
//! Deterministic: callgrind simulates the CPU, so the counts do not depend on the load or
//! speed of the machine. Needs valgrind and the matching runner
//! (`cargo install gungraun-runner --version 0.20.0`).
//!
//! ```bash
//! GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench --features callgrind --bench cg_access_control
//! cargo run -p guardian-bench -- collect --callgrind-home target/gungraun --out counts.json
//! ```

use guardian_bench::common::{ident, rt};
use guardian_db::access_control::acl_simple::SimpleAccessController;
use guardian_db::access_control::traits::AccessController;
use guardian_db::log::access_control::{CanAppendAdditionalContext, LogEntry};
use guardian_db::log::entry::Entry;
use guardian_db::log::identity::Identity;
use guardian_db::log::identity_provider::GuardianDBIdentityProvider;
use gungraun::Dhat;
use gungraun::prelude::*;
use std::collections::HashMap;
use std::hint::black_box;
use tokio::runtime::Runtime;

struct NoContext;

impl CanAppendAdditionalContext for NoContext {
    fn get_log_entries(&self) -> Vec<Box<dyn LogEntry>> {
        Vec::new()
    }
}

struct Fixture {
    runtime: Runtime,
    provider: GuardianDBIdentityProvider,
    controller: SimpleAccessController,
    entry: Entry,
}

fn fixture(writers: impl FnOnce(&Identity) -> Vec<String>) -> Fixture {
    let identity = ident::identity("bench-writer");
    Fixture {
        runtime: rt::current_thread(),
        provider: GuardianDBIdentityProvider::new(),
        controller: SimpleAccessController::new(Some(HashMap::from([(
            "write".to_string(),
            writers(&identity),
        )]))),
        entry: ident::entry(&identity, "bench-log", b"payload"),
    }
}

/// `count` keys with the length of a real identity id, none of which exists.
fn other_writers(identity: &Identity, count: usize) -> Vec<String> {
    let width = identity.id().len();
    (0..count).map(|i| format!("{i:0width$}")).collect()
}

/// The writer's own key comes last: the worst case of the scan.
fn authorized(keys: usize) -> Fixture {
    fixture(|identity| {
        let mut writers = other_writers(identity, keys - 1);
        writers.push(identity.id().to_string());
        writers
    })
}

fn denied(keys: usize) -> Fixture {
    fixture(|identity| other_writers(identity, keys))
}

fn wildcard(_: usize) -> Fixture {
    fixture(|_| vec!["*".to_string()])
}

fn can_append(fixture: &Fixture) -> bool {
    fixture
        .runtime
        .block_on(fixture.controller.can_append(
            black_box(&fixture.entry),
            &fixture.provider,
            &NoContext,
        ))
        .is_ok()
}

// Includes verifying the identity's signatures, which every accepted append does. With the
// random keys of each run, that part varies by up to about 1%.
#[library_benchmark]
#[bench::wildcard(args = (0), setup = wildcard)]
#[bench::keys_1(args = (1), setup = authorized)]
#[bench::keys_1000(args = (1000), setup = authorized)]
fn accept(fixture: Fixture) -> Fixture {
    assert!(can_append(&fixture));
    fixture
}

#[library_benchmark]
#[bench::keys_1000(args = (1000), setup = denied)]
fn deny(fixture: Fixture) -> Fixture {
    assert!(!can_append(&fixture));
    fixture
}

library_benchmark_group!(name = access_control, benchmarks = [accept, deny]);

main!(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default()),
    library_benchmark_groups = access_control
);
