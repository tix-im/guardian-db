"""Shared half of every benchmark test script.

mk-bench-test.nix concatenates this file, `CFG = …` (the resolved scenario) and one file from
scenarios/, which defines `scenario()`. `bench_main` runs it between setup and export, so whatever
was measured before a failure is still delivered.

Failure policy: a failed measurement is recorded and the remaining cells still run; the test fails
at the end. An OOM kill in a memory-limited cell is a result, not a failure.
"""

import json
import os
import re
import shlex
import tarfile
import time
from collections.abc import Callable
from datetime import datetime, timezone
from pathlib import Path
from statistics import median, pstdev

RESULTS = "/bench/results"
DATA = "/bench/data"
SUITES = "/etc/guardian-bench/suites"

BOOT_TIMEOUT = 300
DISK_TIMEOUT = 600
FIO_TIMEOUT = 300
PEER_READY_TIMEOUT = 60
# Kept back from the global timeout: the driver kills everything when that expires, and results
# that were not exported by then are lost.
EXPORT_RESERVE = 90

NODES = {machine.name: machine for machine in machines_qemu}
# The runner holds a lock and owns the host; sandboxed builds may run side by side.
ON_RUNNER = "GUARDIAN_BENCH_RUNNER" in os.environ
REVS: dict[str, str] = json.loads(os.environ.get("GUARDIAN_BENCH_REVS", "{}"))
STARTED = time.monotonic()

RUN: dict = {
    "started_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
    "on_runner": ON_RUNNER,
    "revs": REVS,
    "pinning": {},
    "steps": [],
    "network": [],
    "notices": [],
    "failures": [],
}


def notice(message: str) -> None:
    log.warning(f"NOTICE: {message}")
    if message not in RUN["notices"]:
        RUN["notices"].append(message)


def failure(message: str) -> None:
    # Not log.error: in the test driver that one exits.
    log.warning(f"FAILURE: {message}")
    RUN["failures"].append(message)


def remaining() -> int:
    return int(CFG["globalTimeout"] - EXPORT_RESERVE - (time.monotonic() - STARTED))


# --- host ------------------------------------------------------------------------------------


def host_cpus() -> list[int]:
    """Usable host CPUs, one thread per physical core first."""
    allowed = sorted(os.sched_getaffinity(0))
    primary, siblings = [], []
    for cpu in allowed:
        path = Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list")
        first = int(re.split("[,-]", path.read_text())[0]) if path.exists() else cpu
        (primary if cpu == first or first not in allowed else siblings).append(cpu)
    return primary + siblings


def host_guard() -> None:
    wanted = sum(node["hw"]["cores"] for node in CFG["nodes"].values())
    usable = len(os.sched_getaffinity(0))
    if wanted > usable:
        message = f"{wanted} vCPUs on {usable} host CPUs"
        if not CFG["allowOversubscribe"]:
            raise RuntimeError(f"{message}: numbers would be meaningless (allowOversubscribe)")
        notice(f"oversubscribed: {message}")


def pin_vcpus() -> None:
    """Gives every vCPU thread a host CPU of its own."""
    if not ON_RUNNER:
        notice("vCPUs are not pinned (sandboxed run)")
        return
    cpus = host_cpus()
    wanted = sum(node["hw"]["cores"] for node in CFG["nodes"].values())
    # Leave the first two to the driver, QEMU's IO threads and vde_switch if there is room.
    if wanted + 2 <= len(cpus):
        cpus = cpus[2:]
    for name, machine in NODES.items():
        threads = [int(t) for t in re.findall(r"thread_id=(\d+)", machine.send_monitor_command("info cpus"))]
        if len(threads) != CFG["nodes"][name]["hw"]["cores"] or len(threads) > len(cpus):
            notice(f"{name}: cannot pin {len(threads)} vCPU threads")
            continue
        try:
            for thread in threads:
                os.sched_setaffinity(thread, {cpus[0]})
                RUN["pinning"].setdefault(name, []).append(cpus.pop(0))
        except OSError as error:
            notice(f"{name}: pinning failed: {error}")


# --- guest -----------------------------------------------------------------------------------


