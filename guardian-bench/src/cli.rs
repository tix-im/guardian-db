//! Command line definition and shared argument parsing.

use crate::common::knobs::Profile;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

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
    /// Run prebuilt criterion bench executables.
    #[command(subcommand)]
    Criterion(crate::criterion::CriterionCommand),
    /// Convert criterion and gungraun output directories into an envelope.
    Collect(crate::criterion::CollectArgs),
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_options_work_on_both_sides_of_the_subcommand() {
        let before = Cli::parse_from(["guardian-bench", "--profile", "smoke", "env"]);
        let after = Cli::parse_from(["guardian-bench", "env", "--profile", "smoke"]);
        assert_eq!(before.global.profile, Some(Profile::Smoke));
        assert_eq!(after.global.profile, Some(Profile::Smoke));
    }
}
