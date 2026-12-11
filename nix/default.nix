# All flake outputs for one system.
{
  pkgs,
  crane,
  rev,
}:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;

  mkSuite = import ./rust.nix { inherit pkgs crane; };
  suite = mkSuite { inherit rev; };

  profiles = lib.genAttrs [ "hardware" "storage" "network" "limits" "topologies" ] (
    name: import (./bench/profiles + "/${name}.nix")
  );
  mkBenchTest = import ./bench/mk-bench-test.nix {
    inherit pkgs suite profiles;
  };
  scenarios = import ./bench/scenarios.nix;
  # A curated scenario with some arguments replaced (used by bench-ab).
  mkScenario = name: overrides: mkBenchTest ({ inherit name; } // scenarios.${name} // overrides);
  tests = lib.mapAttrs (name: _: mkScenario name { }) scenarios;

  # The callgrind layer exists once Cargo.lock has gungraun.
  gungraun = lib.findFirst (p: p.name == "gungraun") null (lib.importTOML ../Cargo.lock).package;
  gungraun-runner = pkgs.callPackage ./pkgs/gungraun-runner.nix { inherit (gungraun) version; };
  callgrind = lib.optionalAttrs (gungraun != null) {
    inherit gungraun-runner;
    bench-icount = suite.mkIcount gungraun-runner;
  };

  # nix run .#bench-ab -- <base-rev> <scenario>
  bench-ab = pkgs.writeShellApplication {
    name = "bench-ab";
    runtimeInputs = [ pkgs.git ];
    text = ''
      [ $# -eq 2 ] || { echo "usage: bench-ab <base-rev> <scenario>   (in a guardian-db checkout)" >&2; exit 1; }
      repo=$(git rev-parse --show-toplevel)
      base=$(git -C "$repo" rev-parse --verify "$1^{commit}")
      export BENCH_AB_REPO=$repo BENCH_AB_BASE=$base BENCH_AB_SCENARIO=$2
      # shellcheck disable=SC2016 # ''${repo} is for Nix
      runner=$(nix build --impure --no-link --print-out-paths --print-build-logs --expr '
        let
          repo = builtins.getEnv "BENCH_AB_REPO";
          rev = builtins.getEnv "BENCH_AB_BASE";
          lib = (builtins.getFlake "git+file://''${repo}").lib.${system};
        in
        (lib.mkScenario (builtins.getEnv "BENCH_AB_SCENARIO") {
          baseline = lib.mkSuite {
            inherit rev;
            src = builtins.fetchGit { url = "file://''${repo}"; inherit rev; allRefs = true; };
          };
        }).runner')
      exec "$runner/bin/bench-$2"
    '';
  };
in
{
  packages = {
    guardian-bench-suite = suite;
    default = suite;
  }
  // callgrind
  // lib.mapAttrs' (name: test: lib.nameValuePair "bench-${name}" test.runner) tests
  // lib.mapAttrs' (name: test: lib.nameValuePair "bench-${name}-vm" test) tests;

  apps =
    lib.mapAttrs
      (_: drv: {
        type = "app";
        program = lib.getExe drv;
        meta.description = "Run the ${drv.name} VM benchmark and write ./bench-results";
      })
      (
        lib.mapAttrs' (name: test: lib.nameValuePair "bench-${name}" test.runner) tests
        // {
          inherit bench-ab;
        }
      );

  # Not walked by `nix flake show` or `nix flake check`.
  legacyPackages.benchVm = import ./bench/matrix.nix { inherit lib profiles mkBenchTest; };

  checks = {
    suite-build = suite;
    # Building a driver type-checks and lints its test script, building a runner runs shellcheck;
    # neither needs KVM.
    bench-drivers = pkgs.linkFarm "guardian-bench-drivers" (
      {
        inherit bench-ab;
      }
      // lib.mapAttrs (_: test: test.driver) tests
      // lib.mapAttrs' (name: test: lib.nameValuePair "bench-${name}" test.runner) tests
    );
    bench-smoke-vm = tests.smoke;
  };

  devShells.default = pkgs.mkShell {
    packages = [
      (import ./toolchain.nix {
        inherit pkgs;
        extensions = [
          "rust-analyzer"
          "rust-src"
        ];
      })
    ]
    ++ lib.optional (gungraun != null) gungraun-runner
    ++ (with pkgs; [
      cargo-flamegraph
      cargo-nextest
      critcmp
      fio
      gnuplot
      hyperfine
      iperf3
      jq
      nixfmt
      perf
      samply
      valgrind
    ]);
  };

  lib = {
    inherit
      mkBenchTest
      mkScenario
      mkSuite
      profiles
      ;
  };

  formatter = pkgs.nixfmt;
}
