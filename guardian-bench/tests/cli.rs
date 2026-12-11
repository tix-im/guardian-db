//! Runs the built binary the way scripts do: arguments in, envelope and exit code out.

use guardian_bench::envelope::Envelope;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// A scratch directory that doubles as data root, with the binary set up to use it.
struct Bench(TempDir);

impl Bench {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("temp dir"))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn data(&self) -> PathBuf {
        self.path("data")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_guardian-bench"));
        command
            .args(["--profile", "smoke", "--data-dir"])
            .arg(self.data())
            .env("GUARDIANDB_BENCH_GIT_REV", "test-rev")
            .env_remove("GUARDIANDB_BENCH_PROFILE");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("run binary")
    }

    /// Runs with `--out` and returns the exit code, the envelope and stderr.
    fn measure(&self, args: &[&str]) -> (i32, Envelope, String) {
        let out = self.path("out.json");
        let output = self
            .command()
            .arg("--out")
            .arg(&out)
            .args(args)
            .output()
            .expect("run binary");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let envelope = Envelope::read(&out).unwrap_or_else(|e| panic!("{e}\n{stderr}"));
        (output.status.code().expect("exit code"), envelope, stderr)
    }

    fn assert_ok(&self, args: &[&str]) -> Envelope {
        let (code, envelope, stderr) = self.measure(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        envelope
    }
}

#[test]
fn env_describes_the_run() {
    let bench = Bench::new();
    let meta = bench.path("meta.json");
    std::fs::write(&meta, r#"{"hw": "sbc", "disk": "sdcard"}"#).unwrap();
    let envelope = bench.assert_ok(&[
        "--label",
        "a label",
        "--meta-file",
        meta.to_str().unwrap(),
        "--meta",
        "disk=nvme",
        "--workers",
        "3",
        "env",
    ]);
    assert_eq!(envelope.run.label, "a label");
    assert_eq!(envelope.run.profile, "smoke");
    assert_eq!(envelope.build.git_rev, "test-rev");
    assert_eq!(envelope.host.tokio_workers, 3);
    assert_eq!(envelope.host.meta["hw"], "sbc");
    assert_eq!(envelope.host.meta["disk"], "nvme", "--meta wins");
    assert!(envelope.bmf.is_empty());

    // Without --out the envelope itself is printed.
    let output = bench.run(&["env"]);
    let printed: Envelope = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(printed.schema, "guardian-bench/v1");
}

/// Stands in for a criterion bench executable.
#[cfg(unix)]
fn fake_bench(dir: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn criterion_run_collects_and_reports_failures() {
    let bench = Bench::new();
    let bins = bench.path("bins");
    std::fs::create_dir(&bins).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/criterion");
    let args_file = bench.path("args");
    let script = format!(
        "echo \"$@ $GUARDIANDB_BENCH_PROFILE\" > '{}'; cp -r '{}'/. \"$CRITERION_HOME\"",
        args_file.display(),
        fixtures.display()
    );
    fake_bench(&bins, "good", &script);
    fake_bench(&bins, "zz_bad", "exit 3");
    std::fs::write(bins.join("README"), "not executable").unwrap();
    let bins = bins.to_str().unwrap();

    let run = ["criterion", "run", "--bin-dir", bins];
    let selected = ["--bench", "good", "--filter", "demo", "--", "--extra"];
    let envelope = bench.assert_ok(&[&run[..], &selected].concat());
    assert_eq!(envelope.bmf.len(), 3);
    assert_eq!(envelope.details["demo/plain"]["bench"], "good");
    assert_eq!(
        std::fs::read_to_string(args_file).unwrap(),
        "--bench --noplot demo --extra smoke\n"
    );

    let (code, envelope, stderr) = bench.measure(&run);
    assert_eq!(code, 2);
    assert!(stderr.contains("zz_bad"), "{stderr}");
    assert_eq!(envelope.bmf.len(), 3, "results before the failure are kept");

    let output = bench.run(&[&run[..], &["--bench", "absent"]].concat());
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn collect_merge_compare_report() {
    let bench = Bench::new();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = |name: &str| bench.path(name).to_str().unwrap().to_string();
    let (a, b, merged) = (path("a.json"), path("b.json"), path("merged.json"));
    let code = |args: &[&str]| bench.run(args).status.code().unwrap();

    let criterion = fixtures.join("criterion").to_str().unwrap().to_string();
    let gungraun = fixtures.join("gungraun").to_str().unwrap().to_string();
    assert_eq!(
        code(&["collect", "--criterion-home", &criterion, "--out", &a]),
        0
    );
    assert_eq!(
        code(&["collect", "--callgrind-home", &gungraun, "--out", &b]),
        0
    );
    assert_eq!(code(&["merge", &a, &b, "--out", &merged]), 0);
    assert_eq!(Envelope::read(merged.as_ref()).unwrap().bmf.len(), 4);
    assert_eq!(code(&["merge", &a, &a, "--out", &merged]), 2);

    assert_eq!(code(&["compare", &a, &a]), 0);
    let mut slower = Envelope::read(a.as_ref()).unwrap();
    for measures in slower.bmf.values_mut() {
        let latency = measures.get_mut("latency").unwrap();
        latency.value *= 2.0;
        latency.lower_value = latency.lower_value.map(|v| v * 2.0);
        latency.upper_value = latency.upper_value.map(|v| v * 2.0);
    }
    let worse = path("worse.json");
    slower.write(worse.as_ref()).unwrap();
    assert_eq!(code(&["compare", &a, &worse]), 1);
    assert_eq!(code(&["compare", &worse, &a]), 0, "improvement");
    assert_eq!(
        code(&["compare", &a, &worse, "--threshold", "latency=150%"]),
        0
    );
    assert_eq!(code(&["compare", &a, "/nonexistent"]), 2);
    let json = bench.run(&["compare", &a, &worse, "--format", "json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["failed"], true);

    let report = bench.run(&["report", &a]);
    let report = String::from_utf8(report.stdout).unwrap();
    assert!(report.contains("| demo/hash/hash/64B |"), "{report}");
}

#[test]
fn usage_errors_exit_with_2() {
    let bench = Bench::new();
    for args in [
        &["nothing"][..],
        &["--profile", "huge", "env"],
        &["collect"],
        &["merge"],
    ] {
        let output = bench.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}
