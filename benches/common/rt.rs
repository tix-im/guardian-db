//! Tokio runtimes for benchmarks.

use super::knobs;
use tokio::runtime::{Builder, Runtime};

/// Multi-thread runtime with [`knobs::workers`] workers.
///
/// Anything that touches a store needs this flavor: the library calls
/// `tokio::task::block_in_place`, which panics on a current-thread runtime.
pub fn multi_thread() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(knobs::workers())
        .thread_name("gdb-bench")
        .enable_all()
        .build()
        .expect("failed to build the multi-thread benchmark runtime")
}

/// Current-thread runtime, for CPU-only async paths where scheduler noise should be
/// kept out of the measurement.
pub fn current_thread() -> Runtime {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build the current-thread benchmark runtime")
}
