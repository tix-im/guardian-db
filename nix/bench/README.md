# Benchmarks in NixOS test VMs

Runs the benchmark suite inside QEMU/KVM guests that emulate a system configuration: CPU and RAM,
disk class and filesystem, cgroup limits, network conditions, topology. What the benches themselves
measure is described in `docs/BENCHMARKS.md`.

Needs Linux, Nix with flakes and a readable/writable `/dev/kvm`.

## Commands

```sh
nix run .#bench-smoke                      # run a curated scenario, results in ./bench-results
nix run .#bench-baseline -- /some/dir      # … or elsewhere
nix run .#bench-ab -- origin/main cloud-gp3   # a base revision against the working tree, same VM

nix build .#guardian-bench-suite           # release binaries + every criterion bench executable
nix build .#bench-smoke-vm -L              # does the harness still work? (sandboxed, cached)
nix build .#checks.x86_64-linux.bench-drivers  # type-check and lint all test scripts, no KVM
nix flake check -L                         # suite-build, bench-drivers, bench-smoke-vm
nix develop                                # toolchain, valgrind, fio, perf, samply, critcmp, …

# Any other cell: benchVm.<hardware>.<disk>.<network>.<topology>
nix build .#benchVm.sbc.hdd.lan.single.runner && ./result/bin/bench-sbc-hdd-lan-single

# By hand, in a Python REPL with the machines as variables:
nix run .#bench-smoke-vm.driverInteractive
>>> start_all()
>>> n1.succeed("bench-disk setup sdcard && bench-disk fio sdcard | jq .measured")
```

**Numbers come from `nix run`, never from `nix build`.** A test derivation is cached by its inputs
and runs unpinned, with the host's page cache behind its disks, next to other builds; it only proves the plumbing. The runner executes the same
test driver outside the sandbox, uncached, one run at a time (lock), and pins each vCPU to its own
host core.

| Runner variable | Meaning |
|---|---|
| `BENCH_STATE_DIR` | Where VM disks live (default `/dev/shm`: RAM, so host disks add no noise to throttled profiles). QEMU must be able to use `O_DIRECT` there (tmpfs works, bcachefs does not; the runner checks) and it must hold all disks of the scenario. Keep the path short, it contains UNIX sockets. Point it at a real disk to measure that disk with the `nvme` profiles. |

## Scenarios

Defined in `scenarios.nix`; profile values in `profiles/*.nix`.

| Name | Configuration |
|---|---|
| `smoke` | plumbing: tmpfs and sdcard, one repetition, one bench |
| `baseline` | server-s, unthrottled disk, all workloads and benches (hours) |
| `sbc-sdcard`, `laptop-ssd` | disk-bound workloads on small hardware |
| `cloud-gp3` | network block storage × cgroup limits |
| `pgwire` | SQL engine and wire protocol |
| `pair-lan`, `pair-wan`, `mesh5-wan` | replication latency and convergence |
| `mobile-partition` | replication across a partition on a 4G link |
| `nat-dsl` | one peer behind a NAT router on a DSL line |

Hardware and topology are fixed per boot; disks and limits (single node) or networks (multi-node)
are swept within one boot.

## Results

```
bench-results/<UTC timestamp>-<name>/
  host.json            host CPU, load, governor, QEMU, where the VM disks were
  run.json             resolved scenario and profile values, vCPU pinning, every step with its
                       systemd result and resource usage, network probes, notices, failures
  driver.log           test driver and guest consoles
  <node>/guest.json    guest CPU, RAM, kernel, clocksource
  <node>/<disk>/       fio.json (baseline: target vs. measured), guest.json (with that disk mounted)
    <limit>/<variant>/ variant = candidate, or baseline in A/B runs
      <kind>-<mix>.r<N>.json|.log   one envelope per fresh-process repetition
      <kind>-<mix>.json             median of the repetitions, observed range as bounds
      criterion.json, criterion/    collected envelope and raw criterion data
      summary.json                  everything of this cell
    <limit>/compare.log             A/B only: markdown report
  <node>/<net>/<variant>/           multi-node: <store>-<scenario>.r<N>.json, .json, .serve.log
```

Envelopes are `guardian-bench/v1`. `guardian-bench compare A/…/summary.json B/…/summary.json` compares
two runs and refuses if the environments differ.

A failed measurement does not stop a run: the remaining cells still execute, everything is exported
after each cell, and the run fails at the end with a list. An OOM kill under a memory limit is a
result and only noted. Without a `guardian-bench` binary in the suite the macro and p2p steps are
skipped (`SKIPPED` in `run.json` → `notices`) and criterion executables are run directly.

`smoke` runs everything once, so an A/B of it only shows noise; compare with scenarios that repeat.

## How the emulation works

**Disks** are virtio drives with `cache=none` and QEMU `throttling.*` for IOPS and bandwidth. QEMU
does not throttle flushes, and an embedded database that fsyncs on commit is bounded by exactly
those, so the guest puts a dm-delay target on top. `bench-disk setup` writes the disk once per boot
(sparse images would otherwise measure allocation), then makes a fresh filesystem each time.

**Networks** are `tc netem` on the guest's data interface: each peer delays its egress by half the
round trip; asymmetric links also shape ingress through `ifb0`. Every multi-node guest has a second,
unshaped interface for control traffic, with UDP dropped so that iroh cannot use it as a path. Each
run probes the link before and after shaping and fails if the round trip is off.

**Time** comes from kvm-clock; the test framework's default (`acpi_pm`) traps to the host on every
read. Falling back to software emulation is an error.

### Known limits

- vCPUs run at host speed. `sbc` is a small server, not an ARM core.
- `nvme*` and `tmpfs` are as fast as the host and only comparable on the same host and state
  directory.
- An fsync costs the configured flush delay plus the writes it triggers, which on `hdd` (120 IOPS)
  is the larger part.
- dm-delay serves delays below 50 ms from a polling kernel thread; on `nano` (1 vCPU) it competes
  with the workload while a flush is in flight.
- netem treats a UDP GSO batch as one packet, so QUIC sees burstier loss than configured (TCP
  offloads are switched off).
- The virtual wire itself adds 0.5-1 ms of round trip (more on a busy host), which is visible on
  `lan`. `run.json` → `network` has the bare and the shaped figures.
- Pinning does not reserve the host CPUs. On a loaded host expect stalls of tens of milliseconds;
  `host.json` records the load average.
- `star4` is wired and firewalled as a star, but `guardian-bench p2p drive` connects every pair of
  peers and therefore fails there.

## Adding things

A scenario is an entry in `scenarios.nix` (arguments: top of `mk-bench-test.nix`); a profile is an
entry in `profiles/`. Test scripts are `testlib.py` + `CFG = …` + `scenarios/<script>.py`. For an
experiment, `lib.<system>.mkBenchTest { …; script = ./my.py; }` takes any script that defines
`scenario()`.

When `gungraun` enters `Cargo.lock`, `packages.gungraun-runner` and `packages.bench-icount`
(instruction counts in a plain derivation, no VM) appear; a version other than the one in
`nix/pkgs/gungraun-runner.nix` fails evaluation until its hashes are added.
