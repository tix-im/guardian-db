//! Smoke test of the workloads on stores that exist only in this fork.
#![cfg(feature = "fork-stores")]

use guardian_bench::envelope::Envelope;
use std::process::Command;

#[test]
fn graph_and_vector_workloads() {
    let dir = tempfile::tempdir().unwrap();
    let mix = "custom:r=1,u=1,i=1,s=1,d=1";
    for kind in ["graph", "vector"] {
        let out = dir.path().join(format!("{kind}.json"));
        let output = Command::new(env!("CARGO_BIN_EXE_guardian-bench"))
            .args(["--profile", "smoke", "--data-dir"])
            .arg(dir.path().join("data"))
            .arg("--out")
            .arg(&out)
            .args(["workload", kind, "--mix", mix, "--clients", "2"])
            .args(["--records", "10", "--ops", "40"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{kind}: {stderr}");
        let envelope = Envelope::read(&out).unwrap();
        let name = format!("workload/{kind}/{mix}/c2");
        assert_eq!(envelope.bmf[&name]["errors"].value, 0.0, "{stderr}");
        assert_eq!(envelope.details[&name]["completed"], 40);
    }
}