def prepare(m: QemuMachine) -> None:
    m.wait_for_unit("multi-user.target", timeout=BOOT_TIMEOUT)
    virt = m.execute("systemd-detect-virt")[1].strip()
    assert virt == "kvm", f"{m.name} runs under {virt}, not KVM"
    source = "/sys/devices/system/clocksource/clocksource0/current_clocksource"
    clock = m.succeed(f"cat {source}").strip()
    assert clock in ("kvm-clock", "tsc"), f"{m.name} uses the {clock} clocksource"
    m.succeed(f"mkdir -p {RESULTS} {DATA}", f"bench-sysinfo > {RESULTS}/guest.json")


def boot() -> None:
    host_guard()
    start_all()
    pin_vcpus()
    for m in NODES.values():
        prepare(m)


def fresh_disk(m: QemuMachine, disk: str) -> None:
    m.succeed(f"bench-disk setup {disk}", timeout=DISK_TIMEOUT)
    # The store is on 9p: read the driver back in so a run does not start with its page faults.
    m.succeed(
        "sync; echo 3 > /proc/sys/vm/drop_caches; "
        f"cat {SUITES}/*/bin/guardian-bench > /dev/null 2>&1 || true"
    )


def fio_baseline(m: QemuMachine, disk: str) -> None:
    out = f"{RESULTS}/{disk}/fio.json"
    runtime = 2 if CFG["profile"] == "smoke" else 10
    size = "64M" if CFG["profile"] == "smoke" else "256M"
    m.succeed(
        f"mkdir -p {RESULTS}/{disk}; "
        f"BENCH_FIO_RUNTIME={runtime} BENCH_FIO_SIZE={size} bench-disk fio {disk} > {out}",
        f"bench-sysinfo > {RESULTS}/{disk}/guest.json",
        timeout=FIO_TIMEOUT,
    )
    summary = json.loads(m.succeed(f"jq -c .measured {out}"))
    for job, values in summary.items():
        log.info(f"fio {m.name} {disk} {job}: {json.dumps(values)}")


def limit_properties(m: QemuMachine, limit: str) -> list[str]:
    device = m.succeed("bench-disk device").strip()
    properties = []
    for key, value in CFG["profiles"]["limits"].get(limit, {}).items():
        if "@DEV@" in value and not device:
            notice(f"limit {limit}: {key} has no effect on tmpfs")
            continue
        properties += ["-p", f"{key}={value.replace('@DEV@', device)}"]
    return properties


def driver_binary(variant: str) -> str:
    # Absolute on purpose: systemd-run resolves a bare name with the caller's PATH, not the unit's,
    # so a baseline run would silently execute the candidate.
    return f"{SUITES}/{variant}/bin/guardian-bench"


def service(m: QemuMachine, variant: str, limit: str, log_file: str) -> list[str]:
    """`systemd-run` arguments shared by everything that runs guardian-db code."""
    env = {
        "PATH": f"{SUITES}/{variant}/bin:/run/current-system/sw/bin",
        "TMPDIR": f"{DATA}/tmp",
        "GUARDIANDB_BENCH_DATA_DIR": DATA,
        "GUARDIANDB_BENCH_PROFILE": CFG["profile"],
        "GUARDIANDB_BENCH_GIT_REV": REVS.get(variant, "unknown"),
        "GUARDIANDB_BENCH_BUILD_PROFILE": "release",
    }
    arguments = ["systemd-run", "--collect"]
    arguments += [f"--setenv={key}={value}" for key, value in env.items()]
    # Output goes to a file: the virtio console is slow enough to show up in results.
    arguments += ["-p", f"StandardOutput=append:{log_file}", "-p", f"StandardError=append:{log_file}"]
    return arguments + limit_properties(m, limit)


