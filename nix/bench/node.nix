# NixOS module for one benchmark guest. `bench` is this node's resolved description from
# mk-bench-test.nix.
{
  config,
  lib,
  pkgs,
  bench,
  ...
}:
let
  inherit (bench) node storage;
  multiNode = node.dataVlans != [ ];
  disks = lib.filterAttrs (_: disk: disk.kind == "disk") storage;
  ifname = index: "eth${toString index}";
  dataIfs = lib.imap1 (i: _: ifname i) node.dataVlans;
  controlIf = ifname (lib.length dataIfs + 1);
in
{
  virtualisation = {
    inherit (node.hw) cores memorySize;
    diskSize = 4096;
    graphics = false;
    # Data plane first: netem and `machine.block()` act on eth1.
    vlans = node.dataVlans ++ lib.optional multiNode bench.controlVlan;

    emptyDiskImages = lib.mapAttrsToList (name: disk: {
      size = disk.sizeMiB;
      driveConfig = {
        driveExtraOpts = {
          # Expanded by the VM's start script. The runner sets `none` (O_DIRECT), so the host's
          # page cache never serves "disk" reads. Sandboxed harness checks take what always works:
          # QEMU cannot do O_DIRECT on every filesystem a build directory may be on (bcachefs).
          cache = "\${GUARDIAN_BENCH_DISK_CACHE:-writeback}";
          discard = "ignore"; # keep prefilled clusters allocated
        }
        // lib.mapAttrs' (key: value: lib.nameValuePair "throttling.${key}" (toString value)) disk.throttle;
        deviceExtraOpts.serial = "bench-${name}";
      };
    }) disks;
  };

  boot = {
    kernelModules = [
      "act_mirred"
      "cls_matchall"
      "dm_delay"
      "ifb"
      "ptp_kvm"
      "sch_ingress"
      "sch_netem"
    ];
    supportedFilesystems = lib.unique (lib.mapAttrsToList (_: disk: disk.fs) disks);
    # The test framework asks for acpi_pm, whose reads trap to the host (~1 µs each). The last
    # occurrence on the command line wins.
    kernelParams = lib.mkAfter [ "clocksource=kvm-clock" ];
    # A memory-limited cell must be OOM-killed, not panic the guest.
    kernel.sysctl."vm.panic_on_oom" = 0;
  };

  systemd.oomd.enable = false;
  # The framework forwards the journal to the serial console at debug level; that is slow, and
  # benchmark output goes to files anyway.
  services.journald.extraConfig = lib.mkAfter "MaxLevelConsole=warning";

  networking = {
    useDHCP = false; # also leaves the framework's user-mode NIC (eth0) unaddressed
    firewall.enable = false;

    defaultGateway = lib.mkIf (node.gateway != null) {
      address = node.gateway;
      interface = "eth1";
    };
    nat = lib.mkIf (lib.length dataIfs > 1) {
      enable = true;
      internalInterfaces = [ (lib.head dataIfs) ];
      externalInterface = lib.last dataIfs;
    };

    nftables = lib.mkIf multiNode {
      enable = true;
      tables.bench = {
        family = "inet";
        content = ''
          # The control plane is unshaped. Without this rule iroh would discover it as a second
          # path between peers and route replication around the emulated network.
          chain control-in {
            type filter hook input priority filter;
            iifname "${controlIf}" meta l4proto udp drop
          }
          chain control-out {
            type filter hook output priority filter;
            oifname "${controlIf}" meta l4proto udp drop
          }
        ''
        + lib.optionalString (node.reach != null) ''
          chain reach-in {
            type filter hook input priority filter;
            iifname "eth1" ip saddr != { ${lib.concatStringsSep ", " node.reach} } drop
            iifname "eth1" meta l4proto udp meta nfproto ipv6 drop
          }
        ''
        + lib.optionalString config.networking.nat.enable ''
          chain no-inbound {
            type filter hook forward priority filter;
            iifname "${lib.last dataIfs}" ct state new drop
          }
        '';
      };
    };
  };

  nix.enable = false;
  documentation.enable = false;

  environment.systemPackages = [
    bench.suites.candidate
    bench.tools
    pkgs.ethtool
    pkgs.fio
    pkgs.iperf3
    pkgs.jq
  ];
  environment.etc = {
    "guardian-bench/profiles.json".text = builtins.toJSON {
      inherit storage;
      inherit (bench) network limits;
    };
  }
  // lib.mapAttrs' (
    variant: suite: lib.nameValuePair "guardian-bench/suites/${variant}" { source = suite; }
  ) bench.suites;
}
