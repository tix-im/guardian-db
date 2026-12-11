//! Running criterion bench executables and collecting what they measured.
//!
//! Criterion writes one directory per benchmark,
//! `$CRITERION_HOME/<group>/<function>/<value>/new/{benchmark.json,estimates.json}`. The
//! directory names are sanitised and truncated, so benchmarks are keyed by the `full_id`
//! inside `benchmark.json`.

use crate::common::knobs;
use crate::envelope::{Envelope, Metric, measure};
use crate::{Context, Outcome, Result, callgrind};
use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Subcommand)]
pub enum CriterionCommand {
    /// Run bench executables found in a directory, then collect their results.
    Run(RunArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Directory holding executables named like the benches (e.g. `store_benchmarks`).
    #[arg(long, value_name = "DIR")]
    pub bin_dir: PathBuf,
    /// Run only this bench (repeatable) [default: every executable in the directory].
    #[arg(long, value_name = "NAME")]
    pub bench: Vec<String>,
    /// Run only benchmarks whose id matches this regex.
    #[arg(long, value_name = "RE")]
    pub filter: Option<String>,
    /// Where criterion writes its data; must be empty or absent [default: temporary].
    #[arg(long, value_name = "DIR")]
    pub criterion_home: Option<PathBuf>,
    /// Extra arguments for every bench executable.
    #[arg(last = true, value_name = "ARGS")]
    pub args: Vec<String>,
}

#[derive(Debug, Args)]
pub struct CollectArgs {
    /// Criterion output directory (searched recursively).
    #[arg(long, value_name = "DIR", required_unless_present = "callgrind_home")]
    pub criterion_home: Option<PathBuf>,
    /// Gungraun output directory, usually `target/gungraun` (searched recursively). Run
    /// the benches with `GUNGRAUN_SAVE_SUMMARY=json` to produce the summaries.
    #[arg(long, value_name = "DIR")]
    pub callgrind_home: Option<PathBuf>,
}

pub fn run(context: &Context, command: &CriterionCommand) -> Result<Outcome> {
    let CriterionCommand::Run(args) = command;
    let benches = select_benches(args)?;

    // A leftover result from an earlier run would be collected as if it were new.
    let home = match &args.criterion_home {
        Some(home) => {
            if std::fs::read_dir(home).is_ok_and(|mut entries| entries.next().is_some()) {
                return Err(format!("--criterion-home {} is not empty", home.display()).into());
            }
            std::path::absolute(home)?
        }
        None => context.run_dir()?.join("criterion"),
    };
    std::fs::create_dir_all(&home)?;

    let mut envelope = context.envelope()?;
    let mut failures = Vec::new();
    for (name, executable) in benches {
        eprintln!("running {name}");
        let mut command = Command::new(&executable);
        command.args(["--bench", "--noplot"]);
        command.args(&args.filter).args(&args.args);
        command
            .env("CRITERION_HOME", &home)
            .env("GUARDIANDB_BENCH_PROFILE", knobs::profile().as_str())
            .stdin(Stdio::null());
        match command.status() {
            Ok(status) if status.success() => {}
            Ok(status) => failures.push(format!("{name}: {status}")),
            Err(e) => failures.push(format!("{name}: cannot start: {e}")),
        }
        // Collected after each executable, so a result can name the bench it came from
        // and a crash later on costs nothing that was already measured.
        for (benchmark, result) in read_home(&home)? {
            if !envelope.bmf.contains_key(&benchmark) {
                result.insert(&mut envelope, &benchmark, Some(&name));
            }
        }
    }

    if envelope.bmf.is_empty() && failures.is_empty() {
        failures.push("no benchmark produced a result (does --filter match anything?)".to_string());
    }
    Ok(Outcome::with_failures(envelope, &failures))
}

pub fn collect(context: &Context, args: &CollectArgs) -> Result<Outcome> {
    let mut envelope = context.envelope()?;
    if let Some(home) = &args.criterion_home {
        let results = read_home(home)?;
        if results.is_empty() {
            return Err(format!("no criterion results under {}", home.display()).into());
        }
        for (benchmark, result) in results {
            result.insert(&mut envelope, &benchmark, None);
        }
    }
    if let Some(home) = &args.callgrind_home {
        callgrind::collect(home, &mut envelope)?;
    }
    Ok(Outcome::ok(envelope))
}

fn select_benches(args: &RunArgs) -> Result<Vec<(String, PathBuf)>> {
    let dir = &args.bin_dir;
    if !args.bench.is_empty() {
        return args
            .bench
            .iter()
            .map(|name| {
                let path = dir.join(name);
                if is_executable(&path) {
                    Ok((name.clone(), path))
                } else {
                    Err(format!("no executable `{name}` in {}", dir.display()).into())
                }
            })
            .collect();
    }
    let mut benches: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read --bin-dir {}: {e}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_executable(path))
        .filter_map(|path| Some((path.file_name()?.to_str()?.to_string(), path.clone())))
        .collect();
    if benches.is_empty() {
        return Err(format!("no executables in {}", dir.display()).into());
    }
    benches.sort();
    Ok(benches)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The fields of `benchmark.json` this tool uses.
#[derive(Debug, Deserialize)]
struct Benchmark {
    group_id: String,
    function_id: Option<String>,
    value_str: Option<String>,
    #[serde(default)]
    throughput: Option<Throughput>,
    full_id: String,
}

/// Mirrors `criterion::Throughput`.
#[derive(Debug, Clone, Copy, Deserialize)]
enum Throughput {
    Bits(u64),
    Bytes(u64),
    BytesDecimal(u64),
    Elements(u64),
    ElementsAndBytes { elements: u64, bytes: u64 },
}

impl Throughput {
    /// `(elements, bytes)` processed per iteration.
    fn per_iteration(self) -> (Option<f64>, Option<f64>) {
        match self {
            Self::Bits(n) => (None, Some(n as f64 / 8.0)),
            Self::Bytes(n) | Self::BytesDecimal(n) => (None, Some(n as f64)),
            Self::Elements(n) => (Some(n as f64), None),
            Self::ElementsAndBytes { elements, bytes } => {
                (Some(elements as f64), Some(bytes as f64))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Estimates {
    mean: Estimate,
    median: Estimate,
    /// Absent (or null) with flat sampling, where no regression line is fitted.
    #[serde(default)]
    slope: Option<Estimate>,
    std_dev: Estimate,
}

#[derive(Debug, Deserialize)]
struct Estimate {
    confidence_interval: ConfidenceInterval,
    point_estimate: f64,
}

#[derive(Debug, Deserialize)]
struct ConfidenceInterval {
    lower_bound: f64,
    upper_bound: f64,
}

struct CriterionResult {
    benchmark: Benchmark,
    estimates: Estimates,
}

impl CriterionResult {
    fn insert(&self, envelope: &mut Envelope, name: &str, bench: Option<&str>) {
        let (statistic, time) = match &self.estimates.slope {
            Some(slope) => ("slope", slope),
            None => ("mean", &self.estimates.mean),
        };
        let (value, lower, upper) = (
            time.point_estimate,
            time.confidence_interval.lower_bound,
            time.confidence_interval.upper_bound,
        );
        envelope.set(
            name,
            measure::LATENCY,
            Metric::with_bounds(value, lower, upper),
        );

        if let Some(throughput) = self.benchmark.throughput {
            let (elements, bytes) = throughput.per_iteration();
            for (measure, amount) in [
                (measure::THROUGHPUT, elements),
                (measure::THROUGHPUT_BYTES, bytes),
            ] {
                if let Some(amount) = amount.filter(|_| value > 0.0 && lower > 0.0) {
                    // The slowest time bound gives the lowest rate.
                    let rate = |ns: f64| amount * 1e9 / ns;
                    let metric = Metric::with_bounds(rate(value), rate(upper), rate(lower));
                    envelope.set(name, measure, metric);
                }
            }
        }

        let mut details = json!({
            "kind": "criterion",
            "statistic": statistic,
            "mean_ns": self.estimates.mean.point_estimate,
            "median_ns": self.estimates.median.point_estimate,
            "std_dev_ns": self.estimates.std_dev.point_estimate,
            "params": {
                "group": self.benchmark.group_id,
                "function": self.benchmark.function_id,
                "value": self.benchmark.value_str,
            },
        });
        if let Some(bench) = bench {
            details["bench"] = Value::from(bench);
        }
        envelope.details.insert(name.to_string(), details);
    }
}

fn read_home(home: &Path) -> Result<BTreeMap<String, CriterionResult>> {
    if !home.is_dir() {
        return Err(format!("{} is not a directory", home.display()).into());
    }
    let mut results = BTreeMap::new();
    visit(home, &mut results)?;
    Ok(results)
}

fn visit(dir: &Path, results: &mut BTreeMap<String, CriterionResult>) -> Result<()> {
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let (benchmark, estimates) = (path.join("benchmark.json"), path.join("estimates.json"));
        // `base/` next to `new/` has the same files but belongs to an earlier run.
        if path.file_name().is_some_and(|n| n == "new")
            && benchmark.is_file()
            && estimates.is_file()
        {
            let benchmark: Benchmark = read_json(&benchmark)?;
            let estimates: Estimates = read_json(&estimates)?;
            let name = benchmark.full_id.clone();
            let result = CriterionResult {
                benchmark,
                estimates,
            };
            if results.insert(name.clone(), result).is_some() {
                return Err(
                    format!("benchmark `{name}` appears twice under {}", dir.display()).into(),
                );
            }
        } else {
            visit(&path, results)?;
        }
    }
    Ok(())
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::GlobalArgs;

    fn collected(fixture: &str) -> Envelope {
        let home = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        for (name, result) in read_home(&home).unwrap() {
            result.insert(&mut envelope, &name, None);
        }
        envelope
    }

    #[test]
    fn collects_fixture_tree() {
        let envelope = collected("criterion");
        let names: Vec<_> = envelope.bmf.keys().cloned().collect();
        // Keyed by `full_id`, not by the sanitised directory; `base/` is ignored.
        assert_eq!(names, ["demo/hash/hash/64B", "demo/list/100", "demo/plain"]);

        let hash = &envelope.bmf["demo/hash/hash/64B"];
        assert_eq!(
            hash["latency"],
            Metric::with_bounds(100.0, 80.0, 125.0),
            "slope wins over mean"
        );
        assert_eq!(
            hash["throughput-bytes"],
            Metric::with_bounds(64e7, 512e6, 8e8)
        );
        assert!(!hash.contains_key("throughput"));

        let list = &envelope.bmf["demo/list/100"];
        assert_eq!(
            list["latency"].value, 2000.0,
            "null slope falls back to mean"
        );
        assert_eq!(list["throughput"].value, 5e7);

        assert_eq!(envelope.bmf["demo/plain"].len(), 1);
        assert_eq!(envelope.details["demo/plain"]["kind"], "criterion");
    }

    #[test]
    fn missing_directory_is_an_error() {
        assert!(read_home(Path::new("/nonexistent/criterion")).is_err());
    }
}
