# What must evaluate: settings with and without each part, and the options' documentation.
# And what must not: the settings that the module's assertions refuse.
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
      imports = [ ../nixos/module.nix ];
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
  refusals =
    settings:
    lib.filter (lib.hasPrefix "services.agogica") (
      map (a: a.message) (lib.filter (a: !a.assertion) (system settings).assertions)
    );
  refused =
    part: settings:
    let
      messages = refusals settings;
    in
    lib.assertMsg (
      lib.length messages == 1 && lib.hasInfix part (lib.head messages)
    ) "expected one refusal with \"${part}\", got: ${lib.concatStringsSep " | " messages}";
  pointer.sens = 0.5;
  scroll.step = 20;
  keys = {
    BTN_SIDE = "KEY_HOME";
    BTN_EXTRA = {
      hold = "scroll_y";
      tap = "BTN_MIDDLE";
    };
    BTN_TASK.toggle = "scroll";
  };
  device = vendor: product: { inherit vendor product pointer; };
  # What the keyboard of a device adds to what its instance may open.
  keyboard =
    dev:
    let
      c = system { devices.x = dev; };
    in
    {
      inherit (c.systemd.services."agogica-x@".serviceConfig) ExecStart DeviceAllow;
      rule = lib.hasInfix "agogica/x/keys" c.services.udev.extraRules;
      unit = c.systemd.services ? "agogica-keys-x";
    };
  docs = nixosOptionsDoc {
    options = { inherit ((nixos ../nixos/module.nix).options.services) agogica; };
  };
in
assert lib.assertMsg (evaluates "x" {
  devices.x = device "0001" "0002";
}) "a device with pointer does not evaluate";
assert lib.assertMsg (evaluates "x" {
  devices.x = removeAttrs (device "0001" "0002") [ "pointer" ];
}) "a device without pointer does not evaluate";
assert lib.assertMsg (evaluates "default" {
  default = { inherit pointer; };
}) "a default with pointer does not evaluate";
assert lib.assertMsg (evaluates "default" {
  default = { };
}) "a default without pointer does not evaluate";
assert lib.assertMsg (evaluates "x" {
  devices.x = device "0001" "0002" // {
    inherit scroll keys;
  };
}) "a device with scroll and keys does not evaluate";
assert lib.assertMsg (evaluates "default" {
  default = { inherit scroll keys; };
}) "a default with scroll and keys does not evaluate";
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
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  with keyboard (device "0001" "0002");
  !rule
  && !unit
  && !lib.hasInfix "--keyboard" ExecStart
  &&
    DeviceAllow == [
      "/dev/input/%i rw"
      "/dev/uinput rw"
    ]
) "a device without grabKeyboard has something of a keyboard";
assert lib.assertMsg (
  with keyboard (device "0001" "0002" // { grabKeyboard = true; });
  rule
  && unit
  && lib.hasSuffix " /dev/input/%i --keyboard /dev/agogica/x/keys" ExecStart
  && lib.elem "/dev/agogica/x/keys rw" DeviceAllow
) "a device with grabKeyboard lacks something of its keyboard";
runCommand "agogica-eval" { } "ln -s ${docs.optionsJSON} $out"
