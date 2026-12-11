//! `compare`: regression check between two envelopes.

use crate::Result;
use crate::envelope::{Envelope, Metric, measure};
use crate::report::{Align, Table, format_value};
use clap::{Args, ValueEnum};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct CompareArgs {
    /// Reference result.
    pub base: PathBuf,
    /// Result to judge.
    pub new: PathBuf,
    /// Regression threshold: `10%` sets the default, `measure=PCT,...` overrides single
    /// measures. Repeatable [default: 10%].
    #[arg(long, value_name = "PCT|MEASURE=PCT,...")]
    pub threshold: Vec<String>,
    /// What makes the exit code 1.
    #[arg(long, value_enum, default_value_t = FailOn::Regression)]
    pub fail_on: FailOn,
    /// Compare only benchmarks whose name matches this regex.
    #[arg(long, value_name = "RE")]
    pub filter: Option<String>,
    #[arg(long, value_enum, default_value_t = CompareFormat::Text)]
    pub format: CompareFormat,
    /// Compare even though the results come from different machines or configurations.
    #[arg(long)]
    pub allow_host_mismatch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// A measure got worse beyond its threshold.
    Regression,
    /// As `regression`, or a benchmark or measure of BASE is absent from NEW.
    Missing,
    /// Never.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompareFormat {
    Text,
    Markdown,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Better {
    Lower,
    Higher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Nanoseconds,
    PerSecond,
    BytesPerSecond,
    Bytes,
    Seconds,
    Count,
    Fraction,
}

/// What `compare` and `report` know about a measure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureInfo {
    pub better: Better,
    pub unit: Unit,
    /// Absolute change below which a difference is not reported, whatever it is in
    /// percent. Only process-level resource counters have one: they are coarse (CPU time
    /// ticks in 10 ms steps) and often close to zero, where a relative change is noise.
    pub noise_floor: f64,
}

pub fn measure_info(name: &str) -> Option<MeasureInfo> {
    use Better::{Higher, Lower};
    const MIB: f64 = 1024.0 * 1024.0;
    let (better, unit, noise_floor) = match name {
        measure::LATENCY
        | measure::LATENCY_P50
        | measure::LATENCY_P95
        | measure::LATENCY_P99
        | measure::LATENCY_P999
        | measure::LATENCY_MAX
        | measure::CONVERGENCE_TIME => (Lower, Unit::Nanoseconds, 0.0),
        measure::THROUGHPUT => (Higher, Unit::PerSecond, 0.0),
        measure::THROUGHPUT_BYTES => (Higher, Unit::BytesPerSecond, 0.0),
        measure::INSTRUCTIONS | measure::ESTIMATED_CYCLES | measure::ALLOC_COUNT => {
            (Lower, Unit::Count, 0.0)
        }
        measure::ERRORS => (Lower, Unit::Count, 0.0),
        measure::ALLOC_BYTES => (Lower, Unit::Bytes, 0.0),
        measure::RSS_PEAK | measure::DISK_SIZE => (Lower, Unit::Bytes, MIB),
        measure::DISK_READ_BYTES | measure::DISK_WRITE_BYTES => (Lower, Unit::Bytes, MIB),
        measure::CPU_USER | measure::CPU_SYS => (Lower, Unit::Seconds, 0.05),
        measure::LOSS => (Lower, Unit::Fraction, 0.0),
        _ => return None,
    };
    Some(MeasureInfo {
        better,
        unit,
        noise_floor,
    })
}

const DEFAULT_THRESHOLD_PCT: f64 = 10.0;

#[derive(Debug, Clone, PartialEq)]
struct Thresholds {
    default: f64,
    per_measure: BTreeMap<String, f64>,
}

impl Thresholds {
    /// Accepts `10`, `10%` and `latency=5%,throughput=3`, in any combination.
    fn parse(specs: &[String]) -> Result<Self> {
        let percent = |text: &str| -> Result<f64> {
            text.trim()
                .trim_end_matches('%')
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|p| p.is_finite() && *p >= 0.0)
                .ok_or_else(|| format!("invalid threshold percentage `{text}`").into())
        };
        let mut thresholds = Self {
            default: DEFAULT_THRESHOLD_PCT,
            per_measure: BTreeMap::new(),
        };
        for part in specs.iter().flat_map(|s| s.split(',')) {
            match part.split_once('=') {
                Some((name, value)) => {
                    let name = name.trim();
                    if measure_info(name).is_none() {
                        return Err(format!("unknown measure `{name}` in --threshold").into());
                    }
                    thresholds
                        .per_measure
                        .insert(name.to_string(), percent(value)?);
                }
                None => thresholds.default = percent(part)?,
            }
        }
        Ok(thresholds)
    }

    fn of(&self, measure: &str) -> f64 {
        self.per_measure
            .get(measure)
            .copied()
            .unwrap_or(self.default)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Regression,
    Improvement,
    Unchanged,
    /// In BASE only.
    Missing,
    /// In NEW only.
    New,
}