def run_in(
    m: QemuMachine,
    tag: str,
    command: list[str],
    variant: str = "candidate",
    limit: str = "none",
    timeout: int = 1800,
    ok: tuple[int, ...] = (0,),
) -> bool:
    """Runs one measured command as a transient service; records and reports, never raises."""
    log_file = f"{RESULTS}/{tag}.log"
    timeout = min(timeout, remaining())
    if timeout <= 0:
        failure(f"{m.name} {tag}: skipped, out of time")
        return False
    m.succeed(f"mkdir -p {shlex.quote(os.path.dirname(log_file))}")
    wrapped = service(m, variant, limit, log_file)
    wrapped += ["--wait", "-p", f"RuntimeMaxSec={timeout}", "--", *command]
    started = time.monotonic()
    status, output = m.execute(f"{shlex.join(wrapped)} 2>&1", timeout=timeout + 60)
    result = re.search(r"Finished with result: (\S+)", output)
    step = {
        "node": m.name,
        "tag": tag,
        "variant": variant,
        "limit": limit,
        "command": command,
        "exit_status": status,
        "result": result.group(1) if result else "unknown",
        "seconds": round(time.monotonic() - started, 1),
        "unit": output.splitlines(),
    }
    RUN["steps"].append(step)
    log.info(f"{m.name} {tag}: {step['result']} (exit {status}) in {step['seconds']} s")
    if status in ok:
        return True
    tail = m.execute(f"tail -n 40 {shlex.quote(log_file)}")[1]
    memory_limited = "MemoryMax" in CFG["profiles"]["limits"].get(limit, {})
    if step["result"] == "oom-kill" and memory_limited:
        notice(f"{m.name} {tag}: killed at the memory limit of {limit}")
    else:
        failure(f"{m.name} {tag}: {step['result']} (exit {status})\n{output}{tail}")
    return False


def guardian_bench(variant: str, tag: str, meta: dict, *arguments: str) -> list[str]:
    """Command line of a measuring `guardian-bench` call; global options go first."""
    command = [driver_binary(variant), "--out", f"{RESULTS}/{tag}.json", "--label", CFG["name"]]
    command += ["--profile", CFG["profile"], "--data-dir", DATA]
    for key, value in {"topology": CFG["topology"], **meta}.items():
        command += ["--meta", f"{key}={value}"]
    return command + list(arguments)


def workload_name(workload: dict) -> str:
    return "-".join(filter(None, [workload["kind"], workload.get("mix")]))


def variant_order(repetition: int) -> list[str]:
    """ABBA: drift over the run hits both variants equally."""
    variants = sorted(CFG["variants"])
    return variants if repetition % 2 == 0 else variants[::-1]


def has_driver(variant: str) -> bool:
    if CFG["variants"][variant]["hasDriver"]:
        return True
    notice(f"SKIPPED: the {variant} suite has no guardian-bench binary; workloads, p2p and merged results are missing")
    return False


def aggregate(m: QemuMachine, files: list[str], out: str) -> bool:
    """Folds the envelopes of several repetitions into one; tolerates missing repetitions."""
    quoted = " ".join(map(shlex.quote, files))
    status, _ = m.execute(
        f"files=$(ls {quoted} 2> /dev/null || true); test -n \"$files\" && bench-aggregate $files > {out}"
    )
    return status == 0


def compare(m: QemuMachine, tag: str, base: str, new: str) -> None:
    command = [driver_binary("candidate"), "compare", base, new]
    command += ["--threshold", str(CFG["threshold"]), "--format", "markdown"]
    ok = (0,) if CFG["failOnRegression"] else (0, 1)
    if run_in(m, tag, command, ok=ok, timeout=120):
        log.info(m.execute(f"cat {RESULTS}/{tag}.log")[1])


# --- network ---------------------------------------------------------------------------------


def peers() -> list[str]:
    return [name for name, node in CFG["nodes"].items() if node["peer"]]


def ping(m: QemuMachine, address: str, count: int = 25, interval: float = 0.2) -> dict:
    # A few discarded packets first: address resolution, and whatever the last transfer left in
    # the queue of a slow link.
    m.execute(f"ping -n -q -c 10 -i 0.2 -W 3 {address}", timeout=60)
    _, output = m.execute(f"ping -n -c {count} -i {interval} -W 3 {address}", timeout=120)
    loss = re.search(r"([\d.]+)% packet loss", output)
    times = [float(value) for value in re.findall(r"time=([\d.]+) ms", output)]
    return {
        "loss_pct": float(loss.group(1)) if loss else 100.0,
        "rtt_ms": {
            "min": min(times),
            "median": median(times),
            "max": max(times),
            "stdev": round(pstdev(times), 3),
        }
        if times
        else None,
    }


