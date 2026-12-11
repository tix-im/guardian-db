//! Command line definition and shared argument parsing.

use crate::common::knobs::Profile;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "guardian-bench",
    version,
    about = "Workload, replication and regression benchmarks for guardian-db",
    after_help = "Exit codes: 0 success, 1 regression found by `compare`, 2 any error."
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

/// Options accepted before or after the subcommand.
#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Global options")]
pub struct GlobalArgs {
    /// Write the result envelope (JSON) here; parent directories are created. Without it
    /// a human summary goes to stdout and nothing is written.
    #[arg(long, value_name = "FILE", global = true)]
    pub out: Option<PathBuf>,
    /// Free-form run label.
    #[arg(long, value_name = "S", global = true)]
    pub label: Option<String>,
    /// Extra host facts recorded under `host.meta` (repeatable).
    #[arg(long, value_name = "K=V", value_parser = parse_key_value, global = true)]
    pub meta: Vec<(String, String)>,
    /// JSON object merged into `host.meta`; `--meta` wins on conflicts.
    #[arg(long, value_name = "FILE", global = true)]
    pub meta_file: Option<PathBuf>,
    /// How much work to do: smoke, default or full [env: GUARDIANDB_BENCH_PROFILE].
    #[arg(long, value_name = "P", value_parser = parse_profile, global = true)]
    pub profile: Option<Profile>,
    /// Dataset seed [env: GUARDIANDB_BENCH_SEED].
    #[arg(long, value_name = "N", global = true)]
    pub seed: Option<u64>,
    /// Root for all on-disk state [env: GUARDIANDB_BENCH_DATA_DIR] [default: system temp dir].
    #[arg(long, value_name = "DIR", global = true)]
    pub data_dir: Option<PathBuf>,
    /// Do not delete the run's data directory.
    #[arg(long, global = true)]
    pub keep_data: bool,
    /// Tokio worker threads [env: GUARDIANDB_BENCH_WORKERS] [default: min(cores, 8)].
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=1024), global = true)]
    pub workers: Option<u64>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print or write an envelope with only run, build and host filled in.
    Env,
    /// Run a CRUD workload against one kind of store.
    Workload(Box<crate::workload::WorkloadArgs>),
    /// Run prebuilt criterion bench executables.
    #[command(subcommand)]
    Criterion(crate::criterion::CriterionCommand),
    /// Convert criterion and gungraun output directories into an envelope.
    Collect(crate::criterion::CollectArgs),
    /// Replication benchmarks over several nodes.
    #[command(subcommand)]
    P2p(crate::p2p::P2pCommand),
    /// Union several envelopes (metadata from the first).
    Merge(crate::merge::MergeArgs),
    /// Compare two envelopes and fail on regressions.
    Compare(crate::compare::CompareArgs),
    /// Render envelopes as tables.
    Report(crate::report::ReportArgs),
}

fn parse_profile(value: &str) -> Result<Profile, String> {
    Profile::parse(value).ok_or_else(|| format!("expected smoke, default or full, got `{value}`"))
}

fn parse_key_value(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((key, value)) if !key.trim().is_empty() => {
            Ok((key.trim().to_string(), value.to_string()))
        }
        _ => Err(format!("expected KEY=VALUE, got `{value}`")),
    }
}

/// Parses `250us`, `500ms`, `30s`, `1.5s`, `2m` or `1h`.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let value = value.trim();
    let split = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .ok_or_else(|| format!("duration `{value}` needs a unit (us, ms, s, m, h)"))?;
    let (number, unit) = value.split_at(split);
    let number: f64 = number
        .parse()
        .map_err(|_| format!("invalid duration `{value}`"))?;
    let seconds = match unit.trim() {
        "us" | "µs" => 1e-6,
        "ms" => 1e-3,
        "s" => 1.0,
        "m" | "min" => 60.0,
        "h" => 3600.0,
        other => return Err(format!("unknown duration unit `{other}` in `{value}`")),
    };
    Duration::try_from_secs_f64(number * seconds).map_err(|e| format!("`{value}`: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration("200us").unwrap(), Duration::from_micros(200));
        for bad in ["", "5", "s", "5 parsecs", "1.2.3s"] {
            assert!(parse_duration(bad).is_err(), "`{bad}` should not parse");
        }
    }

    #[test]
    fn global_options_work_on_both_sides_of_the_subcommand() {
        let before = Cli::parse_from(["guardian-bench", "--profile", "smoke", "env"]);
        let after = Cli::parse_from(["guardian-bench", "env", "--profile", "smoke"]);
        assert_eq!(before.global.profile, Some(Profile::Smoke));
        assert_eq!(after.global.profile, Some(Profile::Smoke));
    }
}
