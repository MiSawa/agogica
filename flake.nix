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
            settings-required = pkgs.callPackage ./nix/tests/settings-required.nix {
              agogica = self'.packages.default;
            };
          };
        };
    };
}
