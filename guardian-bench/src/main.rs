use clap::Parser;
use guardian_bench::cli::{Cli, GlobalArgs};
use guardian_bench::common::knobs::{self, Profile};
use std::process::ExitCode;

fn main() -> ExitCode {
    let command: Vec<String> = std::env::args().skip(1).collect();
    let cli = Cli::parse();
    if let Err(error) = apply_globals(&cli.global) {
        eprintln!("error: {error}");
        return ExitCode::from(guardian_bench::EXIT_ERROR);
    }
    match guardian_bench::run(cli, command) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(guardian_bench::EXIT_ERROR)
        }
    }
}

/// Makes command-line overrides visible to the shared fixtures, which read their
/// settings from the environment.
fn apply_globals(global: &GlobalArgs) -> Result<(), String> {
    let profile = match (global.profile, std::env::var("GUARDIANDB_BENCH_PROFILE")) {
        (Some(profile), _) => profile,
        (None, Ok(value)) => Profile::parse(&value)
            .ok_or_else(|| format!("GUARDIANDB_BENCH_PROFILE: unknown profile `{value}`"))?,
        // Auto-detection looks for criterion's flags and would always pick smoke here.
        (None, Err(_)) => Profile::Default,
    };
    knobs::set_profile(profile);

    let overrides = [
        (
            "GUARDIANDB_BENCH_SEED",
            global.seed.map(|v| v.to_string().into()),
        ),
        (
            "GUARDIANDB_BENCH_WORKERS",
            global.workers.map(|v| v.to_string().into()),
        ),
        (
            "GUARDIANDB_BENCH_DATA_DIR",
            global.data_dir.clone().map(|v| v.into_os_string()),
        ),
    ];
    for (name, value) in overrides {
        if let Some(value) = value {
            // SAFETY: called at the top of `main`, before any thread exists that could
            // read the environment concurrently.
            unsafe { std::env::set_var(name, value) };
        }
    }
    Ok(())
}
