//! Collecting gungraun (formerly iai-callgrind) summaries.
//!
//! With `GUNGRAUN_SAVE_SUMMARY=json`, gungraun 0.20 writes
//! `target/gungraun/<package>/<bench file>/<group>/<function>.<id>/summary.json`
//! (summary schema version 7). Counts are exact for a given binary, so they are stored
//! without bounds.

use crate::Result;
use crate::criterion::read_json;
use crate::envelope::{Envelope, Metric, measure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct Summary {
    version: String,
    /// `<bench file>::<group>::<function>`
    module_path: String,
    #[serde(default)]
    id: Option<String>,
    profiles: Vec<Profile>,
}

#[derive(Debug, Deserialize)]
struct Profile {
    tool: String,
    data: ProfileData,
}

#[derive(Debug, Deserialize)]
struct ProfileData {
    total: ProfileTotal,
}

#[derive(Debug, Deserialize)]
struct ProfileTotal {
    metrics: BTreeMap<String, MetricResult>,
}

#[derive(Debug, Deserialize)]
struct MetricResult {
    values: Values,
}

#[derive(Debug, Deserialize)]
struct Values {
    /// Absent when a metric only exists in the previous run gungraun compared with.
    #[serde(default)]
    new: Option<f64>,
}

const SUPPORTED_VERSION: &str = "7";

const MEASURES: [(&str, &str, &str); 4] = [
    ("Callgrind", "Ir", measure::INSTRUCTIONS),
    ("Callgrind", "EstimatedCycles", measure::ESTIMATED_CYCLES),
    ("DHAT", "TotalBytes", measure::ALLOC_BYTES),
    ("DHAT", "TotalBlocks", measure::ALLOC_COUNT),
];

/// Adds every `summary.json` under `home` to `envelope`, named
/// `callgrind/<bench file>/<group>/<function>[/<id>]`.
pub fn collect(home: &Path, envelope: &mut Envelope) -> Result<()> {
    if !home.is_dir() {
        return Err(format!("{} is not a directory", home.display()).into());
    }
    let mut found = 0;
    visit(home, envelope, &mut found)?;
    if found == 0 {
        return Err(format!(
            "no summary.json under {} (run the cg_* benches with GUNGRAUN_SAVE_SUMMARY=json)",
            home.display()
        )
        .into());
    }
    Ok(())
}

fn visit(dir: &Path, envelope: &mut Envelope, found: &mut usize) -> Result<()> {
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit(&path, envelope, found)?;
        } else if path.file_name().is_some_and(|n| n == "summary.json") {
            insert(&read_json(&path)?, envelope).map_err(|e| format!("{}: {e}", path.display()))?;
            *found += 1;
        }
    }
    Ok(())
}

fn insert(summary: &Summary, envelope: &mut Envelope) -> Result<()> {
    if summary.version != SUPPORTED_VERSION {
        return Err(format!(
            "unsupported gungraun summary version {}, expected {SUPPORTED_VERSION}",
            summary.version
        )
        .into());
    }
    let mut name = format!("callgrind/{}", summary.module_path.replace("::", "/"));
    if let Some(id) = &summary.id {
        name.push('/');
        name.push_str(id);
    }
    let mut all = serde_json::Map::new();
    for profile in &summary.profiles {
        let metrics = &profile.data.total.metrics;
        for (tool, metric, measure) in MEASURES {
            if profile.tool == tool
                && let Some(value) = metrics.get(metric).and_then(|m| m.values.new)
            {
                envelope.set(&name, measure, Metric::new(value));
            }
        }
        let counts: serde_json::Map<String, Value> = metrics
            .iter()
            .filter_map(|(key, metric)| Some((key.clone(), json!(metric.values.new?))))
            .collect();
        all.insert(profile.tool.to_lowercase(), Value::Object(counts));
    }
    if !envelope.bmf.contains_key(&name) {
        return Err(format!("no known metrics for `{name}`").into());
    }
    envelope.details.insert(
        name,
        json!({
            "kind": "callgrind",
            "params": { "module_path": summary.module_path, "id": summary.id },
            "metrics": all,
        }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::GlobalArgs;

    #[test]
    fn collects_fixture_tree() {
        let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gungraun");
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        collect(&home, &mut envelope).unwrap();
        let result = &envelope.bmf["callgrind/cg_demo/demo/serialize/small"];
        assert_eq!(result["instructions"].value, 12345.0);
        assert_eq!(result["estimated-cycles"].value, 20000.0);
        assert_eq!(result["alloc-bytes"].value, 4096.0);
        assert_eq!(result["alloc-count"].value, 7.0);
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn empty_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        assert!(collect(dir.path(), &mut envelope).is_err());
    }
}
