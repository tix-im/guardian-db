# The benchmark suite as one derivation: release binaries plus every criterion bench executable,
# under stable names, so a VM (or a second machine) can run them without cargo.
#
# `src` is a parameter so an A/B run can build its baseline from another revision with the same
# Nix code, toolchain and feature set.
{
  pkgs,
  crane,
}:
{
  src ? ./..,
  channel ? "1.100.0",
  rev ? "unknown",
}:
let
  inherit (pkgs) lib;

  craneLib = (crane.mkLib pkgs).overrideToolchain (
    _: import ./toolchain.nix { inherit pkgs channel; }
  );

  # Only what cargo needs: editing docs, tests' fixtures or Nix files must not rebuild the suite.
  sourceDirs = [
    ".cargo"
    "Cargo.lock"
    "Cargo.toml"
    "benches"
    "guardian-bench"
    "guardian-compute-sdk"
    "guardian-compute-sdk-macros"
    "guardian-db-derive"
    "src"
  ];
  cleanSrc = lib.cleanSourceWith {
    inherit src;
    name = "guardian-db-source";
    filter =
      path: _:
      lib.elem (lib.head (lib.splitString "/" (lib.removePrefix "${toString src}/" (toString path)))) sourceDirs;
  };

  hasDriver = builtins.pathExists (src + "/guardian-bench/Cargo.toml");
  readToml = path: builtins.fromTOML (builtins.readFile (src + path));
  rootManifest = readToml "/Cargo.toml";

  # Left out on purpose: compute-nn*, embedding-onnx (download ONNX Runtime at build time),
  # compute-llm, embedding, rag (need external services) and sentinel (TUI).
  wantedFeatures = [
    "odm"
    "sql"
    "pgwire"
    "supabase"
    "compute"
    "vector-index"
    "encryption"
    "fts-index"
  ];
  # A baseline revision may predate a feature.
  rootFeatures = lib.filter (f: rootManifest.features ? ${f}) wantedFeatures;
  driverManifest = readToml "/guardian-bench/Cargo.toml";
  driverFeatures = lib.filter (f: (driverManifest.features or { }) ? ${f}) [
    "sql"
    "pgwire"
    "fork-stores"
  ];

  # Every feature transitively enabled in `manifest` by `names`, so `required-features` can be
  # evaluated the way cargo does.
  enabledFeatures =
    manifest: names:
    map (x: x.key) (
      builtins.genericClosure {
        startSet = map (key: { inherit key; }) (names ++ [ "default" ]);
        operator = { key }: map (key: { inherit key; }) (manifest.features.${key} or [ ]);
      }
    );
  benchNames =
    manifest: features:
    map (b: b.name) (
      lib.filter (
        b: lib.subtractLists (enabledFeatures manifest features) (b.required-features or [ ]) == [ ]
      ) (manifest.bench or [ ])
    );

  benches =
    benchNames rootManifest rootFeatures
    ++ lib.optionals hasDriver (benchNames driverManifest driverFeatures);

  features =
    map (f: "guardian-db/${f}") rootFeatures
    ++ lib.optionals hasDriver (map (f: "guardian-bench/${f}") driverFeatures);

  selection = lib.escapeShellArgs (
    [
      "--locked"
      "--package=guardian-db"
    ]
    ++ lib.optional hasDriver "--package=guardian-bench"
    ++ [ "--features=${lib.concatStringsSep "," features}" ]
  );

  # The two invocations share a feature selection and both use cargo's release-equivalent
  # defaults, so they also share one dependency build. Benches are named explicitly: cargo then
  # fails on a missing target instead of silently skipping it.
  cargoCommands = ''
    cargo build --profile release ${selection} --bins \
      --message-format json-render-diagnostics > "$TMPDIR/bins.json"
    cargo bench --no-run ${selection} ${
      lib.concatMapStringsSep " " (b: "--bench ${lib.escapeShellArg b}") benches
    } \
      --message-format json-render-diagnostics > "$TMPDIR/benches.json"
  '';

  commonArgs = {
    pname = "guardian-bench-suite";
    version = rootManifest.package.version;
    src = cleanSrc;
    strictDeps = true;
    doCheck = false;
    # Line tables keep `perf`/`samply` profiles readable and do not change generated code.
    env = {
      CARGO_PROFILE_RELEASE_DEBUG = "line-tables-only";
      CARGO_PROFILE_BENCH_DEBUG = "line-tables-only";
      CARGO_PROFILE_RELEASE_STRIP = "none";
      CARGO_PROFILE_BENCH_STRIP = "none";
    };
  };

  # Instruction counts under callgrind are near-deterministic, so unlike wall-clock results they
  # belong in an ordinary cached derivation: no VM, no KVM.
  mkIcount =
    gungraun-runner:
    let
      callgrindArgs = commonArgs // {
        pname = "guardian-bench-icount";
        nativeBuildInputs = [
          gungraun-runner
          pkgs.valgrind
        ];
      };
      benches = lib.filter (lib.hasPrefix "cg_") (
        benchNames driverManifest (driverFeatures ++ [ "callgrind" ])
      );
      cargoBench = "cargo bench ${selection},guardian-bench/callgrind ${
        lib.concatMapStringsSep " " (b: "--bench ${lib.escapeShellArg b}") benches
      }";
    in
    craneLib.mkCargoDerivation (
      callgrindArgs
      // {
        cargoArtifacts = craneLib.buildDepsOnly (
          callgrindArgs // { buildPhaseCargoCommand = "${cargoBench} --no-run"; }
        );
        doInstallCargoArtifacts = false;
        buildPhaseCargoCommand = ''
          export GUNGRAUN_RUNNER=${lib.getExe gungraun-runner}
          export GUNGRAUN_HOME=$out/gungraun GUNGRAUN_SAVE_SUMMARY=json
          mkdir -p "$out"
          ${cargoBench} 2>&1 | tee "$out/icount.log"
        '';
        installPhaseCommand = ''
          ${suite}/bin/guardian-bench --out "$out/icount.json" \
            collect --callgrind-home "$out/gungraun"
        '';
      }
    );

  manifest = builtins.toJSON {
    inherit benches features channel;
    version = rootManifest.package.version;
    driver = hasDriver;
  };

  suite = craneLib.mkCargoDerivation (
    commonArgs
    // {
      cargoArtifacts = craneLib.buildDepsOnly (commonArgs // { buildPhaseCargoCommand = cargoCommands; });
      buildPhaseCargoCommand = cargoCommands;

      nativeBuildInputs = [ pkgs.jq ];
      doInstallCargoArtifacts = false;
      dontStrip = true;
      inherit manifest;
      expectedBenches = lib.concatStringsSep " " benches;

      installPhaseCommand = ''
        libexec=$out/libexec/guardian-bench
        share=$out/share/guardian-bench
        mkdir -p "$out/bin" "$libexec" "$share"

        # usage: install_artifacts <messages.json> <target kind> <directory>
        # Compressed line tables: they are ~300 MB per executable otherwise, and name store paths
        # (compiler, vendored sources) that would end up in every guest's closure.
        install_artifacts() {
          jq -r --arg kind "$2" '
            select(.reason == "compiler-artifact" and .executable != null)
            | select(.target.kind | index($kind)) | "\(.target.name) \(.executable)"' "$1" |
            while read -r name exe; do
              objcopy --compress-debug-sections=zlib "$exe" "$3/$name"
            done
        }
        install_artifacts "$TMPDIR/bins.json" bin "$out/bin"
        install_artifacts "$TMPDIR/benches.json" bench "$libexec"

        for bench in $expectedBenches; do
          test -x "$libexec/$bench" || { echo "bench $bench was not built" >&2; exit 1; }
        done

        rustc -vV > "$share/rustc.txt"
        jq --rawfile rustc "$share/rustc.txt" '. + {rustc: $rustc}' <<< "$manifest" \
          > "$share/manifest.json"
      '';

      passthru = {
        inherit
          benches
          hasDriver
          rev
          mkIcount
          ;
      };
    }
  );
in
suite
