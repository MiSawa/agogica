# Settings without pointer must fail at eval, not later in `agogica check` at build, and
# that must not keep the options from being documented.
{
  lib,
  nixos,
  nixosOptionsDoc,
  runCommand,
  agogica,
}:

let
  evaluates =
    name: settings:
    (builtins.tryEval
      (nixos {
        imports = [ ../module.nix ];
        services.agogica = {
          enable = true;
          package = agogica;
        }
        // settings;
        boot.loader.grub.enable = false;
        fileSystems."/" = {
          device = "none";
          fsType = "tmpfs";
        };
        system.stateVersion = "26.11";
      }).config.environment.etc."agogica/${name}.toml".source.drvPath
    ).success;
  device =
    extra:
    evaluates "x" {
      devices.x = {
        vendor = "0001";
        product = "0002";
      }
      // extra;
    };
  default = extra: evaluates "default" { default = extra; };
  pointer.accel = 0.5;
  docs = nixosOptionsDoc {
    options = { inherit ((nixos ../module.nix).options.services) agogica; };
  };
in
assert lib.assertMsg (device { inherit pointer; }) "a device with pointer does not evaluate";
assert lib.assertMsg (!device { }) "a device without pointer evaluates";
assert lib.assertMsg (default { inherit pointer; }) "a default with pointer does not evaluate";
assert lib.assertMsg (!default { }) "a default without pointer evaluates";
runCommand "agogica-pointer-required" { } "ln -s ${docs.optionsJSON} $out"
