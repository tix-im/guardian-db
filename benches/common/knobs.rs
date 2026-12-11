//! Benchmark tunables: the profile and the `GUARDIANDB_BENCH_*` environment.
//!
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `GUARDIANDB_BENCH_PROFILE` | `smoke`, `default` or `full` | auto (see [`profile`]) |
//! | `GUARDIANDB_BENCH_DATA_DIR` | where node data and temp dirs are created | system temp dir |
//! | `GUARDIANDB_BENCH_WORKERS` | tokio worker threads | `min(cores, 8)` |
//! | `GUARDIANDB_BENCH_SEED` | seed for every generated dataset | fixed constant |
//! | `GUARDIANDB_BENCH_SAMPLE_SIZE` | criterion sample size override | per profile |
//! | `GUARDIANDB_BENCH_MEASUREMENT_SECS` | criterion measurement time override | per profile |

use std::path::PathBuf;
use std::sync::OnceLock;

/// How much work a benchmark run does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// One tiny parameter per benchmark. Proves the benchmark still runs; numbers are
    /// meaningless. Selected automatically under `cargo test --benches`.
    Smoke,
    /// Representative parameters; a full run stays in the minutes.
    Default,
    /// Extended parameter sweeps (larger datasets, more sizes, more tasks).
    Full,
}

impl Profile {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smoke" | "quick" | "test" => Some(Self::Smoke),
            "default" | "" => Some(Self::Default),
            "full" | "extended" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Default => "default",
            Self::Full => "full",
        }
    }
}

static PROFILE: OnceLock<Profile> = OnceLock::new();

/// Fixes the profile for this process. Used by `guardian-bench`, whose command line
/// does not follow criterion's conventions. Returns `false` if it was already decided.
pub fn set_profile(profile: Profile) -> bool {
    PROFILE.set(profile).is_ok()
}

/// The active profile.
///
/// Resolution order: [`set_profile`], then `GUARDIANDB_BENCH_PROFILE`, then the same
/// rule criterion applies to decide between measuring and test mode: a `harness = false`
/// bench executable gets `--bench` from `cargo bench` and no such flag from
/// `cargo test --benches`, in which case every routine runs exactly once and only the
/// smallest parameters are worth setting up.
pub fn profile() -> Profile {
    *PROFILE.get_or_init(|| {
        if let Some(profile) = std::env::var("GUARDIANDB_BENCH_PROFILE")
            .ok()
            .as_deref()
            .and_then(Profile::parse)
        {
            return profile;
        }
        let args: Vec<String> = std::env::args().collect();
        let bench_mode = args.iter().any(|a| a == "--bench");
        let test_mode = args.iter().any(|a| a == "--test");
        if !bench_mode || test_mode {
            Profile::Smoke
        } else {
            Profile::Default
        }
    })
}

/// `true` when only a single, tiny configuration should be exercised.
pub fn is_smoke() -> bool {
    profile() == Profile::Smoke
}

/// Picks a value by profile.
pub fn pick<T>(smoke: T, default: T, full: T) -> T {
    match profile() {
        Profile::Smoke => smoke,
        Profile::Default => default,
        Profile::Full => full,
    }
}

/// Picks a parameter list by profile.
pub fn sweep<T: Clone>(smoke: &[T], default: &[T], full: &[T]) -> Vec<T> {
    pick(smoke, default, full).to_vec()
}

pub fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
}

pub fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// Tokio worker threads for multi-thread runtimes. Capped by default so results do not
/// scale with whatever machine happens to run them; override to study scaling.
pub fn workers() -> usize {
    env_usize("GUARDIANDB_BENCH_WORKERS")
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(8)
        })
}

/// Seed for generated data. Fixed so two runs operate on identical datasets.
pub fn seed() -> u64 {
    env_u64("GUARDIANDB_BENCH_SEED").unwrap_or(0x6775_6172_6469_616e)
}

/// Directory under which benchmark data is created. Point this at the filesystem
/// you want to measure; the system temp dir is frequently a tmpfs.
pub fn data_root() -> PathBuf {
    std::env::var_os("GUARDIANDB_BENCH_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}
