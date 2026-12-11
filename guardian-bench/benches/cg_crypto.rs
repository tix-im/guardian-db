//! Instruction and allocation counts of identity creation, signing and verification.
//!
//! Deterministic: callgrind simulates the CPU, so the counts do not depend on the load or
//! speed of the machine. Needs valgrind and the matching runner
//! (`cargo install gungraun-runner --version 0.20.0`).
//!
//! ```bash
//! GUNGRAUN_SAVE_SUMMARY=json cargo bench -p guardian-bench --features callgrind --bench cg_crypto
//! cargo run -p guardian-bench -- collect --callgrind-home target/gungraun --out counts.json
//! ```

mod support;

use guardian_bench::common::{ident, payload, rt};
use guardian_db::log::identity::Identity;
use guardian_db::log::identity_provider::{GuardianDBIdentityProvider, IdentityProvider};
use gungraun::Dhat;
use gungraun::prelude::*;
use std::hint::black_box;
use tokio::runtime::Runtime;

struct Fixture {
    runtime: Runtime,
    provider: GuardianDBIdentityProvider,
    identity: Identity,
    message: Vec<u8>,
}

fn fixture(message_bytes: usize) -> Fixture {
    Fixture {
        runtime: rt::current_thread(),
        provider: GuardianDBIdentityProvider::new_with_secret_key(support::fixed_key()),
        identity: support::fixed_identity(),
        message: payload::bytes(1, message_bytes),
    }
}

#[library_benchmark]
fn identity_create() -> Identity {
    ident::identity(black_box("bench-callgrind"))
}

#[library_benchmark]
#[bench::message_256(args = (256), setup = fixture)]
#[bench::message_64k(args = (65_536), setup = fixture)]
fn sign(fixture: Fixture) -> (Fixture, Vec<u8>) {
    let signature = fixture
        .runtime
        .block_on(
            fixture
                .provider
                .sign(black_box(&fixture.identity), black_box(&fixture.message)),
        )
        .expect("sign");
    (fixture, signature)
}

#[library_benchmark]
#[bench::identity(args = (0), setup = fixture)]
fn verify_identity(fixture: Fixture) -> Fixture {
    fixture
        .runtime
        .block_on(
            fixture
                .provider
                .verify_identity(black_box(&fixture.identity)),
        )
        .expect("valid identity");
    fixture
}

library_benchmark_group!(
    name = crypto,
    benchmarks = [identity_create, sign, verify_identity]
);

main!(
    config = LibraryBenchmarkConfig::default().tool(Dhat::default()),
    library_benchmark_groups = crypto
);
