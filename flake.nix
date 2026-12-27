{
  description = "Per-device pointer acceleration curves for Linux mice and trackballs";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-26.11";
    systems.url = "github:nix-systems/default-linux";
    flake-parts.url = "github:hercules-ci/flake-parts";
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import inputs.systems;
      flake.nixosModules.default = ./nix/module.nix;
      perSystem =
        { pkgs, self', ... }:
        {
          packages.default = pkgs.callPackage ./nix/package.nix { };
          checks = {
            package = self'.packages.default;
            vm = pkgs.callPackage ./nix/tests/vm.nix { agogica = self'.packages.default; };
            eval = pkgs.callPackage ./nix/tests/eval.nix { agogica = self'.packages.default; };
            lint = self'.packages.default.overrideAttrs (old: {
              name = "agogica-lint";
              nativeBuildInputs = old.nativeBuildInputs ++ [
                pkgs.clippy
                pkgs.rustfmt
              ];
              buildPhase = ''
                cargo fmt --check
                cargo clippy --offline --all-targets -- -D warnings
              '';
              doCheck = false;
              installPhase = "touch $out";
              dontFixup = true;
            });
          };
        };
    };
}
