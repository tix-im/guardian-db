# One machine: every disk × cgroup limit, macro workloads, then criterion benches.


def run_workloads(m: QemuMachine, disk: str, limit: str) -> None:
    cell = f"{disk}/{limit}"
    variants = [v for v in sorted(CFG["variants"]) if has_driver(v)]
    meta = {"hw": CFG["hw"], "disk": disk, "limits": limit}
    for repetition in range(CFG["reps"]):
        for variant in variant_order(repetition):
            if variant not in variants:
                continue
            for workload in CFG["workloads"]:
                mix = workload.get("mix")
                tag = f"{cell}/{variant}/{workload_name(workload)}.r{repetition}"
                arguments = [workload["kind"], *(["--mix", mix] if mix else []), *workload.get("args", [])]
                fresh_disk(m, disk)
                command = guardian_bench(variant, tag, meta, "workload", *arguments)
                run_in(m, tag, command, variant, limit)


def selected_benches(variant: str) -> list[str]:
    available = CFG["variants"][variant]["benches"]
    wanted = CFG["criterion"]["benches"]
    if wanted is None:
        return available
    for name in wanted:
        if name not in available:
            notice(f"SKIPPED: the {variant} suite has no bench {name}")
    return [name for name in wanted if name in available]


def run_criterion(m: QemuMachine, disk: str, limit: str) -> None:
    if CFG["criterion"] is None:
        return
    # The candidate's guardian-bench only launches and collects, so it can serve both variants.
    collector = CFG["variants"]["candidate"]["hasDriver"]
    for variant in sorted(CFG["variants"]):
        meta = {"hw": CFG["hw"], "disk": disk, "limits": limit}
        tag = f"{disk}/{limit}/{variant}/criterion"
        home = f"{RESULTS}/{tag}"
        executables = f"{SUITES}/{variant}/libexec/guardian-bench"
        benches = selected_benches(variant)
        arguments = CFG["criterion"]["args"]
        if not benches:
            continue
        fresh_disk(m, disk)
        if collector:
            command = guardian_bench("candidate", tag, meta, "criterion", "run", "--bin-dir", executables)
            command += [f"--bench={name}" for name in benches]
            command += ["--criterion-home", home, *(["--", *arguments] if arguments else [])]
            run_in(m, tag, command, variant, limit, timeout=4 * 3600)
        else:
            for name in benches:
                command = ["env", f"CRITERION_HOME={home}", f"{executables}/{name}", "--bench", "--noplot"]
                run_in(m, f"{tag}-{name}", [*command, *arguments], variant, limit)


def summarise(m: QemuMachine, disk: str, limit: str) -> None:
    if not CFG["variants"]["candidate"]["hasDriver"]:
        return
    summaries = []
    for variant in sorted(CFG["variants"]):
        root = f"{RESULTS}/{disk}/{limit}/{variant}"
        parts = []
        for workload in CFG["workloads"]:
            name = workload_name(workload)
            files = [f"{root}/{name}.r{i}.json" for i in range(CFG["reps"])]
            if aggregate(m, files, f"{root}/{name}.json"):
                parts.append(f"{root}/{name}.json")
        if m.execute(f"test -s {root}/criterion.json")[0] == 0:
            parts.append(f"{root}/criterion.json")
        summary = f"{root}/summary.json"
        merge = [driver_binary("candidate"), "--out", summary, "merge", *parts]
        if parts and run_in(m, f"{disk}/{limit}/{variant}/merge", merge, timeout=120):
            summaries.append(summary)
    if len(CFG["variants"]) == 2 and len(summaries) == 2:
        compare(m, f"{disk}/{limit}/compare", *summaries)


def scenario() -> None:
    m = NODES["n1"]
    for disk in CFG["disks"]:
        with subtest(f"disk {disk}"):
            fresh_disk(m, disk)
            fio_baseline(m, disk)
        for limit in CFG["limits"]:
            with subtest(f"disk {disk}, limits {limit}"):
                if CFG["workloads"]:
                    run_workloads(m, disk, limit)
                run_criterion(m, disk, limit)
                summarise(m, disk, limit)
                export_results()
