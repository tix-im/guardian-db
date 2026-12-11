# In-guest helpers. They read the resolved profiles from /etc/guardian-bench/profiles.json, so a
# guest can switch disks and networks at run time and by hand (`driverInteractive`).
{ pkgs }:
let
  profileLib = ''
    profiles=/etc/guardian-bench/profiles.json
    die() { echo "$(basename "$0"): $*" >&2; exit 1; }
  '';

  bench-disk = pkgs.writeShellApplication {
    name = "bench-disk";
    runtimeInputs = with pkgs; [
      btrfs-progs
      coreutils
      e2fsprogs
      fio
      jq
      lvm2
      util-linux
      xfsprogs
    ];
    text = ''
      # usage: bench-disk setup PROFILE    fresh filesystem of that disk class on /bench/data
      #        bench-disk fio PROFILE      baseline of the mounted filesystem (JSON on stdout)
      #        bench-disk device           block device behind /bench/data (nothing for tmpfs)
      #        bench-disk teardown
      ${profileLib}
      mnt=/bench/data
      state=/run/bench-disk
      get() { jq -r --arg p "$1" ".storage[\$p]$2" "$profiles"; }

      teardown() {
        if mountpoint -q "$mnt"; then umount "$mnt"; fi
        if [ -e /dev/mapper/bench ]; then dmsetup remove --retry bench; fi
      }

      setup() {
        local profile=$1 dev target sectors read write flush
        [ "$(get "$profile" "")" != null ] || die "unknown storage profile: $profile"
        mkdir -p "$mnt" "$state"
        teardown
        if [ "$(get "$profile" .kind)" = tmpfs ]; then
          mount -t tmpfs -o size=75% bench-tmpfs "$mnt"
          mkdir "$mnt/tmp"
          return
        fi

        dev=$(readlink -e "/dev/disk/by-id/virtio-bench-$profile") \
          || die "this VM was built without a $profile disk"
        # Write the whole disk once per boot: the image is sparse, and allocating its clusters
        # would otherwise be part of whatever is measured first.
        if [ ! -e "$state/$profile.prefilled" ]; then
          # dd stops at the end of the device with ENOSPC; hence the explicit count.
          dd if=/dev/zero of="$dev" bs=4M oflag=direct status=none \
            count="$(($(blockdev --getsize64 "$dev") / 4194304))"
          touch "$state/$profile.prefilled"
        fi

        # Before dmsetup: the dm device inherits these limits when its table is loaded.
        get "$profile" '.rotational | if . then 1 else 0 end' \
          > "/sys/block/$(basename "$dev")/queue/rotational"
        get "$profile" .scheduler > "/sys/block/$(basename "$dev")/queue/scheduler"

        read=$(get "$profile" .delayMs.read)
        write=$(get "$profile" .delayMs.write)
        flush=$(get "$profile" .delayMs.flush)
        target=$dev
        if [ $((read + write + flush)) -gt 0 ]; then
          sectors=$(blockdev --getsz "$dev")
          dmsetup create bench --table \
            "0 $sectors delay $dev 0 $read $dev 0 $write $dev 0 $flush"
          target=/dev/mapper/bench
        fi

        # No lazy initialisation and no discard: both would do background IO during the run.
        case $(get "$profile" .fs) in
          ext4) mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0,nodiscard "$target" ;;
          xfs) mkfs.xfs -q -f -K "$target" ;;
          btrfs) mkfs.btrfs -q -f -K "$target" ;;
          *) die "unsupported filesystem in profile $profile" ;;
        esac
        mount -o noatime "$target" "$mnt"
        mkdir "$mnt/tmp"
        sync
      }

      run_fio() {
        local profile=$1 runtime=''${BENCH_FIO_RUNTIME:-10} size=''${BENCH_FIO_SIZE:-256M} job raw
        mountpoint -q "$mnt" || die "run 'bench-disk setup $profile' first"
        job=$(mktemp) raw=$(mktemp)
        cat > "$job" <<EOF
      [global]
      filename=$mnt/fio.dat
      size=$size
      overwrite=1
      runtime=$runtime
      time_based=1
      ioengine=libaio
      direct=1
      bs=4k
      [randread-qd1]
      rw=randread
      [randwrite-qd1]
      stonewall
      rw=randwrite
      [randread-qd32]
      stonewall
      rw=randread
      iodepth=32
      [randwrite-qd32]
      stonewall
      rw=randwrite
      iodepth=32
      [seqread]
      stonewall
      rw=read
      bs=1M
      iodepth=4
      [seqwrite]
      stonewall
      rw=write
      bs=1M
      iodepth=4
      [fsync]
      stonewall
      rw=write
      ioengine=psync
      direct=0
      fsync=1
      EOF
        fio --output-format=json --output="$raw" "$job" > /dev/null
        rm -f "$mnt/fio.dat"
        # `fsync.latency_ms` is what validates a profile's flush delay.
        jq --arg p "$profile" --slurpfile profiles "$profiles" '
          def dir: if (.read.total_ios > 0) then .read else .write end;
          {
            profile: $p,
            target: $profiles[0].storage[$p],
            measured: (.jobs | map({
              key: .jobname,
              value: (dir as $d | {
                iops: ($d.iops | round),
                mb_per_s: ($d.bw_bytes / 1e4 | round / 100),
                latency_us: ($d.clat_ns.mean / 10 | round / 100)
              } + if .jobname == "fsync" then {
                fsync_ms: {
                  mean: (.sync.lat_ns.mean / 1e4 | round / 100),
                  p50: ((.sync.lat_ns.percentile["50.000000"] // 0) / 1e4 | round / 100),
                  p99: ((.sync.lat_ns.percentile["99.000000"] // 0) / 1e4 | round / 100)
                }
              } else {} end)
            }) | from_entries),
            fio: .
          }' "$raw"
        rm -f "$job" "$raw"
      }

      case ''${1:-} in
        setup) setup "''${2:?profile}" ;;
        fio) run_fio "''${2:?profile}" ;;
        device) findmnt -n -o SOURCE "$mnt" | { read -r dev; case $dev in /dev/*) echo "$dev" ;; esac; } ;;
        teardown) teardown ;;
        *) die "usage: bench-disk setup|fio PROFILE | device | teardown" ;;
      esac
    '';
  };

  bench-netem = pkgs.writeShellApplication {
    name = "bench-netem";
    runtimeInputs = with pkgs; [
      coreutils
      ethtool
      iproute2
      jq
    ];
    text = ''
      # usage: bench-netem apply PROFILE [--one-sided] [DEV]
      #        bench-netem blackhole|clear|show [DEV]
      #
      # By default every peer runs `apply` and contributes half the round trip on its egress.
      # With --one-sided this node emulates the whole link and its peers stay unshaped.
      # `blackhole` drops silently in both directions; pulling the cable (carrier loss) is
      # `machine.block()` in the test driver.
      ${profileLib}
      command=''${1:-}
      [ $# -eq 0 ] || shift
      profile="" one_sided=false dev=eth1
      if [ "$command" = apply ]; then profile=''${1:?profile}; shift; fi
      for arg in "$@"; do
        case $arg in --one-sided) one_sided=true ;; *) dev=$arg ;; esac
      done

      clear_all() {
        tc qdisc del dev "$dev" root 2> /dev/null || true
        tc qdisc del dev "$dev" ingress 2> /dev/null || true
        tc qdisc del dev ifb0 root 2> /dev/null || true
      }
      ingress() {
        tc qdisc add dev "$dev" handle ffff: ingress
        tc filter add dev "$dev" parent ffff: matchall "$@"
      }

      case $command in
        apply)
          # One line each for egress and ingress; an empty ingress line means "leave it alone".
          #
          # loss   gemodel with both states made explicit: netem's own `loss P% CORR%` loses far
          #        less than P on average once CORR is non-zero.
          # limit  the queue holds the packets in flight on the delay line plus one round trip
          #        (at least 20 ms) of buffer. The default of 1000 packets drops on fast long
          #        links and is many seconds of bufferbloat on slow ones.
          mapfile -t args < <(jq -r --arg p "$profile" --argjson oneSided "$one_sided" '
            (.network[$p] // error("unknown network profile: " + $p)) as $n
            | ($n.rttMs / 2) as $delay
            | ($n.jitterMs / (2 | sqrt)) as $jitter
            | ($n.lossPct / 100) as $loss
            | ($n.lossCorrPct / 100) as $corr
            | def packets($mbit; $ms): $mbit * 1000 * $ms / 12000;
              def rate($mbit; $ms):
                "rate \($mbit * 1000)kbit limit \(
                  packets($mbit; $ms) + ([64, packets($mbit; [$n.rttMs, 20] | max)] | max) | ceil)";
              def path:
                "delay \($delay * 1000)us"
                + (if $jitter > 0 then " \($jitter * 1000 | round)us distribution normal" else "" end)
                + (if $loss == 0 then ""
                   elif $corr == 0 then " loss random \($n.lossPct)%"
                   else " loss gemodel \((1 - $corr) * $loss * 100)% \((1 - $corr) * (1 - $loss) * 100)% 100% 0%"
                   end);
              ($delay + 3 * $jitter) as $inFlight
            | "\(path) \(rate($n.upMbit; $inFlight))",
              if $oneSided then "\(path) \(rate($n.downMbit; $inFlight))"
              elif $n.downMbit != $n.upMbit then rate($n.downMbit; 0)
              else "" end
          ' "$profiles")
          [ ''${#args[@]} -eq 2 ] || die "cannot resolve profile $profile"
          read -ra egress_args <<< "''${args[0]}"
          read -ra ingress_args <<< "''${args[1]}"

          clear_all
          # Keep TCP segments wire-sized: netem counts, drops and delays whatever it is handed as
          # one packet. (UDP GSO batches from QUIC still pass as one; see README.)
          ethtool -K "$dev" tso off gso off gro off 2> /dev/null || true
          tc qdisc add dev "$dev" root netem "''${egress_args[@]}"
          if [ ''${#ingress_args[@]} -gt 0 ]; then
            [ -e /sys/class/net/ifb0 ] || ip link add ifb0 type ifb
            ip link set ifb0 up
            tc qdisc add dev ifb0 root netem "''${ingress_args[@]}"
            ingress action mirred egress redirect dev ifb0
          fi
          ;;
        blackhole)
          clear_all
          tc qdisc add dev "$dev" root netem loss 100%
          ingress action drop
          ;;
        clear)
          clear_all
          ethtool -K "$dev" tso on gso on gro on 2> /dev/null || true
          ;;
        show)
          tc -s qdisc show dev "$dev"
          if [ -e /sys/class/net/ifb0 ]; then tc -s qdisc show dev ifb0; fi
          ;;
        *) die "usage: bench-netem apply PROFILE [--one-sided] [DEV] | blackhole|clear|show [DEV]" ;;
      esac
    '';
  };

  bench-sysinfo = pkgs.writeShellApplication {
    name = "bench-sysinfo";
    runtimeInputs = with pkgs; [
      coreutils
      gawk
      jq
      systemd
      util-linux
    ];
    text = ''
      # Facts about this guest that decide whether two results are comparable (JSON on stdout).
      blocks=$(for q in /sys/block/vd*/queue; do
        jq -n --arg dev "$(basename "$(dirname "$q")")" --arg scheduler "$(< "$q/scheduler")" \
          --arg rotational "$(< "$q/rotational")" --arg cache "$(< "$q/write_cache")" \
          '{($dev): {$scheduler, $rotational, write_cache: $cache}}'
      done | jq -s add)
      jq -n \
        --arg cpu_model "$(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo)" \
        --argjson cpus "$(nproc)" \
        --argjson mem_kib "$(awk '/^MemTotal/ { print $2 }' /proc/meminfo)" \
        --arg kernel "$(uname -r)" \
        --arg clocksource "$(< /sys/devices/system/clocksource/clocksource0/current_clocksource)" \
        --arg virt "$(systemd-detect-virt || true)" \
        --argjson mounts "$(findmnt --json --list -o TARGET,SOURCE,FSTYPE,OPTIONS | jq .filesystems)" \
        --argjson blocks "''${blocks:-null}" \
        '{$cpu_model, $cpus, mem_total_bytes: ($mem_kib * 1024), $kernel, $clocksource, $virt, $blocks,
          data: ($mounts | map(select(.target == "/bench/data")) | first)}'
    '';
  };

  bench-aggregate = pkgs.writeShellApplication {
    name = "bench-aggregate";
    runtimeInputs = [ pkgs.jq ];
    text = ''
      # usage: bench-aggregate ENVELOPE...
      # Folds repetitions of the same benchmarks into one guardian-bench/v1 envelope: the median as
      # value, the observed range as bounds (`guardian-bench merge` is a union, not a reduction).
      jq -s '
        def median: sort | if length % 2 == 1 then .[length / 2 | floor]
                           else (.[length / 2 - 1] + .[length / 2]) / 2 end;
        def by_key(f): group_by(.key) | map({key: .[0].key, value: (map(.value) | f)}) | from_entries;
        . as $runs
        | .[0] + {
            details: (map(.details // {}) | add),
            bmf: (map(.bmf | to_entries[]) | by_key(
              map(to_entries[]) | by_key(map(.value) | {value: median, lower_value: min, upper_value: max})))
          }
        | .run.repetitions = ($runs | length)
      ' "$@"
    '';
  };
in
pkgs.symlinkJoin {
  name = "guardian-bench-tools";
  paths = [
    bench-aggregate
    bench-disk
    bench-netem
    bench-sysinfo
  ];
}
