{
  description = "guardian-db: benchmark suite and NixOS VM benchmark matrix";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
      rust-overlay,
    }:
    let
      inherit (nixpkgs) lib;

      perSystem = lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (
        system:
        import ./nix {
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          inherit crane;
          rev = self.rev or self.dirtyRev or "unknown";
        }
      );
      output = name: lib.mapAttrs (_: outputs: outputs.${name}) perSystem;
    in
    {
      packages = output "packages";
      apps = output "apps";
      checks = output "checks";
      devShells = output "devShells";
      legacyPackages = output "legacyPackages";
      lib = output "lib";
      formatter = lib.mapAttrs (_: outputs: outputs.formatter) perSystem;
    };
}
