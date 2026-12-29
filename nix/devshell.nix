{ inputs, ... }:
{
  imports = [ inputs.devshell.flakeModule ];
  perSystem =
    { pkgs, ... }:
    {
      devshells.default = {
        packages = [
          pkgs.cargo
          pkgs.rustc
          pkgs.clippy
          pkgs.rustfmt
          pkgs.rust-analyzer
          # rustc links with cc, and devshell has no stdenv to bring one.
          pkgs.gcc
          pkgs.cargo-release
        ];
      };
    };
}
