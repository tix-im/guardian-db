# Curated scenarios: `nix run .#bench-<name>`, harness check `nix build .#bench-<name>-vm`.
# Arguments are those of mk-bench-test.nix.
let
  mixed = clients: kind: {
    inherit kind;
    mix = "a";
    args = [
      "--clients"
      clients
    ];
  };
  # Harness overhead first, then each store under YCSB A.
  stores =
    clients:
    map (mixed clients) [
      "noop"
      "kv"
      "document"
      "eventlog"
      "sql-replicated"
    ];
  # The benches whose cost depends on the disk.
  diskBenches = [
    "cache_benchmarks"
    "store_benchmarks"
  ];
in
{
  # Plumbing only: a throttled disk, every stage once, no performance claims.
  smoke = {
    hw = "mini";
    disks = [
      "tmpfs"
      "sdcard"
    ];
    profile = "smoke";
    reps = 1;
    workloads = map (mixed "1") [
      "noop"
      "kv"
    ];
    criterion.benches = [ "serialization_benchmarks" ];
    globalTimeout = 900;
  };

  # Everything on the least emulated configuration: the reference run.
  baseline = {
    hw = "server-s";
    workloads = stores "1,4,16";
    criterion = { };
    globalTimeout = 6 * 3600;
  };

  sbc-sdcard = {
    hw = "sbc";
    disks = [ "sdcard" ];
    workloads = stores "1,4";
    criterion.benches = diskBenches;
    globalTimeout = 3 * 3600;
  };

  laptop-ssd = {
    hw = "laptop";
    disks = [ "sata-ssd" ];
    workloads = stores "1,8";
    criterion.benches = diskBenches;
  };

  cloud-gp3 = {
    hw = "server-s";
    disks = [ "gp3" ];
    limits = [
      "none"
      "cpu-half"
      "pod-small"
      "mem-256m"
    ];
    reps = 3;
    workloads = stores "4";
    globalTimeout = 3 * 3600;
  };

  pgwire = {
    hw = "server-s";
    workloads = [
      (mixed "1,4,16" "pgwire")
      (mixed "1,4,16" "sql")
    ];
    criterion.benches = [
      "pgwire_benchmarks"
      "sql_benchmarks"
    ];
  };

  pair-lan = {
    hw = "server-s";
    topology = "pair";
    nets = [ "lan" ];
    p2p.stores = [
      "eventlog"
      "kv"
      "document"
    ];
  };

  pair-wan = {
    hw = "server-s";
    topology = "pair";
    nets = [
      "wan"
      "intercontinental"
      "satellite-geo"
    ];
  };

  mobile-partition = {
    hw = "laptop";
    disks = [ "sata-ssd" ];
    topology = "pair-partition";
    nets = [ "mobile-4g" ];
    p2p.count = 200;
  };

  mesh5-wan = {
    hw = "server-s";
    disks = [ "tmpfs" ];
    topology = "mesh5";
    nets = [ "wan" ];
  };

  nat-dsl = {
    hw = "sbc";
    disks = [ "emmc" ];
    topology = "nat";
    nets = [ "asym-dsl" ];
    p2p.count = 200;
  };
}
