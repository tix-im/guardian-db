# Scenario description → NixOS test. The sandboxed derivation proves that the harness works;
# numbers come from `passthru.runner` (runner.nix), which runs the same driver outside the sandbox.
{
  pkgs,
  suite, # default candidate
  profiles,
}:
let
  inherit (pkgs) lib;
  tools = import ./tools.nix { inherit pkgs; };
  mkRunner = import ./runner.nix { inherit pkgs; };

  # Far from the data VLANs, so adding one never renumbers it.
  controlVlan = 9;

  pick =
    axis: names:
    lib.genAttrs names (name: profiles.${axis}.${name} or (throw "unknown ${axis} profile: ${name}"));
in
{
  name,
  hw,
  # Swept within one boot by single.py; multi-node scenarios use exactly one disk.
  disks ? [ "nvme" ],
  limits ? [ "none" ],
  # Swept within one boot by the multi-node scripts.
  nets ? [ ],
  topology ? "single",

  # Workload size: smoke | default | full (GUARDIANDB_BENCH_PROFILE).
  profile ? "default",
  # Fresh-process repetitions, each on a fresh filesystem.
  reps ? 5,
  # [ { kind; mix ? null; args ? [ ]; } ] → `guardian-bench workload KIND --mix MIX ARGS`
  workloads ? [ ],
  # null = none; `benches = null` runs every bench of the suite.
  criterion ? null,
  # `guardian-bench p2p drive` parameters for multi-node topologies.
  p2p ? { },

  candidate ? suite,
  # A second suite to interleave with the candidate (ABBA) in the same VM.
  baseline ? null,
  threshold ? 10,
  failOnRegression ? false,

  allowOversubscribe ? false,
  globalTimeout ? if topology == "single" then 7200 else 5400,
  # Alternative test script, for experiments.
  script ? null,
}:
let
  topo = profiles.topologies.${topology} or (throw "unknown topology: ${topology}");
  nodeNames = lib.attrNames topo.nodes;
  multiNode = lib.length nodeNames > 1;

  # The test framework numbers nodes alphabetically from 1 and derives 192.168.<vlan>.<number>.
  numbers = lib.listToAttrs (lib.imap1 (i: n: lib.nameValuePair n i) nodeNames);
  address = vlan: node: "192.168.${toString vlan}.${toString numbers.${node}}";
  dataVlansOf = node: topo.nodes.${node}.dataVlans or (lib.optional multiNode 1);

  nodes = lib.mapAttrs (
    node: spec:
    let
      dataVlans = dataVlansOf node;
      shared = vlan: peer: lib.elem vlan (dataVlansOf peer);
    in
    {
      inherit dataVlans;
      hw = profiles.hardware.${spec.hw or hw};
      hwName = spec.hw or hw;
      peer = spec.peer or true;
      addresses = map (vlan: address vlan node) dataVlans;
      data = if multiNode then address (lib.head dataVlans) node else null;
      control = if multiNode then address controlVlan node else null;
      gateway =
        if spec ? gateway then
          address (lib.findFirst (v: shared v spec.gateway) null dataVlans) spec.gateway
        else
          null;
      reach = if spec ? reach then map (address (lib.head dataVlans)) spec.reach else null;
    }
  ) topo.nodes;

  storage = pick "storage" disks;
  suites = {
    inherit candidate;
  }
  // lib.optionalAttrs (baseline != null) { inherit baseline; };

  cfg = {
    inherit
      name
      hw
      disks
      limits
      nets
      topology
      profile
      reps
      workloads
      threshold
      failOnRegression
      allowOversubscribe
      globalTimeout
      ;
    inherit (topo) shaped;
    nodes = lib.mapAttrs (
      _: n:
      removeAttrs n [
        "gateway"
        "reach"
      ]
    ) nodes;
    variants = lib.mapAttrs (_: s: { inherit (s) hasDriver benches; }) suites;
    criterion =
      if criterion == null then
        null
      else
        {
          benches = null;
          args = [ ];
        }
        // criterion;
    p2p = {
      scenarios = topo.p2p;
      stores = [ "eventlog" ];
      # Appending to an oplog store costs O(log size); this keeps a run in the minutes.
      count = 500;
      valueBytes = 1024;
      reps = 3;
      partitionSecs = 30;
      timeoutSecs = 600;
      args = [ ];
    }
    // p2p;
    # The values behind the names, so a result explains itself.
    profiles = {
      hardware = pick "hardware" (lib.unique (lib.mapAttrsToList (_: n: n.hwName) nodes));
      inherit storage;
      network = pick "network" nets;
      limits = pick "limits" limits;
    };
  };

  test = pkgs.testers.runNixOSTest {
    name = "guardian-bench-${name}";
    inherit globalTimeout;
    # Never fall back to TCG: its numbers are meaningless.
    qemu.forceAccel = true;

    nodes = lib.mapAttrs (_: node: {
      imports = [ ./node.nix ];
      _module.args.bench = {
        inherit
          node
          storage
          tools
          suites
          controlVlan
          ;
        inherit (profiles) network limits;
      };
    }) nodes;

    testScript = lib.concatStringsSep "\n" [
      (builtins.readFile ./testlib.py)
      "CFG: dict = json.loads(${builtins.toJSON (builtins.toJSON cfg)})"
      (builtins.readFile (if script != null then script else ./scenarios + "/${topo.scenario}.py"))
      "bench_main(scenario)"
    ];

    passthru = {
      inherit cfg;
      runner = mkRunner {
        inherit name;
        inherit (test) driver;
        revs = lib.mapAttrs (_: s: s.rev) suites;
        diskMiB =
          lib.length nodeNames
          * (1024 + lib.foldl' (sum: d: sum + (d.sizeMiB or 0)) 0 (lib.attrValues storage));
        memoryMiB = lib.foldl' (sum: n: sum + n.hw.memorySize) 0 (lib.attrValues nodes);
      };
    };
  };
in
assert lib.assertMsg (
  multiNode -> lib.length disks == 1
) "${name}: multi-node scenarios take exactly one disk profile";
assert lib.assertMsg (
  multiNode -> nets != [ ]
) "${name}: multi-node scenarios need a network profile";
test
