{ ... }:
{
  perSystem =
    { pkgs, self', ... }:
    let
      inherit (self'.packages) agogica;
    in
    {
      checks = {
        # The build runs the unit tests.
        inherit agogica;

        clippy = agogica.overrideAttrs (old: {
          pname = "agogica-clippy";
          nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
          doCheck = false;
          buildPhase = ''
            runHook preBuild
            cargo clippy --offline --all-targets -- -D warnings
            runHook postBuild
          '';
          installPhase = "touch $out";
          dontFixup = true;
        });

        eval = pkgs.callPackage ./tests/eval.nix { inherit agogica; };

        vm = pkgs.callPackage ./tests/vm.nix { inherit agogica; };
      };
    };
}
