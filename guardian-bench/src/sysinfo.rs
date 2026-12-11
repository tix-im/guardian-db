//! Facts about the machine a benchmark ran on, read from procfs and sysfs.
//!
//! Every probe degrades to `"unknown"` or zero instead of failing: an odd container or a
//! non-Linux host must not prevent a run.

use crate::common::knobs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub kernel: String,
    pub os: String,
    pub virt: String,
    pub cpu_model: String,
    pub cpus_logical: usize,
    pub mem_total_bytes: u64,
    pub tokio_workers: usize,
    pub fs: FsInfo,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

/// The filesystem holding the benchmark data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsInfo {
    pub path: String,
    #[serde(rename = "type")]
    pub fs_type: String,
    pub device: String,
    pub opts: String,
}

impl HostInfo {
    pub fn capture(data_dir: &Path, meta: Map<String, Value>) -> Self {
        let cpuinfo = read("/proc/cpuinfo");
        Self {
            kernel: first_line("/proc/sys/kernel/osrelease"),
            os: os_name(),
            virt: virtualization(&cpuinfo),
            cpu_model: cpu_model(&cpuinfo),
            cpus_logical: std::thread::available_parallelism().map_or(0, |n| n.get()),
            mem_total_bytes: meminfo_total(&read("/proc/meminfo")),
            tokio_workers: knobs::workers(),
            fs: FsInfo::of(data_dir),
            meta,
        }
    }
}

impl FsInfo {
    fn of(path: &Path) -> Self {
        let resolved = existing_ancestor(path);
        mount_of(&read("/proc/self/mountinfo"), &resolved).map_or_else(
            || Self {
                path: path.display().to_string(),
                fs_type: UNKNOWN.to_string(),
                device: UNKNOWN.to_string(),
                opts: String::new(),
            },
            |(fs_type, device, opts)| Self {
                path: path.display().to_string(),
                fs_type,
                device,
                opts,
            },
        )
    }
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn first_line(path: &str) -> String {
    match read(path).lines().next().map(str::trim) {
        Some(line) if !line.is_empty() => line.to_string(),
        _ => UNKNOWN.to_string(),
    }
}

/// Trimmed stdout of a helper program, or `None` if it is missing or printed nothing.
/// The exit status is ignored on purpose: `systemd-detect-virt` exits 1 for `none`.
pub fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn os_name() -> String {
    read("/etc/os-release")
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|name| name.trim_matches('"').to_string())
        .unwrap_or_else(|| std::env::consts::OS.to_string())
}

fn cpu_model(cpuinfo: &str) -> String {
    let field = |name: &str| {
        cpuinfo.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    };
    // ARM kernels have no `model name`.
    field("model name")
        .or_else(|| field("Model"))
        .or_else(|| field("Hardware"))
        .unwrap_or_else(|| UNKNOWN.to_string())
}

fn meminfo_total(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

fn virtualization(cpuinfo: &str) -> String {
    if let Some(virt) = command_stdout("systemd-detect-virt", &[]) {
        return virt;
    }
    if let Some(kind) = read("/sys/hypervisor/type").lines().next() {
        return kind.trim().to_string();
    }
    let hypervisor = cpuinfo
        .lines()
        .any(|l| l.starts_with("flags") && l.split_whitespace().any(|f| f == "hypervisor"));
    if !hypervisor {
        return "none".to_string();
    }
    let vendor = read("/sys/class/dmi/id/sys_vendor").to_lowercase();
    let product = read("/sys/class/dmi/id/product_name").to_lowercase();
    if vendor.contains("qemu") || product.contains("kvm") {
        // DMI cannot tell KVM from plain emulation, but only KVM offers its clock.
        let clocks = read("/sys/devices/system/clocksource/clocksource0/available_clocksource");
        if clocks.contains("kvm-clock") {
            "kvm"
        } else {
            "qemu"
        }
    } else if vendor.contains("vmware") {
        "vmware"
    } else if vendor.contains("microsoft") {
        "microsoft"
    } else if vendor.contains("innotek") {
        "oracle"
    } else {
        "vm-other"
    }
    .to_string()
}

/// The closest existing ancestor, canonicalised: the data directory usually does not
/// exist yet when the host is described.
fn existing_ancestor(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute
        .ancestors()
        .find_map(|p| p.canonicalize().ok())
        .unwrap_or(absolute)
}

/// `(type, device, options)` of the mount containing `path`.
fn mount_of(mountinfo: &str, path: &Path) -> Option<(String, String, String)> {
    let mut best: Option<(usize, (String, String, String))> = None;
    for line in mountinfo.lines() {
        // `36 35 98:0 /root /mnt rw,noatime shared:1 - ext4 /dev/sda1 rw,errors=continue`
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left: Vec<&str> = left.split(' ').collect();
        let right: Vec<&str> = right.split(' ').collect();
        let (Some(mount_point), Some(opts)) = (left.get(4), left.get(5)) else {
            continue;
        };
        let (Some(fs_type), Some(device)) = (right.first(), right.get(1)) else {
            continue;
        };
        let mount_point = PathBuf::from(unescape_octal(mount_point));
        if !path.starts_with(&mount_point) {
            continue;
        }
        let depth = mount_point.components().count();
        // `>=`: for stacked mounts on one directory the last line is the visible one.
        if best.as_ref().is_none_or(|(d, _)| depth >= *d) {
            best = Some((
                depth,
                (
                    fs_type.to_string(),
                    unescape_octal(device),
                    opts.to_string(),
                ),
            ));
        }
    }
    best.map(|(_, info)| info)
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo`.
fn unescape_octal(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let code = (bytes[i] == b'\\')
            .then(|| text.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        if let Some(code) = code {
            out.push(code);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/root rw
30 22 0:25 / /tmp rw,nosuid shared:5 - tmpfs tmpfs rw,size=1g
31 22 253:0 / /bench rw,noatime - xfs /dev/mapper/bench rw
32 31 253:1 / /bench/with\\040space rw - btrfs /dev/vdb rw
33 31 253:2 / /bench ro,noatime - ext4 /dev/mapper/over rw
";

    #[test]
    fn picks_the_deepest_and_latest_mount() {
        let fs = |p: &str| mount_of(MOUNTS, Path::new(p)).unwrap();
        assert_eq!(fs("/home/x").0, "ext4");
        assert_eq!(fs("/tmp/a/b").0, "tmpfs");
        assert_eq!(fs("/tmpfoo").0, "ext4");
        assert_eq!(
            fs("/bench/data"),
            (
                "ext4".to_string(),
                "/dev/mapper/over".to_string(),
                "ro,noatime".to_string()
            )
        );
        assert_eq!(fs("/bench/with space/x").0, "btrfs");
    }

    #[test]
    fn parses_proc_files() {
        assert_eq!(meminfo_total("MemTotal:       16 kB\nMemFree: 1 kB"), 16384);
        assert_eq!(cpu_model("processor\t: 0\nmodel name\t: Foo 9\n"), "Foo 9");
        assert_eq!(cpu_model(""), UNKNOWN);
    }
}
