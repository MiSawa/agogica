{
  lib,
  rustPlatform,
}:

rustPlatform.buildRustPackage {
  pname = "agogica";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  meta = {
    description = "Per-device pointer acceleration curve for evdev relative pointers";
    mainProgram = "agogica";
    platforms = lib.platforms.linux;
  };
}