#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    pub benchmark: String,
    pub measure: String,
    pub verdict: Verdict,
    pub base: Option<Metric>,
    pub new: Option<Metric>,
    /// `(new - base) / base` in percent; absent if undefined (zero base).
    pub change_pct: Option<f64>,
    pub threshold_pct: f64,
}

fn judge(name: &str, base: Metric, new: Metric, threshold_pct: f64) -> (Verdict, Option<f64>) {
    let delta = new.value - base.value;
    let change_pct = (base.value != 0.0).then(|| delta / base.value.abs() * 100.0);
    let Some(info) = measure_info(name) else {
        // No better direction is known, so it can only ever be informational.
        return (Verdict::Unchanged, change_pct);
    };
    // From zero, any change is infinitely large relative to the base: a first error or a
    // first lost message must not pass because the percentage is undefined.
    let beyond_threshold = match change_pct {
        Some(pct) => pct.abs() > threshold_pct,
        None => delta != 0.0,
    };
    if !beyond_threshold || delta.abs() < info.noise_floor || intervals_overlap(base, new) {
        return (Verdict::Unchanged, change_pct);
    }
    let worse = match info.better {
        Better::Lower => delta > 0.0,
        Better::Higher => delta < 0.0,
    };
    let verdict = if worse {
        Verdict::Regression
    } else {
        Verdict::Improvement
    };
    (verdict, change_pct)
}

/// `false` unless both sides carry complete bounds.
fn intervals_overlap(a: Metric, b: Metric) -> bool {
    match (a.lower_value, a.upper_value, b.lower_value, b.upper_value) {
        (Some(a_low), Some(a_high), Some(b_low), Some(b_high)) => {
            a_low <= b_high && b_low <= a_high
        }
        _ => false,
    }
}

fn compare(
    base: &Envelope,
    new: &Envelope,
    thresholds: &Thresholds,
    filter: Option<&Regex>,
) -> Vec<Comparison> {
    let keys: BTreeSet<(&String, &String)> = [base, new]
        .into_iter()
        .flat_map(|e| &e.bmf)
        .filter(|(name, _)| filter.is_none_or(|f| f.is_match(name)))
        .flat_map(|(name, measures)| measures.keys().map(move |m| (name, m)))
        .collect();
    let lookup = |e: &Envelope, name: &String, measure: &String| {
        e.bmf.get(name).and_then(|m| m.get(measure)).copied()
    };
    keys.into_iter()
        .map(|(name, measure)| {
            let (a, b) = (lookup(base, name, measure), lookup(new, name, measure));
            let threshold_pct = thresholds.of(measure);
            let (verdict, change_pct) = match (a, b) {
                (Some(a), Some(b)) => judge(measure, a, b, threshold_pct),
                (Some(_), None) => (Verdict::Missing, None),
                _ => (Verdict::New, None),
            };
            Comparison {
                benchmark: name.clone(),
                measure: measure.clone(),
                verdict,
                base: a,
                new: b,
                change_pct,
                threshold_pct,
            }
        })
        .collect()
}

/// `host.meta` keys that describe the simulated or physical machine. Other keys (a
/// hostname, a ticket number) may differ between comparable runs.
const FINGERPRINT_META: [&str; 5] = ["hw", "disk", "net", "limits", "topology"];

fn fingerprint(envelope: &Envelope) -> BTreeMap<String, Value> {
    let mut features = envelope.build.features.clone();
    features.sort();
    let mut facts = BTreeMap::from([
        ("host.cpu_model".into(), json!(envelope.host.cpu_model)),
        (
            "host.cpus_logical".into(),
            json!(envelope.host.cpus_logical),
        ),
        ("host.virt".into(), json!(envelope.host.virt)),
        ("host.fs.type".into(), json!(envelope.host.fs.fs_type)),
        ("run.profile".into(), json!(envelope.run.profile)),
        ("build.features".into(), json!(features)),
        (
            "build.cargo_profile".into(),
            json!(envelope.build.cargo_profile),
        ),
    ]);
    for key in FINGERPRINT_META {
        if let Some(value) = envelope.host.meta.get(key) {
            facts.insert(format!("host.meta.{key}"), value.clone());
        }
    }
    facts
}

/// `(fact, base value, new value)` for everything that differs.
fn fingerprint_mismatches(base: &Envelope, new: &Envelope) -> Vec<(String, Value, Value)> {
    let (a, b) = (fingerprint(base), fingerprint(new));
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|key| a.get(*key) != b.get(*key))
        .map(|key| {
            let value = |map: &BTreeMap<String, Value>| map.get(key).cloned().unwrap_or_default();
            (key.clone(), value(&a), value(&b))
        })
        .collect()
}

