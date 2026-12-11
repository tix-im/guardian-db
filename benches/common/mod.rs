//! Shared fixtures for the GuardianDB benchmarks.
//!
//! Used in two places:
//! - every criterion bench in `benches/` (`mod common;`), and
//! - the `guardian-bench` workload driver, which includes this directory by path so
//!   both measure the same node setup and the same data.
//!
//! Because of the second user, the modules declared here must only depend on crates
//! both sides have: `guardian_db`, `tokio`, `iroh`, `tempfile`, `fastrand`,
//! `serde_json`. Criterion-specific helpers live in `crit.rs`, which the benches
//! include separately (`#[path = "common/crit.rs"] mod crit;`).
#![allow(dead_code, unused_imports)]

pub mod ident;
pub mod knobs;
pub mod node;
pub mod payload;
pub mod rt;
