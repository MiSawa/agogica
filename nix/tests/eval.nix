# written without being run, 2026-12-27; remove this line once it has passed
# What must fail at evaluation. Settings without pointer, which would otherwise fail later,
# in `agogica check` at build; that must not keep the options from being documented. And
# the settings that the module's assertions refuse.
{
  lib,
  nixos,
  nixosOptionsDoc,
  runCommand,
  agogica,
}:

let
  system =
    settings:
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
    }).config;
  evaluates =
    name: settings:
    (builtins.tryEval (system settings).environment.etc."agogica/${name}.toml".source.drvPath).success;
  # The messages of the module's assertions that fail.
  refusals =
    settings:
    lib.filter (lib.hasPrefix "services.agogica") (
      map (a: a.message) (lib.filter (a: !a.assertion) (system settings).assertions)
    );
  # Refused once, with a message that has `part`.
  refused =
    part: settings:
    let
      messages = refusals settings;
    in
    lib.assertMsg (
      lib.length messages == 1 && lib.hasInfix part (lib.head messages)
    ) "expected one refusal with \"${part}\", got: ${lib.concatStringsSep " | " messages}";
  pointer.accel = 0.5;
  device = vendor: product: { inherit vendor product pointer; };
  docs = nixosOptionsDoc {
    options = { inherit ((nixos ../module.nix).options.services) agogica; };
  };
in
assert lib.assertMsg (evaluates "x" { devices.x = device "0001" "0002"; }) "a device with pointer does not evaluate";
assert lib.assertMsg (!evaluates "x" {
  devices.x = removeAttrs (device "0001" "0002") [ "pointer" ];
}) "a device without pointer evaluates";
assert lib.assertMsg (evaluates "default" { default = { inherit pointer; }; }) "a default with pointer does not evaluate";
assert lib.assertMsg (!evaluates "default" { default = { }; }) "a default without pointer evaluates";
assert lib.assertMsg (
  refusals {
    devices = {
      a = device "abcd" "0001";
      b = device "ABCD" "0002";
      ${lib.strings.replicate 64 "c"} = device "abcd" "0003";
    };
    default = { inherit pointer; };
  } == [ ]
) "settings that are in order are refused";
assert refused "same vendor and product" {
  devices.a = device "abcd" "0001";
  devices.b = device "ABCD" "0001";
};
assert refused "longer than 64" { devices.${lib.strings.replicate 65 "c"} = device "0001" "0002"; };
assert refused "may not start with -" { devices."-a" = device "0001" "0002"; };
assert refused "reserved" { devices.default = device "0001" "0002"; };
assert refused "nosuch is not a group" { overrideGroup = "nosuch"; };
runCommand "agogica-eval" { } "ln -s ${docs.optionsJSON} $out"