/// Prints the comparison and returns the process exit code.
pub fn run(args: &CompareArgs) -> Result<u8> {
    let thresholds = Thresholds::parse(&args.threshold)?;
    let filter = args.filter.as_deref().map(Regex::new).transpose()?;
    let (base, new) = (Envelope::read(&args.base)?, Envelope::read(&args.new)?);

    let mismatches = fingerprint_mismatches(&base, &new);
    if !mismatches.is_empty() {
        let severity = if args.allow_host_mismatch {
            "warning"
        } else {
            "error"
        };
        eprintln!("{severity}: the results were not produced under the same conditions:");
        for (fact, a, b) in &mismatches {
            eprintln!("  {fact}: {a} != {b}");
        }
        if !args.allow_host_mismatch {
            eprintln!("pass --allow-host-mismatch to compare them anyway");
            return Ok(2);
        }
    }

    let comparisons = compare(&base, &new, &thresholds, filter.as_ref());
    if comparisons.is_empty() {
        return Err("nothing to compare: no benchmark matches".into());
    }
    let count = |v: Verdict| comparisons.iter().filter(|c| c.verdict == v).count();
    let failed = match args.fail_on {
        FailOn::Regression => count(Verdict::Regression) > 0,
        FailOn::Missing => count(Verdict::Regression) + count(Verdict::Missing) > 0,
        FailOn::None => false,
    };
    match args.format {
        CompareFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "failed": failed,
                "host_mismatches": mismatches.iter().map(|(fact, a, b)|
                    json!({ "fact": fact, "base": a, "new": b })).collect::<Vec<_>>(),
                "comparisons": comparisons,
            }))?
        ),
        format => print!(
            "{}",
            render(&comparisons, format == CompareFormat::Markdown)
        ),
    }
    Ok(u8::from(failed))
}

