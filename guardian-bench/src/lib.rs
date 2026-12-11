//! `guardian-bench`: macro benchmarks for guardian-db.
//!
//! The criterion benches under the repository's `benches/` measure single operations.
//! This crate covers what they cannot: sustained mixed workloads with tail latencies and
//! resource usage, replication between nodes (in one process or across machines),
//! deterministic instruction counts, and one result format for all of them that can be
//! compared across runs.
//!
//! ```bash
//! cargo run -p guardian-bench --release -- workload kv --mix a --clients 1,4,16 --out kv.json
//! cargo run -p guardian-bench --release -- p2p local --store eventlog --nodes 3 \
//!     --topology mesh --scenario propagation --out p2p.json
//! cargo run -p guardian-bench --release -- compare old.json new.json
//! ```

#[path = "../../benches/common/mod.rs"]
pub mod common;

pub mod callgrind;
pub mod cli;
pub mod compare;
pub mod criterion;
pub mod envelope;
pub mod hist;
pub mod merge;
pub mod p2p;
pub mod report;
pub mod resources;
pub mod sysinfo;
pub mod workload;

// Only the `cg_*` benches use it, but optional dev-dependencies do not exist.
#[cfg(feature = "callgrind")]
use gungraun as _;

use cli::{Cli, Command, GlobalArgs};
use envelope::Envelope;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tempfile::TempDir;

pub use common::node::BoxError;

pub type Result<T> = std::result::Result<T, BoxError>;

/// Drives a future on a thread of its own instead of on a runtime worker.
///
/// Needed around every write to a key-value or document store. Their write path ends in `Entry::create`, which joins a helper thread and thereby blocks the calling
/// thread without telling tokio. On a worker that strands the tasks queued there; if one
/// of them is what the helper is waiting for, the process hangs. It happens within a few
/// hundred writes when several nodes replicate concurrently.
pub(crate) async fn on_own_thread<F>(future: F) -> Result<F::Output>
where
    F: Future<Output: Send> + Send + 'static,
{
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("gdb-bench-client".to_string())
        .spawn(move || {
            // The receiver is gone if the caller gave up waiting.
            let _ = sender.send(runtime.block_on(future));
        })?;
    receiver
        .await
        .map_err(|_| "benchmark client thread panicked".into())
}

/// What every subcommand needs to know about the invocation.
pub struct Context {
    global: GlobalArgs,
    command: Vec<String>,
    run_dir: OnceLock<TempDir>,
}

impl Context {
    pub fn new(global: GlobalArgs, command: Vec<String>) -> Self {
        Self {
            global,
            command,
            run_dir: OnceLock::new(),
        }
    }

    pub fn envelope(&self) -> Result<Envelope> {
        Envelope::capture(&self.global, &self.command)
    }

    /// A directory private to this invocation, created on first use below
    /// [`common::knobs::data_root`] and removed at the end unless `--keep-data`.
    pub fn run_dir(&self) -> Result<&Path> {
        if let Some(dir) = self.run_dir.get() {
            return Ok(dir.path());
        }
        let root = std::path::absolute(common::knobs::data_root())?;
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("cannot create data directory {}: {e}", root.display()))?;
        let mut dir = tempfile::Builder::new()
            .prefix("guardian-bench-")
            .tempdir_in(&root)
            .map_err(|e| format!("cannot create a run directory in {}: {e}", root.display()))?;
        if self.global.keep_data {
            dir.disable_cleanup(true);
            eprintln!("keeping run data in {}", dir.path().display());
        }
        Ok(self.run_dir.get_or_init(|| dir).path())
    }

    pub fn out(&self) -> Option<&PathBuf> {
        self.global.out.as_ref()
    }
}

/// The result of a subcommand that produces an envelope. A failure does not discard what
/// was measured before it: the envelope is still written, and the process exits with 2.
pub struct Outcome {
    pub envelope: Envelope,
    pub failure: Option<String>,
}

impl Outcome {
    pub fn ok(envelope: Envelope) -> Self {
        Self {
            envelope,
            failure: None,
        }
    }

    pub fn with_failures(envelope: Envelope, failures: &[String]) -> Self {
        Self {
            envelope,
            failure: (!failures.is_empty()).then(|| failures.join("; ")),
        }
    }
}

/// Exit code for errors, as opposed to `1` for a detected regression.
pub const EXIT_ERROR: u8 = 2;

/// Runs a parsed command line and returns the process exit code. `command` is the raw
/// argument list recorded in results.
pub fn run(cli: Cli, command: Vec<String>) -> Result<u8> {
    let context = Context::new(cli.global, command);
    let outcome = match &cli.command {
        Command::Env => {
            let envelope = context.envelope()?;
            if context.out().is_none() {
                println!("{}", serde_json::to_string_pretty(&envelope)?);
                return Ok(0);
            }
            Outcome::ok(envelope)
        }
        Command::Workload(args) => workload::run(&context, args)?,
        Command::Criterion(command) => criterion::run(&context, command)?,
        Command::Collect(args) => criterion::collect(&context, args)?,
        Command::P2p(command) => match p2p::run(&context, command)? {
            Some(outcome) => outcome,
            // `serve` produces no results of its own.
            None => return Ok(0),
        },
        Command::Merge(args) => merge::run(args)?,
        Command::Compare(args) => return compare::run(args),
        Command::Report(args) => {
            report::run(args)?;
            return Ok(0);
        }
    };
    finish(&context, &outcome)
}

fn finish(context: &Context, outcome: &Outcome) -> Result<u8> {
    match context.out() {
        Some(path) => {
            outcome.envelope.write(path)?;
            eprintln!(
                "wrote {} ({} benchmarks)",
                path.display(),
                outcome.envelope.bmf.len()
            );
        }
        None => print!("{}", report::render(&outcome.envelope, false)),
    }
    match &outcome.failure {
        Some(failure) => {
            eprintln!("error: {failure}");
            Ok(EXIT_ERROR)
        }
        None => Ok(0),
    }
}
