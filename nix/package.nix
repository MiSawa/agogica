{
  lib,
  rustPlatform,
  callPackage,
}:

let
  package = rustPlatform.buildRustPackage {
    pname = "rubato";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./Cargo.toml
        ./Cargo.lock
        ./src
      ];
    };
    cargoLock.lockFile = ./Cargo.lock;
    meta = {
      description = "Per-device pointer acceleration curve for evdev relative pointers";
      mainProgram = "rubato";
      platforms = lib.platforms.linux;
    };
  };
in
lib.extendDerivation true {
  # nix build ./modules/dot#rubato.tests.vm (or .settings-required)
  tests.vm = callPackage ./test.nix { rubato = package; };
  tests.settings-required = callPackage ./settings-required.nix { rubato = package; };
} package
