# A device entry without settings must fail at eval, not later in `rubato check` at build.
{
  lib,
  nixos,
  runCommand,
  rubato,
}:

let
  etcSource =
    device:
    (nixos {
      imports = [ ../../modules/rubato.nix ];
      services.rubato = {
        enable = true;
        package = rubato;
        devices.x = device;
      };
      boot.loader.grub.enable = false;
      fileSystems."/" = {
        device = "none";
        fsType = "tmpfs";
      };
      system.stateVersion = "26.11";
    }).config.environment.etc."rubato/x.toml".source.drvPath;
  evaluates = device: (builtins.tryEval (etcSource device)).success;
  ids = {
    vendor = "0001";
    product = "0002";
  };
in
assert lib.assertMsg (evaluates (ids // { settings.accel = 0.5; })) "a device with settings does not evaluate";
assert lib.assertMsg (!evaluates ids) "a device without settings evaluates";
runCommand "rubato-settings-required" { } "touch $out"
