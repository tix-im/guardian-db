# The runner half of gungraun (ex iai-callgrind). Library and runner must have the same version, so
# the version comes from Cargo.lock; an unknown one fails evaluation with a hint instead of failing
# inside the benchmark.
{
  lib,
  rustPlatform,
  fetchCrate,
  version ? "0.20.0",
}:
let
  hashes = {
    "0.20.0" = {
      crate = "sha256-XZHnq0t5XI/lSAdtP0UYxcaaV/YVZOmT/E7YQWX7jOU=";
      cargo = "sha256-nYOFsVAuLw13XObUO4mS4edlv5N/BSHRYPPS1N7y0Os=";
    };
  };
  hash =
    hashes.${version}
      or (throw "gungraun-runner ${version} (from Cargo.lock) has no hashes in nix/pkgs/gungraun-runner.nix");
in
rustPlatform.buildRustPackage {
  pname = "gungraun-runner";
  inherit version;
  src = fetchCrate {
    pname = "gungraun-runner";
    inherit version;
    hash = hash.crate;
  };
  cargoHash = hash.cargo;

  # The crate's tests need valgrind and a cargo workspace around them.
  doCheck = false;

  meta = {
    description = "Runner binary for gungraun callgrind/DHAT benchmarks";
    homepage = "https://github.com/gungraun/gungraun";
    license = with lib.licenses; [
      asl20
      mit
    ];
    mainProgram = "gungraun-runner";
    platforms = lib.platforms.linux;
  };
}
