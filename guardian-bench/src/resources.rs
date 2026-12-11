//! Resource usage of this process, sampled from `/proc/self`.

use crate::envelope::{Envelope, Metric, measure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Ticks per second in `/proc/*/stat`. This is the kernel's userspace ABI constant
/// `USER_HZ`, 100 on every architecture Rust supports; it is unrelated to `CONFIG_HZ`.
const USER_HZ: f64 = 100.0;

/// Longest time series kept in a result; beyond it every other sample is dropped and the
/// period doubles, so long runs stay readable.
const MAX_SAMPLES: usize = 600;

/// Cumulative counters of the process. Fields are zero where procfs is unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub cpu_user_s: f64,
    pub cpu_sys_s: f64,
    pub rss_bytes: u64,
    pub rss_peak_bytes: u64,
    /// Bytes the process caused to be fetched from, and sent to, the storage layer
    /// (not page-cache hits). Always zero on tmpfs.
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
}

impl Snapshot {
    pub fn now() -> Self {
        let read = |path| std::fs::read_to_string(path).unwrap_or_default();
        Self::parse(
            &read("/proc/self/stat"),
            &read("/proc/self/status"),
            &read("/proc/self/io"),
        )
    }

    fn parse(stat: &str, status: &str, io: &str) -> Self {
        // The command name (field 2) may contain spaces and parentheses; counting starts
        // after the last `)`, which puts utime and stime at offsets 11 and 12.
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map_or("", |(_, rest)| rest)
            .split_whitespace()
            .collect();
        let ticks = |i: usize| {
            fields
                .get(i)
                .and_then(|f| f.parse::<f64>().ok())
                .unwrap_or(0.0)
                / USER_HZ
        };
        let field = |text: &str, name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
                .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
        };
        Self {
            cpu_user_s: ticks(11),
            cpu_sys_s: ticks(12),
            rss_bytes: field(status, "VmRSS") * 1024,
            rss_peak_bytes: field(status, "VmHWM") * 1024,
            disk_read_bytes: field(io, "read_bytes"),
            disk_write_bytes: field(io, "write_bytes"),
        }
    }
}

/// Resource usage between two points in time.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub cpu_user_s: f64,
    pub cpu_sys_s: f64,
    pub rss_peak_bytes: u64,
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
    pub period: Duration,
    /// Milliseconds since the start, with the counters at that moment.
    samples: Vec<(u64, Snapshot)>,
}

impl Usage {
    pub fn record(&self, envelope: &mut Envelope, benchmark: &str) {
        for (name, value) in [
            (measure::RSS_PEAK, self.rss_peak_bytes as f64),
            (measure::CPU_USER, self.cpu_user_s),
            (measure::CPU_SYS, self.cpu_sys_s),
            (measure::DISK_READ_BYTES, self.disk_read_bytes as f64),
            (measure::DISK_WRITE_BYTES, self.disk_write_bytes as f64),
        ] {
            envelope.set(benchmark, name, Metric::new(value));
        }
    }

    pub fn series(&self) -> Value {
        json!({
            "period_ms": self.period.as_millis() as u64,
            "columns": ["elapsed_ms", "rss_bytes", "cpu_user_s", "cpu_sys_s",
                        "disk_read_bytes", "disk_write_bytes"],
            "rows": self.samples.iter().map(|(ms, s)| json!([
                ms, s.rss_bytes, s.cpu_user_s, s.cpu_sys_s, s.disk_read_bytes, s.disk_write_bytes
            ])).collect::<Vec<_>>(),
        })
    }
}

/// Samples the process from its own thread. A thread rather than a tokio task, because
/// the runtime is exactly what is saturated during a run.
pub struct Sampler {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<Usage>,
}

impl Sampler {
    pub fn start(period: Duration) -> Self {
        let (stop, stopped) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("gdb-bench-sampler".to_string())
            .spawn(move || sample_until_stopped(period.max(Duration::from_millis(1)), &stopped))
            .expect("failed to spawn the resource sampler thread");
        Self { stop, thread }
    }

    pub fn stop(self) -> Usage {
        let _ = self.stop.send(());
        self.thread.join().unwrap_or_default()
    }
}

fn sample_until_stopped(mut period: Duration, stopped: &mpsc::Receiver<()>) -> Usage {
    // Resets the kernel's high-water mark, so the peak covers this run and not the load
    // phase before it. Where that is not permitted the sampled maximum has to do.
    let reset = std::fs::write("/proc/self/clear_refs", "5").is_ok();
    let start = Instant::now();
    let first = Snapshot::now();
    let mut samples = vec![(0, first)];
    let last = loop {
        let done = !matches!(stopped.recv_timeout(period), Err(RecvTimeoutError::Timeout));
        let snapshot = Snapshot::now();
        samples.push((start.elapsed().as_millis() as u64, snapshot));
        if done {
            break snapshot;
        }
        if samples.len() >= MAX_SAMPLES {
            let mut index = 0;
            samples.retain(|_| {
                index += 1;
                index % 2 == 1
            });
            period *= 2;
        }
    };
    let sampled_peak = samples.iter().map(|(_, s)| s.rss_bytes).max().unwrap_or(0);
    Usage {
        cpu_user_s: (last.cpu_user_s - first.cpu_user_s).max(0.0),
        cpu_sys_s: (last.cpu_sys_s - first.cpu_sys_s).max(0.0),
        rss_peak_bytes: if reset {
            sampled_peak.max(last.rss_peak_bytes)
        } else {
            sampled_peak
        },
        disk_read_bytes: last.disk_read_bytes.saturating_sub(first.disk_read_bytes),
        disk_write_bytes: last.disk_write_bytes.saturating_sub(first.disk_write_bytes),
        period,
        samples,
    }
}

/// Allocated size of a directory tree in bytes (`du`, not the sum of file lengths:
/// databases preallocate sparse files).
pub fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) => allocated(&meta),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(unix)]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stat_with_hostile_command_name() {
        let stat = "42 (a) b (c) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0";
        let status = "Name:\tx\nVmHWM:\t  200 kB\nVmRSS:\t  100 kB\n";
        let io = "rchar: 9\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 1\n";
        assert_eq!(
            Snapshot::parse(stat, status, io),
            Snapshot {
                cpu_user_s: 2.5,
                cpu_sys_s: 0.5,
                rss_bytes: 102_400,
                rss_peak_bytes: 204_800,
                disk_read_bytes: 4096,
                disk_write_bytes: 8192,
            }
        );
    }

    #[test]
    fn sampler_returns_without_waiting_for_the_period() {
        let start = Instant::now();
        let usage = Sampler::start(Duration::from_secs(60)).stop();
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(usage.samples.len(), 2);
    }

    #[test]
    fn dir_size_descends() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/file"), vec![1u8; 100_000]).unwrap();
        assert!(dir_size(dir.path()) >= 90_000);
        assert_eq!(dir_size(&dir.path().join("missing")), 0);
    }
}
