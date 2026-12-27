{
  lib,
  rustPlatform,
  installShellFiles,
}:

rustPlatform.buildRustPackage {
  pname = "agogica";
  version = (lib.importTOML ../../Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../src
    ];
  };
  cargoLock.lockFile = ../../Cargo.lock;
  nativeBuildInputs = [ installShellFiles ];
  postInstall = ''
    substitute ${./completion.zsh} completion.zsh --replace-fail @agogica@ $out/bin/agogica
    installShellCompletion --cmd agogica --zsh completion.zsh
  '';
  meta = {
    description = "Per-device pointer acceleration curve for evdev relative pointers";
    mainProgram = "agogica";
    platforms = lib.platforms.linux;
  };
}
