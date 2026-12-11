# Host-side wrapper around a test driver: this is how real numbers are produced.
#
# A built test derivation is cached by its inputs, so `nix build` can only answer "does the harness
# still work". The runner executes the same driver outside the sandbox, uncached, into
# ./bench-results/<UTC timestamp>-<name>/.
{ pkgs }:
{
  name,
  driver,
  revs,
  diskMiB,
  memoryMiB,
}:
pkgs.writeShellApplication {
  name = "bench-${name}";
  runtimeInputs = with pkgs; [
    coreutils
    gawk
    jq
    qemu_test
    util-linux
  ];
  text = ''
    die() { echo "bench-${name}: $*" >&2; exit 1; }
    # usage: bench-${name} [results directory]
    results=$(realpath -m "''${1:-bench-results}")

    [ -r /dev/kvm ] && [ -w /dev/kvm ] || die "/dev/kvm is not accessible"

    exec 9> "''${XDG_RUNTIME_DIR:-/tmp}/guardian-bench-$UID.lock"
    flock -n 9 || die "another benchmark run is in progress"

    # VM state goes to tmpfs by default, so the noise of the host's disks does not leak into
    # throttled profiles. The path must be short: it holds UNIX sockets.
    state_root=''${BENCH_STATE_DIR:-/dev/shm}
    state=$(mktemp -d "$state_root/gb.XXXXXX")
    pid=""
    # shellcheck disable=SC2329 # called by the trap
    cleanup() {
      # The driver leads its own process group; take QEMU and vde_switch down with it.
      if [ -n "$pid" ]; then kill -TERM -- "-$pid" 2> /dev/null || true; wait "$pid" 2> /dev/null || true; fi
      rm -rf "$state"
    }
    trap cleanup EXIT
    trap 'exit 130' INT TERM

    # Probe with QEMU itself: some filesystems (bcachefs) accept aligned O_DIRECT writes but fail
    # the ones QEMU makes after misdetecting the alignment.
    { qemu-img create -q -f qcow2 "$state/probe" 1M &&
      qemu-io -f qcow2 -t none -c "write -q 0 64k" "$state/probe"; } > /dev/null 2>&1 \
      || die "QEMU cannot use O_DIRECT on $state_root (needed by cache=none); set BENCH_STATE_DIR"
    rm "$state/probe"

    # Prefilling makes the sparse disk images real, and on tmpfs they compete with guest RAM.
    disk_mib=${toString diskMiB} memory_mib=${toString memoryMiB}
    free_mib=$(($(df --output=avail -B1M "$state_root" | tail -n 1)))
    [ "$free_mib" -ge "$disk_mib" ] \
      || die "$state_root has $free_mib MiB free, the VM disks need $disk_mib MiB; set BENCH_STATE_DIR"
    fs_type=$(stat -f -c %T "$state_root")
    need_mib=$memory_mib
    if [ "$fs_type" = tmpfs ]; then need_mib=$((need_mib + disk_mib)); fi
    available_mib=$(awk '/^MemAvailable/ { print int($2 / 1024) }' /proc/meminfo)
    [ "$available_mib" -ge "$need_mib" ] \
      || die "needs $need_mib MiB of memory (guests and state), $available_mib MiB are available"

    out=$results/$(date -u +%Y%m%dT%H%M%SZ)-${name}
    mkdir -p "$out"
    jq -n \
      --arg cpu_model "$(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo)" \
      --argjson cpus "$(nproc)" \
      --arg governor "$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2> /dev/null || true)" \
      --arg kernel "$(uname -r)" \
      --arg load_average "$(cut -d' ' -f1-3 /proc/loadavg)" \
      --argjson mem_available_mib "$available_mib" \
      --arg qemu "${pkgs.qemu_test.version}" \
      --arg state_dir "$state_root" --arg state_fs "$fs_type" \
      '{$cpu_model, $cpus, $governor, $kernel, $load_average, $mem_available_mib, $qemu,
        $state_dir, $state_fs}' > "$out/host.json"

    echo "results: $out"
    XDG_RUNTIME_DIR=$state TMPDIR=$state \
      GUARDIAN_BENCH_RUNNER=1 GUARDIAN_BENCH_DISK_CACHE=none GUARDIAN_BENCH_REVS=${pkgs.lib.escapeShellArg (builtins.toJSON revs)} \
      setsid ${driver}/bin/nixos-test-driver -o "$out" > >(tee "$out/driver.log") 2>&1 9>&- &
    pid=$!
    status=0
    wait "$pid" || status=$?
    if [ "$status" -ne 0 ]; then echo "FAILED (exit $status), partial results: $out" >&2; fi
    echo "results: $out"
    exit "$status"
  '';
}
