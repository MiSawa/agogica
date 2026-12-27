{ ... }:
{
  perSystem =
    { pkgs, ... }:
    {
      packages = rec {
        default = agogica;
        agogica = pkgs.callPackage ./drv/agogica.nix { };
      };
    };
}