def iperf(m: QemuMachine, address: str, *arguments: str) -> float | None:
    """Received rate in Mbit/s; None if the lossy link defeated iperf3 itself."""
    seconds = "3" if CFG["profile"] == "smoke" else "8"
    command = shlex.join(["iperf3", "-J", "-c", address, "-O", "2", "-t", seconds, *arguments])
    for _ in range(3):
        status, output = m.execute(command, timeout=60)
        if status == 0:
            end = json.loads(output)["end"]
            return round((end.get("sum_received") or end["sum"])["bits_per_second"] / 1e6, 3)
        reason = re.search(r'"error":\s*"([^"]*)"', output)
        log.info(f"iperf3 {shlex.join(arguments)}: {reason.group(1) if reason else status}; retrying")
        time.sleep(2)  # the server takes one client at a time and may still see the last one
    return None


def net_clear() -> None:
    for name in CFG["nodes"]:
        NODES[name].succeed("bench-netem clear")


def net_apply_command(net: str) -> str:
    return f"bench-netem apply {net}" + ("" if CFG["shaped"] == "all" else " --one-sided")


def net_apply(net: str) -> None:
    for name in peers() if CFG["shaped"] == "all" else [CFG["shaped"]]:
        NODES[name].succeed(net_apply_command(net))


def net_probe(net: str) -> None:
    """Records the bare link, shapes it, and fails the run if the emulation is off. Leaves the
    network shaped."""
    client, *_, server = peers()
    m, address = NODES[client], CFG["nodes"][server]["data"]
    target = CFG["profiles"]["network"][net]
    NODES[server].execute("pgrep -x iperf3 > /dev/null || iperf3 -s -D")
    NODES[server].wait_for_open_port(5201, timeout=30)

    net_clear()
    probe: dict = {"net": net, "client": client, "server": server, "target": target}
    probe["unshaped"] = {"ping": ping(m, address), "tcp_mbit": iperf(m, address)}
    net_apply(net)
    up, down = target["upMbit"], target["downMbit"]
    # With an access link on each side, the sender's uplink is the bottleneck in both directions.
    back = min(up, down) if CFG["shaped"] == "all" else down
    shaped = {"ping": ping(m, address)}
    shaped["tcp_mbit"] = {"up": iperf(m, address), "down": iperf(m, address, "-R")}
    # UDP offered above the link rate shows the rate itself, without TCP's reaction to loss.
    shaped["udp_mbit"] = {
        "up": iperf(m, address, "-u", "-b", f"{up * 1.3:g}M"),
        "down": iperf(m, address, "-u", "-b", f"{back * 1.3:g}M", "-R"),
    }
    probe["shaped"] = shaped
    RUN["network"].append(probe)
    log.info(f"network {net}: {json.dumps(probe)}")

    # netem delays on top of the bare wire. A busy host only ever adds to that, so the link is
    # judged by how fast it can be, and the typical round trip only flags a noisy run.
    bare, rtt = probe["unshaped"]["ping"]["rtt_ms"], shaped["ping"]["rtt_ms"]
    if bare is None or rtt is None:
        failure(f"{net}: {server} does not answer pings from {client}")
        return
    tolerance = max(2.0, 0.15 * target["rttMs"]) + target["jitterMs"]
    expected = target["rttMs"]
    if rtt["median"] < expected - tolerance or rtt["min"] > expected + bare["min"] + tolerance:
        failure(f"{net}: shaped round trip is {rtt}, expected {expected} ms over {bare}")
    elif rtt["median"] > expected + bare["median"] + tolerance:
        notice(f"{net}: noisy host, median round trip is {rtt['median']} ms instead of {expected} ms")


# --- p2p -------------------------------------------------------------------------------------

P2P_PORT = 11204
CONTROL_PORT = 11205


def start_peer(name: str, variant: str, tag: str) -> None:
    m, node = NODES[name], CFG["nodes"][name]
    log_file = f"{RESULTS}/{tag}.serve.log"
    m.succeed(f"mkdir -p {os.path.dirname(log_file)} /run/gb; rm -f /run/gb/ready.json")
    command = service(m, variant, "none", log_file) + ["--unit=gb-peer", "--", driver_binary(variant)]
    command += ["--profile", CFG["profile"], "--data-dir", DATA, "p2p", "serve"]
    command += ["--port", str(P2P_PORT), "--control", f"{node['control']}:{CONTROL_PORT}"]
    command += ["--advertise", node["data"], "--ready-file", "/run/gb/ready.json"]
    m.succeed(f"{shlex.join(command)} 2>&1")
    try:
        m.wait_for_file("/run/gb/ready.json", timeout=PEER_READY_TIMEOUT)
    except Exception:
        log.warning(m.execute(f"systemctl status gb-peer; tail -n 40 {log_file}")[1])
        raise


