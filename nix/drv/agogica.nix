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
    substitute src/completion.zsh completion.zsh --replace-fail @agogica@ $out/bin/agogica
    installShellCompletion --cmd agogica --zsh completion.zsh
  '';
  meta = {
    description = "Per-device acceleration curve, key bindings and scroll modes for Linux mice and trackballs";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "agogica";
    platforms = lib.platforms.linux;
  };
}
