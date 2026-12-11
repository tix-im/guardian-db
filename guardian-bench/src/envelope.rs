//! The result envelope, schema `guardian-bench/v1`.
//!
//! `bmf` is plain Bencher Metric Format, so it can be lifted out and handed to tools that
//! speak it; everything those tools have no place for (parameters, histograms, time
//! series) lives next to it in `details` under the same benchmark name.

use crate::common::knobs;
use crate::sysinfo::{self, HostInfo};
use crate::{Result, cli::GlobalArgs};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str = "guardian-bench/v1";

/// Measure names. `compare` and `report` know the unit and the better direction of each
/// (see [`crate::compare::measure_info`]).
pub mod measure {
    pub const LATENCY: &str = "latency";
    pub const LATENCY_P50: &str = "latency-p50";
    pub const LATENCY_P95: &str = "latency-p95";
    pub const LATENCY_P99: &str = "latency-p99";
    pub const LATENCY_P999: &str = "latency-p999";
    pub const LATENCY_MAX: &str = "latency-max";
    pub const THROUGHPUT: &str = "throughput";
    pub const THROUGHPUT_BYTES: &str = "throughput-bytes";
    pub const INSTRUCTIONS: &str = "instructions";
    pub const ESTIMATED_CYCLES: &str = "estimated-cycles";
    pub const ALLOC_BYTES: &str = "alloc-bytes";
    pub const ALLOC_COUNT: &str = "alloc-count";
    pub const RSS_PEAK: &str = "rss-peak";
    pub const CPU_USER: &str = "cpu-user";
    pub const CPU_SYS: &str = "cpu-sys";
    pub const DISK_READ_BYTES: &str = "disk-read-bytes";
    pub const DISK_WRITE_BYTES: &str = "disk-write-bytes";
    pub const DISK_SIZE: &str = "disk-size";
    pub const CONVERGENCE_TIME: &str = "convergence-time";
    pub const LOSS: &str = "loss";
    pub const ERRORS: &str = "errors";
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper_value: Option<f64>,
}

impl Metric {
    pub fn new(value: f64) -> Self {
        Self {
            value,
            lower_value: None,
            upper_value: None,
        }
    }

    pub fn with_bounds(value: f64, lower: f64, upper: f64) -> Self {
        Self {
            value,
            lower_value: Some(lower),
            upper_value: Some(upper),
        }
    }
}

/// Benchmark name → measure → metric.
pub type Bmf = BTreeMap<String, BTreeMap<String, Metric>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub schema: String,
    pub run: RunInfo,
    pub build: BuildInfo,
    pub host: HostInfo,
    #[serde(default)]
    pub bmf: Bmf,
    #[serde(default)]
    pub details: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: String,
    pub started_at: String,
    pub label: String,
    pub profile: String,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildInfo {
    pub version: String,
    pub git_rev: String,
    pub rustc: String,
    pub target: String,
    pub cargo_profile: String,
    pub features: Vec<String>,
}

impl Envelope {
    /// An envelope without results, describing this process and machine.
    pub fn capture(global: &GlobalArgs, command: &[String]) -> Result<Self> {
        Ok(Self {
            schema: SCHEMA.to_string(),
            run: RunInfo {
                id: format!("{:032x}", fastrand::u128(..)),
                started_at: rfc3339_utc(SystemTime::now()),
                label: global.label.clone().unwrap_or_default(),
                profile: knobs::profile().as_str().to_string(),
                command: command.to_vec(),
            },
            build: BuildInfo::current(),
            host: HostInfo::capture(&knobs::data_root(), host_meta(global)?),
            bmf: Bmf::new(),
            details: BTreeMap::new(),
        })
    }

    pub fn set(&mut self, benchmark: &str, measure: &str, metric: Metric) {
        self.bmf
            .entry(benchmark.to_string())
            .or_default()
            .insert(measure.to_string(), metric);
    }

    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        // Check the schema first: a future version should be reported as such, not as a
        // missing field.
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
        match value.get("schema").and_then(Value::as_str) {
            Some(SCHEMA) => {}
            other => {
                return Err(format!(
                    "{}: unsupported schema {other:?}, expected `{SCHEMA}`",
                    path.display()
                )
                .into());
            }
        }
        serde_json::from_value(value).map_err(|e| format!("{}: {e}", path.display()).into())
    }

    /// Writes the envelope through a temporary file, so a reader (or an interrupted run)
    /// never sees a truncated result.
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        write_atomic(path, text.as_bytes())
    }
}

