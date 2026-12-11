//! `report`: human-readable tables.

use crate::Result;
use crate::compare::{Unit, measure_info};
use crate::envelope::{Envelope, measure};
use clap::{Args, ValueEnum};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct ReportArgs {
    #[arg(required = true, value_name = "FILE")]
    pub files: Vec<PathBuf>,
    #[arg(long, value_enum, default_value_t = ReportFormat::Markdown)]
    pub format: ReportFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    Markdown,
    Text,
}

pub fn run(args: &ReportArgs) -> Result<()> {
    for (i, path) in args.files.iter().enumerate() {
        let envelope = Envelope::read(path)?;
        if i > 0 {
            println!();
        }
        print!(
            "{}",
            render(&envelope, args.format == ReportFormat::Markdown)
        );
    }
    Ok(())
}

/// Column order; measures not listed follow alphabetically.
const COLUMNS: [&str; 21] = [
    measure::THROUGHPUT,
    measure::THROUGHPUT_BYTES,
    measure::CONVERGENCE_TIME,
    measure::LATENCY,
    measure::LATENCY_P50,
    measure::LATENCY_P95,
    measure::LATENCY_P99,
    measure::LATENCY_P999,
    measure::LATENCY_MAX,
    measure::LOSS,
    measure::ERRORS,
    measure::INSTRUCTIONS,
    measure::ESTIMATED_CYCLES,
    measure::ALLOC_BYTES,
    measure::ALLOC_COUNT,
    measure::RSS_PEAK,
    measure::CPU_USER,
    measure::CPU_SYS,
    measure::DISK_READ_BYTES,
    measure::DISK_WRITE_BYTES,
    measure::DISK_SIZE,
];

/// One header block plus a table per first path segment of the benchmark names.
pub fn render(envelope: &Envelope, markdown: bool) -> String {
    let heading = |level: usize, text: &str| {
        if markdown {
            format!("{} {text}\n\n", "#".repeat(level))
        } else {
            format!("{text}\n\n")
        }
    };
    let (run, build, host) = (&envelope.run, &envelope.build, &envelope.host);
    let title = if run.label.is_empty() {
        &run.id
    } else {
        &run.label
    };
    let mut out = heading(2, title);
    let mut facts = vec![
        format!("{}, profile {}", run.started_at, run.profile),
        format!(
            "guardian-db {} ({}), {}, {} build, features [{}]",
            build.version,
            build.git_rev.get(..12).unwrap_or(&build.git_rev),
            build.rustc,
            build.cargo_profile,
            build.features.join(", ")
        ),
        format!(
            "{}, {} logical CPUs, {} RAM, virt {}, kernel {}",
            host.cpu_model,
            host.cpus_logical,
            human_bytes(host.mem_total_bytes as f64),
            host.virt,
            host.kernel
        ),
        format!(
            "data on {} ({}, {}), {} tokio workers",
            host.fs.fs_type, host.fs.device, host.fs.opts, host.tokio_workers
        ),
    ];
    if !host.meta.is_empty() {
        let meta: Vec<String> = host
            .meta
            .iter()
            .map(|(k, v)| match v.as_str() {
                Some(text) => format!("{k}={text}"),
                None => format!("{k}={v}"),
            })
            .collect();
        facts.push(meta.join(", "));
    }
    for fact in facts {
        out.push_str(&format!("- {fact}\n"));
    }

    let mut groups: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for name in envelope.bmf.keys() {
        let group = name.split('/').next().unwrap_or(name);
        groups.entry(group).or_default().push(name);
    }
    for (group, names) in groups {
        let present: BTreeSet<&str> = names
            .iter()
            .flat_map(|name| envelope.bmf[*name].keys().map(String::as_str))
            .collect();
        let known = COLUMNS.iter().copied().filter(|c| present.contains(c));
        let unknown = present.iter().copied().filter(|c| !COLUMNS.contains(c));
        let columns: Vec<&str> = known.chain(unknown).collect();

        let mut header = vec![("benchmark", Align::Left)];
        header.extend(columns.iter().map(|c| (*c, Align::Right)));
        let mut table = Table::new(&header);
        for name in names {
            let measures = &envelope.bmf[name];
            let mut row = vec![name.clone()];
            row.extend(columns.iter().map(|column| {
                measures
                    .get(*column)
                    .map_or("-".to_string(), |m| format_value(column, m.value))
            }));
            table.row(row);
        }
        out.push('\n');
        out.push_str(&heading(3, group));
        out.push_str(&table.render(markdown));
    }
    out
}

/// A value in the unit of its measure.
pub fn format_value(measure: &str, value: f64) -> String {
    match measure_info(measure).map(|info| info.unit) {
        Some(Unit::Nanoseconds) => human_ns(value),
        Some(Unit::PerSecond) => format!("{} ops/s", human_count(value)),
        Some(Unit::BytesPerSecond) => format!("{}/s", human_bytes(value)),
        Some(Unit::Bytes) => human_bytes(value),
        Some(Unit::Seconds) => format!("{value:.2} s"),
        Some(Unit::Fraction) => format!("{:.2}%", value * 100.0),
        Some(Unit::Count) => human_count(value),
        None => format!("{value}"),
    }
}

