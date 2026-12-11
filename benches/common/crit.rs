//! Criterion configuration shared by the benches.
//!
//! Kept out of `common/mod.rs` because the `guardian-bench` driver includes that
//! module without depending on criterion. Benches pull this file in with
//! `#[path = "common/crit.rs"] mod crit;`.
#![allow(dead_code)]

use super::common::knobs::{self, Profile};
use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, Criterion, SamplingMode};
use std::time::Duration;

fn sample_size(default: usize) -> usize {
    knobs::env_usize("GUARDIANDB_BENCH_SAMPLE_SIZE")
        .unwrap_or(default)
        .max(10)
}

fn measurement_time(default: Duration) -> Duration {
    knobs::env_u64("GUARDIANDB_BENCH_MEASUREMENT_SECS")
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// Base configuration for `criterion_group!`.
pub fn criterion() -> Criterion {
    let base = Criterion::default();
    match knobs::profile() {
        Profile::Smoke => base
            .sample_size(sample_size(10))
            .warm_up_time(Duration::from_millis(100))
            .measurement_time(measurement_time(Duration::from_millis(500))),
        Profile::Default => base
            .sample_size(sample_size(50))
            .warm_up_time(Duration::from_secs(1))
            .measurement_time(measurement_time(Duration::from_secs(3))),
        Profile::Full => base
            .sample_size(sample_size(100))
            .warm_up_time(Duration::from_secs(3))
            .measurement_time(measurement_time(Duration::from_secs(8))),
    }
}

/// Settings for groups whose iterations do real I/O or network round trips
/// (milliseconds each): fewer samples, flat sampling, a bounded measurement window.
pub fn io_bound(group: &mut BenchmarkGroup<'_, WallTime>) {
    group.sampling_mode(SamplingMode::Flat);
    match knobs::profile() {
        Profile::Smoke => {
            group.sample_size(sample_size(10));
            group.warm_up_time(Duration::from_millis(100));
            group.measurement_time(measurement_time(Duration::from_millis(500)));
        }
        Profile::Default => {
            group.sample_size(sample_size(20));
            group.warm_up_time(Duration::from_millis(500));
            group.measurement_time(measurement_time(Duration::from_secs(5)));
        }
        Profile::Full => {
            group.sample_size(sample_size(50));
            group.warm_up_time(Duration::from_secs(2));
            group.measurement_time(measurement_time(Duration::from_secs(15)));
        }
    }
}
