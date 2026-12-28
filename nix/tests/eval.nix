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
  # What the instance of a device is bound to, may open and runs, and the rules of udev.
  unit =
    dev:
    let
      c = system { devices.x = dev; };
      service = c.systemd.services."agogica-x@";
    in
    {
      inherit (service) bindsTo after;
      inherit (service.serviceConfig) ExecStart DeviceAllow;
      rules = c.services.udev.extraRules;
    };
  pointerLink = "/dev/agogica/%i/pointer";
  keysLink = "/dev/agogica/%i/keys";
  pointerUnit = "dev-agogica-%i-pointer.device";
  keysUnit = "dev-agogica-%i-keys.device";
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
  with unit (device "0001" "0002");
  bindsTo == [ pointerUnit ]
  && lib.elem pointerUnit after
  && lib.hasSuffix " daemon x ${pointerLink}" ExecStart
  &&
    DeviceAllow == [
      "/dev/uinput rw"
      "${pointerLink} rw"
    ]
  && lib.hasInfix ''ENV{AGOGICA_NAME}="x", ENV{AGOGICA_KEY}="%k"'' rules
  && !lib.hasInfix "/keys" rules
) "a device without grabKeyboard is not served by its node alone";
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  with unit (device "0001" "0002" // { grabKeyboard = true; });
  bindsTo == [
    pointerUnit
    keysUnit
  ]
  && lib.all (dep: lib.elem dep after) bindsTo
  && lib.hasSuffix " daemon x ${pointerLink} --keyboard ${keysLink}" ExecStart
  &&
    DeviceAllow == [
      "/dev/uinput rw"
      "${pointerLink} rw"
      "${keysLink} rw"
    ]
  && lib.hasInfix ''ENV{AGOGICA_NAME}="x", ENV{AGOGICA_KEY}="$env{.AGOGICA_DEVICE}"'' rules
  && lib.hasInfix ''SYMLINK+="agogica/$env{.AGOGICA_DEVICE}/keys", TAG+="systemd"'' rules
) "a device with grabKeyboard is not served by its two nodes";
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  with system {
    devices.x = device "0001" "0002" // {
      grabKeyboard = true;
    };
    default = { };
  };
  lib.hasInfix ''ENV{AGOGICA_NAME}="default", ENV{AGOGICA_KEY}="%k"'' services.udev.extraRules
  && systemd.services."agogica-default@".bindsTo == [ pointerUnit ]
  && lib.attrNames (lib.filterAttrs (name: _: lib.hasPrefix "agogica-" name) systemd.services) == [
    "agogica-attach"
    "agogica-default@"
    "agogica-x@"
  ]
) "the default is not served by the node, or there is a unit besides the instances and agogica-attach";
runCommand "agogica-eval" { } "ln -s ${docs.optionsJSON} $out"