def stop_peers() -> None:
    for name in peers():
        NODES[name].execute("systemctl stop gb-peer 2> /dev/null || true")


def check_delivery(m: QemuMachine, tag: str) -> None:
    """`p2p drive` reports undelivered entries as a measure and exits 0; latencies then describe
    only the entries that arrived, so say so next to them."""
    worst = m.succeed(f"jq '[.bmf[].loss.value // 0] | max' {RESULTS}/{tag}.json")
    if float(worst) > 0:
        notice(f"{tag}: {float(worst):.1%} of the entries were not delivered in time")


def p2p_run(net: str, extra: Callable[[str], list[str]] = lambda net: []) -> None:
    """Every store × scenario on the current network; new processes and filesystems each time."""
    p2p, disk = CFG["p2p"], CFG["disks"][0]
    if not all([has_driver(variant) for variant in CFG["variants"]]):
        return
    names = peers()
    driver_node = NODES[names[0]]
    controls = ",".join(f"{CFG['nodes'][name]['control']}:{CONTROL_PORT}" for name in names)
    meta = {"hw": CFG["hw"], "disk": disk, "net": net}

    for variant in CFG["variants"]:
        driver_node.succeed(f"mkdir -p {RESULTS}/{net}/{variant}")
    for store in p2p["stores"]:
        for kind in p2p["scenarios"]:
            for repetition in range(p2p["reps"]):
                for variant in variant_order(repetition):
                    tag = f"{net}/{variant}/{store}-{kind}.r{repetition}"
                    try:
                        for name in names:
                            fresh_disk(NODES[name], disk)
                            start_peer(name, variant, tag)
                        command = guardian_bench(variant, tag, meta, "p2p", "drive", "--peers", controls)
                        command += ["--writer", "0", "--store", store, "--scenario", kind]
                        command += ["--count", str(p2p["count"]), "--value-bytes", str(p2p["valueBytes"])]
                        command += ["--timeout", f"{p2p['timeoutSecs']}s", *p2p["args"], *extra(net)]
                        # Writing the entries comes on top of the convergence timeout.
                        timeout = 2 * p2p["timeoutSecs"]
                        if run_in(driver_node, tag, command, variant, timeout=timeout):
                            check_delivery(driver_node, tag)
                    except Exception as error:
                        failure(f"{tag}: {error}")
                    finally:
                        stop_peers()
            for variant in CFG["variants"]:
                prefix = f"{RESULTS}/{net}/{variant}/{store}-{kind}"
                files = [f"{prefix}.r{i}.json" for i in range(p2p["reps"])]
                aggregate(driver_node, files, f"{prefix}.json")
        export_results()


# --- results ---------------------------------------------------------------------------------


def export_results() -> None:
    """Copies every guest's results to <out>/<node>/ and rewrites run.json. Safe to repeat."""
    for name, m in NODES.items():
        if not m.is_up():
            continue
        try:
            m.succeed(f"tar -C {RESULTS} -czf /tmp/{name}.tar.gz .", timeout=60)
            m.copy_from_machine(f"/tmp/{name}.tar.gz")
            archive = driver.out_dir / f"{name}.tar.gz"
            with tarfile.open(archive) as tar:
                tar.extractall(driver.out_dir / name, filter="data")
            archive.unlink()
        except Exception as error:
            failure(f"{name}: results could not be exported: {error}")
    RUN["seconds"] = round(time.monotonic() - STARTED, 1)
    document = json.dumps({"scenario": CFG, **RUN}, indent=2)
    (driver.out_dir / "run.json").write_text(document + "\n")


def bench_main(body: Callable[[], None]) -> None:
    try:
        boot()
        body()
    except Exception as error:
        failure(f"{type(error).__name__}: {error}")
        raise
    finally:
        export_results()
        for message in RUN["notices"]:
            log.warning(f"NOTICE: {message}")
    if RUN["failures"]:
        raise AssertionError(f"{len(RUN['failures'])} failure(s):\n" + "\n".join(RUN["failures"]))
