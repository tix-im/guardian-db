//! Runs the built binary the way scripts do: arguments in, envelope and exit code out.

use guardian_bench::envelope::Envelope;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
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

fn value(envelope: &Envelope, benchmark: &str, measure: &str) -> f64 {
    envelope
        .bmf
        .get(benchmark)
        .and_then(|m| m.get(measure))
        .unwrap_or_else(|| panic!("no {measure} for {benchmark} in {:?}", envelope.bmf))
        .value
}

fn names(envelope: &Envelope) -> Vec<&str> {
    envelope.bmf.keys().map(String::as_str).collect()
}

/// The invariants of any successful workload result.
fn check_workload(envelope: &Envelope, benchmark: &str, ops: u64) {
    let get = |measure: &str| value(envelope, benchmark, measure);
    assert_eq!(get("errors"), 0.0, "{:?}", envelope.details[benchmark]);
    assert!(get("throughput") > 0.0);
    assert!(get("latency-p50") <= get("latency-p95"));
    assert!(get("latency-p95") <= get("latency-p99"));
    assert!(get("latency-p99") <= get("latency-max"));
    assert!(get("rss-peak") > 0.0 || !cfg!(target_os = "linux"));
    assert_eq!(envelope.details[benchmark]["completed"], ops);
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

#[test]
fn workload_noop() {
    let bench = Bench::new();
    let envelope = bench.assert_ok(&["workload", "noop", "--ops", "5000", "--clients", "1,3"]);
    assert_eq!(
        names(&envelope),
        [
            "workload/noop/a/c1",
            "workload/noop/a/c3",
            "workload/noop/load"
        ]
    );
    check_workload(&envelope, "workload/noop/a/c1", 5000);
    check_workload(&envelope, "workload/noop/a/c3", 5000);
}

#[test]
fn workload_kv_with_every_operation() {
    let bench = Bench::new();
    let mix = "custom:r=2,u=1,i=1,s=1,d=1";
    let args = ["--records", "20", "--ops", "60", "--clients", "2"];
    let envelope = bench.assert_ok(&[&["workload", "kv", "--mix", mix], &args[..]].concat());
    let name = format!("workload/kv/{mix}/c2");
    check_workload(&envelope, &name, 60);
    check_workload(&envelope, "workload/kv/load", 20);
    assert!(value(&envelope, &name, "disk-size") > 0.0);
    assert_eq!(
        std::fs::read_dir(bench.data()).unwrap().count(),
        0,
        "run data is removed"
    );
}

#[test]
fn load_only_and_kept_data() {
    let bench = Bench::new();
    let load = ["workload", "document", "--mix", "load", "--records", "5"];
    let envelope = bench.assert_ok(&[&["--keep-data"], &load[..]].concat());
    assert_eq!(names(&envelope), ["workload/document/load"]);
    check_workload(&envelope, "workload/document/load", 5);
    assert_eq!(std::fs::read_dir(bench.data()).unwrap().count(), 1);
}

#[test]
fn workload_eventlog() {
    let bench = Bench::new();
    let args = ["workload", "eventlog", "--records", "10", "--ops", "30"];
    for mix in ["a", "d", "e", "f"] {
        let envelope = bench.assert_ok(&[&args[..], &["--mix", mix]].concat());
        check_workload(&envelope, &format!("workload/eventlog/{mix}/c1"), 30);
    }
}

#[cfg(feature = "sql")]
#[test]
fn workload_sql() {
    let bench = Bench::new();
    let mix = "custom:r=1,u=1,i=1,s=1,d=1";
    let args = ["--records", "20", "--ops", "50", "--clients", "2"];
    for kind in ["sql", "sql-replicated"] {
        let envelope = bench.assert_ok(&[&["workload", kind, "--mix", mix], &args[..]].concat());
        check_workload(&envelope, &format!("workload/{kind}/{mix}/c2"), 50);
    }
}

#[cfg(feature = "pgwire")]
#[test]
fn workload_pgwire() {
    let bench = Bench::new();
    let mix = "custom:r=1,u=1,i=1,s=1,d=1";
    let args = ["--records", "20", "--ops", "50", "--clients", "2"];
    let envelope = bench.assert_ok(&[&["workload", "pgwire", "--mix", mix], &args[..]].concat());
    check_workload(&envelope, &format!("workload/pgwire/{mix}/c2"), 50);
}

#[cfg(not(feature = "sql"))]
#[test]
fn missing_feature_is_explained() {
    let output = Bench::new().run(&["workload", "sql"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("without the cargo feature"), "{stderr}");
}

#[test]
fn p2p_local_propagation() {
    let bench = Bench::new();
    let envelope = bench.assert_ok(
        &[
            &["p2p", "local", "--store", "eventlog", "--nodes", "2"][..],
            &["--topology", "mesh", "--scenario", "propagation"],
            &["--count", "5"],
        ]
        .concat(),
    );
    let name = "p2p/eventlog/propagation/2nodes";
    assert_eq!(names(&envelope), [name]);
    assert_eq!(value(&envelope, name, "loss"), 0.0);
    assert!(value(&envelope, name, "latency-p50") > 0.0);
    let details = &envelope.details[name];
    assert_eq!(details["detection"], "event");
    assert_eq!(details["readers"][0]["latency"]["count"], 5);
    assert_eq!(details["clock"]["shared"], true);
}

#[test]
fn p2p_local_rejects_partition() {
    let args = ["p2p", "local", "--store", "kv", "--scenario", "partition"];
    let output = Bench::new().run(&args);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--partition-cmd"), "{stderr}");
}

/// A `p2p serve` process, killed if a test fails before stopping it.
struct Served {
    child: Child,
    ready: Value,
}

impl Served {
    fn start(bench: &Bench, index: usize) -> Self {
        let ready_file = bench.path(&format!("ready-{index}.json"));
        // Ephemeral ports: the ready file tells which ones were picked.
        let child = bench
            .command()
            .args(["p2p", "serve", "--port", "0", "--control", "127.0.0.1:0"])
            .arg("--ready-file")
            .arg(&ready_file)
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn p2p serve");
        let mut served = Self {
            child,
            ready: Value::Null,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready_file.exists() {
            assert!(
                served.child.try_wait().unwrap().is_none(),
                "p2p serve exited before it was ready"
            );
            assert!(Instant::now() < deadline, "p2p serve did not become ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Renamed into place, so it is complete as soon as it exists.
        served.ready = serde_json::from_slice(&std::fs::read(&ready_file).unwrap()).unwrap();
        served
    }

    fn control(&self) -> &str {
        self.ready["control"].as_str().unwrap()
    }

    fn wait(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("p2p serve did not exit");
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn p2p_serve_and_drive() {
    let bench = Bench::new();
    let mut peers = [Served::start(&bench, 0), Served::start(&bench, 1)];
    assert_eq!(peers[0].ready["pid"], peers[0].child.id());
    assert!(peers[0].ready["node_id"].is_string());
    let addr = peers[0].ready["addrs"][0].as_str().unwrap();
    assert!(addr.starts_with("127.0.0.1:"), "{addr}");

    let controls = format!("{},{}", peers[0].control(), peers[1].control());
    let drive = ["p2p", "drive", "--peers", &controls];

    let envelope = bench.assert_ok(
        &[
            &drive[..],
            &["--store", "eventlog", "--scenario", "propagation"],
            &["--count", "10", "--writer", "1"],
        ]
        .concat(),
    );
    let name = "p2p/eventlog/propagation/2nodes";
    assert_eq!(value(&envelope, name, "loss"), 0.0);
    let details = &envelope.details[name];
    assert_eq!(details["readers"][0]["peer"], 0);
    assert_eq!(details["clock"]["shared"], false);
    assert!(details["rtt_min_ns"].as_u64().unwrap() > 0);
    assert!(details["uncertainty_ns"].as_f64().unwrap() > 0.0);

    // The same peers again, through the partition code path, with commands that leave
    // marks instead of cutting anything.
    let marks = bench.path("marks");
    let mark = |text: &str| format!("echo {text} >> '{}'", marks.display());
    let (cut, heal) = (mark("cut"), mark("heal"));
    let envelope = bench.assert_ok(
        &[
            &drive[..],
            &["--store", "eventlog", "--scenario", "partition"],
            &["--partition-cmd", &cut, "--heal-cmd", &heal],
            &["--partition-secs", "1", "--rate", "5", "--shutdown-peers"],
        ]
        .concat(),
    );
    let name = "p2p/eventlog/partition/2nodes";
    assert_eq!(value(&envelope, name, "loss"), 0.0);
    assert!(value(&envelope, name, "convergence-time") >= 0.0);
    assert_eq!(std::fs::read_to_string(&marks).unwrap(), "cut\nheal\n");

    for peer in &mut peers {
        assert_eq!(peer.wait(), Some(0));
    }
}

#[cfg(unix)]
#[test]
fn p2p_serve_stops_on_sigterm() {
    let bench = Bench::new();
    let mut peer = Served::start(&bench, 0);
    let kill = format!("kill -TERM {}", peer.child.id());
    let killed = Command::new("sh").args(["-c", &kill]).status();
    assert!(killed.unwrap().success());
    assert_eq!(peer.wait(), Some(0));
    assert_eq!(std::fs::read_dir(bench.data()).unwrap().count(), 0);
}

#[test]
fn drive_failure_still_writes_the_envelope() {
    let bench = Bench::new();
    // Port 1 is reserved, so nothing listens there.
    let peers = "127.0.0.1:1,127.0.0.2:1";
    let (code, envelope, stderr) = bench.measure(
        &[
            &["p2p", "drive", "--peers", peers][..],
            &["--store", "kv", "--scenario", "convergence"],
        ]
        .concat(),
    );
    assert_eq!(code, 2);
    assert!(stderr.contains("cannot connect"), "{stderr}");
    assert!(envelope.details["p2p/kv/convergence/2nodes"]["error"].is_string());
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
        &["workload", "nothing"][..],
        &["workload", "noop", "--mix", "z"],
        &["workload", "noop", "--ops", "1", "--duration", "1s"],
        &["workload", "noop", "--mix", "load", "--ops", "1"],
        &["workload", "noop", "--records", "0"],
        &["collect"],
        &["merge"],
    ] {
        let output = bench.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
}