/// Creates parent directories, writes a sibling temporary file and renames it into place.
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let describe = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    std::fs::create_dir_all(parent).map_err(describe)?;
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} is not a file path", path.display()))?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&tmp, contents).map_err(describe)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        describe(e)
    })?;
    Ok(())
}

impl BuildInfo {
    pub fn current() -> Self {
        let mut features = Vec::new();
        for (enabled, name) in [
            (cfg!(feature = "callgrind"), "callgrind"),
            (cfg!(feature = "fork-stores"), "fork-stores"),
            (cfg!(feature = "pgwire"), "pgwire"),
            (cfg!(feature = "sql"), "sql"),
        ] {
            if enabled {
                features.push(name.to_string());
            }
        }
        let default_profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        Self {
            version: env!("GUARDIAN_BENCH_LIBRARY_VERSION").to_string(),
            git_rev: git_rev(),
            rustc: env!("GUARDIAN_BENCH_RUSTC").to_string(),
            target: env!("GUARDIAN_BENCH_TARGET").to_string(),
            cargo_profile: non_empty_env("GUARDIANDB_BENCH_BUILD_PROFILE")
                .unwrap_or_else(|| default_profile.to_string()),
            features,
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Resolved at run time rather than at build time: sandboxed builds have no `.git`.
fn git_rev() -> String {
    non_empty_env("GUARDIANDB_BENCH_GIT_REV")
        .or_else(|| sysinfo::command_stdout("git", &["rev-parse", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string())
}

fn host_meta(global: &GlobalArgs) -> Result<Map<String, Value>> {
    let mut meta = Map::new();
    if let Some(path) = &global.meta_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read --meta-file {}: {e}", path.display()))?;
        match serde_json::from_str(&text) {
            Ok(Value::Object(object)) => meta = object,
            Ok(_) => {
                return Err(
                    format!("--meta-file {} must hold a JSON object", path.display()).into(),
                );
            }
            Err(e) => return Err(format!("--meta-file {}: {e}", path.display()).into()),
        }
    }
    for (key, value) in &global.meta {
        meta.insert(key.clone(), json!(value));
    }
    Ok(meta)
}

/// `2026-12-11T09:30:00Z`. The calendar conversion is the standard days-to-civil
/// algorithm; a date crate for one timestamp would not pay for its lockfile entry.
pub fn rfc3339_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Shift to an era starting 0000-03-01 so leap days fall at the end of a year.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rfc3339_known_dates() {
        for (secs, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_709_251_199, "2024-02-29T23:59:59Z"),
            (4_102_444_800, "2100-01-01T00:00:00Z"),
        ] {
            assert_eq!(
                rfc3339_utc(UNIX_EPOCH + Duration::from_secs(secs)),
                expected
            );
        }
    }

    #[test]
    fn round_trip_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let global = GlobalArgs {
            label: Some("label".to_string()),
            meta: vec![("hw".to_string(), "sbc".to_string())],
            ..Default::default()
        };
        let mut envelope = Envelope::capture(&global, &["env".to_string()]).unwrap();
        envelope.set("a/b", measure::LATENCY, Metric::with_bounds(2.0, 1.0, 3.0));
        envelope.set("a/b", measure::THROUGHPUT, Metric::new(0.1));
        envelope
            .details
            .insert("a/b".to_string(), json!({"kind": "workload"}));

        // Missing parents are created.
        let path = dir.path().join("deep/er/out.json");
        envelope.write(&path).unwrap();
        assert_eq!(Envelope::read(&path).unwrap(), envelope);

        // Optional bounds are absent, not null.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("null"), "{text}");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn rejects_other_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        std::fs::write(&path, r#"{"schema": "guardian-bench/v9"}"#).unwrap();
        let error = Envelope::read(&path).unwrap_err().to_string();
        assert!(error.contains("unsupported schema"), "{error}");
    }
}
