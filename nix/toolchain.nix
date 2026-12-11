# The Rust toolchain used by every Nix output.
#
# Deliberately not a `rust-toolchain.toml`: rustup honours that file, so it would override the
# toolchain matrix of the upstream CI for everyone who does not use Nix.
{
  pkgs,
  channel ? "1.100.0",
  extensions ? [ ],
}:
pkgs.rust-bin.stable.${channel}.default.override { inherit extensions; }