fn render(comparisons: &[Comparison], markdown: bool) -> String {
    let mut out = String::new();
    let mut summary = Vec::new();
    for (verdict, title) in [
        (Verdict::Regression, "regressions"),
        (Verdict::Improvement, "improvements"),
        (Verdict::Unchanged, "unchanged"),
        (Verdict::Missing, "missing"),
        (Verdict::New, "new"),
    ] {
        let rows: Vec<&Comparison> = comparisons
            .iter()
            .filter(|c| c.verdict == verdict)
            .collect();
        summary.push(format!("{} {title}", rows.len()));
        if rows.is_empty() {
            continue;
        }
        let mut table = Table::new(&[
            ("benchmark", Align::Left),
            ("measure", Align::Left),
            ("base", Align::Right),
            ("new", Align::Right),
            ("change", Align::Right),
            ("threshold", Align::Right),
        ]);
        for row in rows {
            let show = |m: Option<Metric>| {
                m.map_or("-".to_string(), |m| format_value(&row.measure, m.value))
            };
            table.row(vec![
                row.benchmark.clone(),
                row.measure.clone(),
                show(row.base),
                show(row.new),
                row.change_pct
                    .map_or("-".to_string(), |pct| format!("{pct:+.1}%")),
                format!("{}%", row.threshold_pct),
            ]);
        }
        let heading = if markdown { "### " } else { "" };
        out.push_str(&format!("{heading}{title}\n\n"));
        out.push_str(&table.render(markdown));
        out.push('\n');
    }
    out.push_str(&summary.join(", "));
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::GlobalArgs;

    fn envelope(metrics: &[(&str, &str, Metric)]) -> Envelope {
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        for (name, measure, metric) in metrics {
            envelope.set(name, measure, *metric);
        }
        envelope
    }

    fn verdict(measure: &str, base: Metric, new: Metric) -> Verdict {
        judge(measure, base, new, 10.0).0
    }

    #[test]
    fn direction_threshold_and_intervals() {
        let m = Metric::new;
        assert_eq!(verdict("latency", m(100.0), m(100.0)), Verdict::Unchanged);
        assert_eq!(verdict("latency", m(100.0), m(109.0)), Verdict::Unchanged);
        assert_eq!(verdict("latency", m(100.0), m(120.0)), Verdict::Regression);
        assert_eq!(verdict("latency", m(100.0), m(80.0)), Verdict::Improvement);
        assert_eq!(
            verdict("throughput", m(100.0), m(80.0)),
            Verdict::Regression
        );
        assert_eq!(
            verdict("throughput", m(100.0), m(120.0)),
            Verdict::Improvement
        );
        let wide = Metric::with_bounds;
        assert_eq!(
            verdict(
                "latency",
                wide(100.0, 80.0, 125.0),
                wide(120.0, 100.0, 140.0)
            ),
            Verdict::Unchanged,
            "overlapping intervals"
        );
        assert_eq!(
            verdict(
                "latency",
                wide(100.0, 99.0, 101.0),
                wide(120.0, 119.0, 121.0)
            ),
            Verdict::Regression
        );
        assert_eq!(
            verdict("latency", wide(100.0, 80.0, 125.0), m(120.0)),
            Verdict::Regression,
            "bounds on one side only do not protect"
        );
    }

    #[test]
    fn zero_base_and_noise_floor() {
        let m = Metric::new;
        assert_eq!(verdict("errors", m(0.0), m(0.0)), Verdict::Unchanged);
        assert_eq!(verdict("errors", m(0.0), m(1.0)), Verdict::Regression);
        assert_eq!(verdict("loss", m(0.0), m(0.01)), Verdict::Regression);
        assert_eq!(verdict("loss", m(0.5), m(0.0)), Verdict::Improvement);
        assert_eq!(verdict("cpu-sys", m(0.01), m(0.02)), Verdict::Unchanged);
        assert_eq!(verdict("cpu-sys", m(1.0), m(2.0)), Verdict::Regression);
        assert_eq!(verdict("made-up", m(1.0), m(9.0)), Verdict::Unchanged);
    }

    #[test]
    fn missing_and_new() {
        let m = Metric::new(1.0);
        let base = envelope(&[("a", "latency", m), ("b", "latency", m)]);
        let new = envelope(&[("b", "latency", m), ("c", "latency", m)]);
        let thresholds = Thresholds::parse(&[]).unwrap();
        let verdicts: Vec<_> = compare(&base, &new, &thresholds, None)
            .into_iter()
            .map(|c| c.verdict)
            .collect();
        assert_eq!(
            verdicts,
            [Verdict::Missing, Verdict::Unchanged, Verdict::New]
        );
        let only_b = Regex::new("^b$").unwrap();
        assert_eq!(compare(&base, &new, &thresholds, Some(&only_b)).len(), 1);
    }

    #[test]
    fn threshold_syntax() {
        let parse = |specs: &[&str]| {
            Thresholds::parse(&specs.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(parse(&[]).unwrap().of("latency"), 10.0);
        let t = parse(&["5%", "instructions=2%,alloc-bytes=5", "latency=20%"]).unwrap();
        assert_eq!(t.of("throughput"), 5.0);
        assert_eq!(t.of("instructions"), 2.0);
        assert_eq!(t.of("alloc-bytes"), 5.0);
        assert_eq!(t.of("latency"), 20.0);
        assert!(parse(&["fast"]).is_err());
        assert!(parse(&["-3%"]).is_err());
        assert!(parse(&["latancy=3%"]).is_err());
    }

    #[test]
    fn fingerprint_covers_machine_but_not_free_form_meta() {
        let base = envelope(&[]);
        let mut new = base.clone();
        new.run.label = "other".to_string();
        new.host.meta.insert("ticket".to_string(), json!("42"));
        assert!(fingerprint_mismatches(&base, &new).is_empty());
        new.host.meta.insert("disk".to_string(), json!("sdcard"));
        new.host.cpus_logical += 1;
        let facts: Vec<_> = fingerprint_mismatches(&base, &new)
            .into_iter()
            .map(|(fact, ..)| fact)
            .collect();
        assert_eq!(facts, ["host.cpus_logical", "host.meta.disk"]);
    }

    #[test]
    fn exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, envelope: &Envelope| {
            let path = dir.path().join(name);
            envelope.write(&path).unwrap();
            path
        };
        let base = envelope(&[("a", "latency", Metric::new(100.0))]);
        let mut slower = base.clone();
        slower.set("a", "latency", Metric::new(150.0));
        let mut empty = base.clone();
        empty.bmf.clear();
        empty.set("z", "latency", Metric::new(1.0));
        let mut elsewhere = base.clone();
        elsewhere.host.virt = "elsewhere".to_string();

        let base = write("base.json", &base);
        let code = |new: &PathBuf, fail_on, allow_host_mismatch| {
            run(&CompareArgs {
                base: base.clone(),
                new: new.clone(),
                threshold: vec![],
                fail_on,
                filter: None,
                format: CompareFormat::Text,
                allow_host_mismatch,
            })
            .unwrap()
        };
        let slower = write("slower.json", &slower);
        let empty = write("empty.json", &empty);
        let elsewhere = write("elsewhere.json", &elsewhere);
        assert_eq!(code(&base, FailOn::Regression, false), 0);
        assert_eq!(code(&slower, FailOn::Regression, false), 1);
        assert_eq!(code(&slower, FailOn::None, false), 0);
        assert_eq!(code(&empty, FailOn::Regression, false), 0);
        assert_eq!(code(&empty, FailOn::Missing, false), 1);
        assert_eq!(code(&elsewhere, FailOn::Regression, false), 2);
        assert_eq!(code(&elsewhere, FailOn::Regression, true), 0);
    }
}