/// Three significant digits are enough to read and few enough to line up.
fn scaled(value: f64, steps: &[(f64, &str)]) -> String {
    let (factor, unit) = steps
        .iter()
        .rev()
        .find(|(factor, _)| value.abs() >= *factor)
        .or(steps.first())
        .copied()
        .unwrap_or((1.0, ""));
    let scaled = value / factor;
    let digits = match scaled.abs() {
        v if v >= 100.0 => 0,
        v if v >= 10.0 => 1,
        _ => 2,
    };
    let separator = if unit.is_empty() || unit.len() == 1 && unit != "s" && unit != "B" {
        ""
    } else {
        " "
    };
    format!("{scaled:.digits$}{separator}{unit}")
}

fn human_ns(ns: f64) -> String {
    scaled(ns, &[(1.0, "ns"), (1e3, "µs"), (1e6, "ms"), (1e9, "s")])
}

fn human_bytes(bytes: f64) -> String {
    const KI: f64 = 1024.0;
    scaled(
        bytes,
        &[
            (1.0, "B"),
            (KI, "KiB"),
            (KI * KI, "MiB"),
            (KI * KI * KI, "GiB"),
        ],
    )
}

fn human_count(value: f64) -> String {
    if value.abs() < 10_000.0 && value.fract() == 0.0 {
        return format!("{value}");
    }
    scaled(value, &[(1.0, ""), (1e3, "k"), (1e6, "M"), (1e9, "G")])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// A table padded to equal column widths; with `markdown` it is also a valid Markdown
/// table.
pub struct Table {
    header: Vec<(String, Align)>,
    rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(header: &[(&str, Align)]) -> Self {
        Self {
            header: header.iter().map(|(h, a)| (h.to_string(), *a)).collect(),
            rows: Vec::new(),
        }
    }

    pub fn row(&mut self, cells: Vec<String>) {
        debug_assert_eq!(cells.len(), self.header.len());
        self.rows.push(cells);
    }

    pub fn render(&self, markdown: bool) -> String {
        let cell = |text: &str| {
            if markdown {
                text.replace('|', "\\|")
            } else {
                text.to_string()
            }
        };
        let header: Vec<String> = self.header.iter().map(|(h, _)| cell(h)).collect();
        let rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|row| row.iter().map(|c| cell(c)).collect())
            .collect();
        let widths: Vec<usize> = (0..header.len())
            .map(|i| {
                std::iter::once(&header)
                    .chain(&rows)
                    .map(|row| row[i].chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(3)
            })
            .collect();
        let line = |cells: &[String]| {
            let cells: Vec<String> = cells
                .iter()
                .zip(&widths)
                .zip(&self.header)
                .map(|((text, &width), (_, align))| match align {
                    Align::Left => format!("{text:<width$}"),
                    Align::Right => format!("{text:>width$}"),
                })
                .collect();
            if markdown {
                format!("| {} |\n", cells.join(" | "))
            } else {
                format!("{}\n", cells.join("  ").trim_end())
            }
        };
        let mut out = line(&header);
        let rule: Vec<String> = widths
            .iter()
            .zip(&self.header)
            .map(|(&width, (_, align))| match (markdown, align) {
                (true, Align::Right) => format!("{}:", "-".repeat(width - 1)),
                _ => "-".repeat(width),
            })
            .collect();
        out.push_str(&line(&rule));
        for row in &rows {
            out.push_str(&line(row));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::GlobalArgs;
    use crate::envelope::Metric;

    #[test]
    fn human_units() {
        for (measure, value, expected) in [
            ("latency", 12.34, "12.3 ns"),
            ("latency", 1234.0, "1.23 µs"),
            ("latency", 250e6, "250 ms"),
            ("convergence-time", 2.5e9, "2.50 s"),
            ("throughput", 150.0, "150 ops/s"),
            ("throughput", 123_456.0, "123k ops/s"),
            ("throughput-bytes", 3.0 * 1048576.0, "3.00 MiB/s"),
            ("rss-peak", 0.0, "0.00 B"),
            ("loss", 0.0125, "1.25%"),
            ("cpu-user", 1.234, "1.23 s"),
            ("errors", 3.0, "3"),
            ("instructions", 12_345_678.0, "12.3M"),
        ] {
            assert_eq!(format_value(measure, value), expected, "{measure}");
        }
    }

    #[test]
    fn groups_by_first_segment() {
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        envelope.set("workload/kv/a/c1", "throughput", Metric::new(1000.0));
        envelope.set("workload/kv/a/c4", "latency-p99", Metric::new(5.0));
        envelope.set("p2p/kv/propagation/2nodes", "loss", Metric::new(0.0));
        let text = render(&envelope, true);
        assert!(text.contains("### p2p\n\n| benchmark"), "{text}");
        assert!(text.contains("### workload\n\n| benchmark"), "{text}");
        assert!(
            text.contains("| workload/kv/a/c4 |          - |     5.00 ns |"),
            "{text}"
        );
    }

    #[test]
    fn markdown_escapes_pipes() {
        let mut table = Table::new(&[("a|b", Align::Left)]);
        table.row(vec!["x|y".to_string()]);
        assert_eq!(table.render(true), "| a\\|b |\n| ---- |\n| x\\|y |\n");
    }
}
