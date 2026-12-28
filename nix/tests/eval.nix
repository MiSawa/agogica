# What must evaluate: settings with and without each part, and the options' documentation.
# And what must not: the settings that the module's assertions refuse. And what must not
# build: a settings file that `agogica check` refuses.
{
  lib,
  nixos,
  nixosOptionsDoc,
  runCommand,
  testers,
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
    name: dev:
    let
      c = system { devices.${name} = dev; };
      service =
        c.systemd.services."agogica-${name}${lib.optionalString (dev.grabKeyboard or false) ":keyboard"}@";
    in
    {
      inherit (service) bindsTo requisite after;
      inherit (service.unitConfig) StopPropagatedFrom;
      inherit (service.serviceConfig) ExecStart DevicePolicy DeviceAllow;
      rules = c.services.udev.extraRules;
    };
  # The rules of a `default` beside an entry, and the line of them that says what it serves.
  defaultRules =
    (system {
      devices.x = device "0001" "0002";
      default = { inherit pointer; };
    }).services.udev.extraRules;
  defaultLine = lib.findFirst (lib.hasInfix ''ENV{AGOGICA_NAME}="default"'') "" (
    lib.splitString "\n" defaultRules
  );
  # What the lines of the rules give a property, in their order.
  given =
    property: rules:
    lib.concatMap (
      line:
      let
        value = builtins.match ''.* ENV[{]${property}[}]="([^"]*)".*'' line;
      in
      lib.optionals (value != null) value
    ) (lib.splitString "\n" rules);
  pointerLink = "/dev/agogica/x/%i/pointer";
  keyboardLink = "/dev/agogica/x/%i/keyboard";
  pointerUnit = "dev-agogica-x-%i-pointer.device";
  keyboardUnit = "dev-agogica-x-%i-keyboard.device";
  # A key of a curve without its mode: the options take it, and the settings file does not.
  # It is built here to fail, and leaves the log of its build.
  badSettings =
    testers.testBuildFailure
      (system {
        devices.x = device "0001" "0002" // {
          pointer.accel = 1;
        };
      }).environment.etc."agogica/x.toml".source;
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
      ${lib.strings.replicate 61 "c"} = device "abcd" "0003";
    };
    default = { inherit pointer; };
  } == [ ]
) "settings that are in order are refused";
assert refused "same vendor and product" {
  devices.a = device "abcd" "0001";
  devices.b = device "ABCD" "0001";
};
assert refused "longer than 61" { devices.${lib.strings.replicate 62 "c"} = device "0001" "0002"; };
assert refused "may not start with -" { devices."-a" = device "0001" "0002"; };
assert refused "reserved" { devices.default = device "0001" "0002"; };
assert refused "nosuch is not a group" { overrideGroup = "nosuch"; };
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  # The line of the entry comes first, so that its devices have their name by then.
  given "AGOGICA_NAME" defaultRules == [
    "x"
    "default"
  ]
  && lib.all (match: lib.hasInfix match defaultLine) [
    ''DEVPATH!="/devices/virtual/input/*"''
    ''ENV{AGOGICA_NAME}==""''
  ]
) "default does not leave out the clones and the devices that an entry names";
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  with unit "x" (device "0001" "0002");
  bindsTo == [ pointerUnit ]
  && requisite == [ ]
  && StopPropagatedFrom == [ ]
  && lib.elem pointerUnit after
  && lib.hasSuffix " daemon x ${pointerLink}" ExecStart
  # Of the devices, only what is allowed here, and the nodes for reading only.
  && DevicePolicy == "closed"
  &&
    DeviceAllow == [
      "/dev/uinput rw"
      "${pointerLink} r"
    ]
  && given "AGOGICA_SIDE" rules == [ "pointer" ]
  && given "AGOGICA_ID" rules == [ "%k" ]
  && given "AGOGICA_TEMPLATE" rules == [ "agogica-x" ]
  && given "[.]AGOGICA_DEVICE" rules == [ ]
) "a device without grabKeyboard is not served by its node alone";
# written without being run, 2026-12-28; remove this line once it has passed
assert lib.assertMsg (
  with unit "x" (device "0001" "0002" // { grabKeyboard = true; });
  bindsTo == [ pointerUnit ]
  && requisite == [ keyboardUnit ]
  && StopPropagatedFrom == [ keyboardUnit ]
  && lib.all (dep: lib.elem dep after) [
    pointerUnit
    keyboardUnit
  ]
  && lib.hasSuffix " daemon x ${pointerLink} --keyboard ${keyboardLink}" ExecStart
  &&
    DeviceAllow == [
      "/dev/uinput rw"
      "${pointerLink} r"
      "${keyboardLink} r"
    ]
  &&
    given "AGOGICA_SIDE" rules == [
      "pointer"
      "keyboard"
    ]
  && lib.unique (given "AGOGICA_ID" rules) == [ "$env{.AGOGICA_DEVICE}" ]
  && lib.unique (given "AGOGICA_TEMPLATE" rules) == [ "agogica-x:keyboard" ]
  # The two nodes are of one USB device, or of one Bluetooth address, which counts over
  # the USB device of the adapter. A dot in the id of an instance would hide its template
  # from a switch of NixOS.
  &&
    given "[.]AGOGICA_DEVICE" rules == [
      "usb$attr{busnum}:$attr{devnum}"
      "mac$attr{uniq}"
    ]
  && lib.all (id: !lib.hasInfix "." id) (given "[.]AGOGICA_DEVICE" rules)
) "a device with grabKeyboard is not served by its two nodes, under an id without a dot";
assert lib.assertMsg (
  (unit "a-b" (device "0001" "0002")).bindsTo == [ "dev-agogica-a\\x2db-%i-pointer.device" ]
) "the unit of a link is not named with the name of the device escaped";
runCommand "agogica-eval" { inherit badSettings; } ''
  grep -F 'pointer.accel: needs pointer.mode' $badSettings/testBuildFailure.log
  ln -s ${docs.optionsJSON} $out
''
