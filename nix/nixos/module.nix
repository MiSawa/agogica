{
  config,
  lib,
  pkgs,
  utils,
  ...
}:
let
  cfg = config.services.agogica;
  tomlFormat = pkgs.formats.toml { };
  hex4 = lib.types.strMatching "[0-9a-fA-F]{4}";

  number =
    description:
    lib.mkOption {
      type = lib.types.nullOr lib.types.number;
      default = null;
      inherit description;
    };

  pointerType = lib.types.submodule {
    options = {
      mode = lib.mkOption {
        type = lib.types.nullOr (
          lib.types.enum [
            "linear"
            "lut"
          ]
        );
        default = null;
        description = ''
          When unset, there is no acceleration and curve keys must not be set.
          `linear`: Raw Accel "Linear" in gain mode. The gain (slope of output speed) is 1
          up to `offset`, then rises by `2 * accel` per count/ms, up to `cap`.
          `accel = 0` is no acceleration. `accel` and `offset` must be set.
          `lut`: output speeds at 0, `step`, 2 * `step`, ... joined by straight lines.
          `step` and `points` must be set.
          Speeds are counts per millisecond, after `calib`; the output is scaled by `sens`.
          A key that must be set and is not, or a key of another mode, fails the build.
        '';
      };
      sens = number ''
        Output scale: the preference on screen. Applied after the curve, so it does not
        change the speed the curve reads. Unset is 1.
      '';
      sens_x = number "Extra output scale for the horizontal axis, on top of `sens`. Unset is 1.";
      sens_y = number "Extra output scale for the vertical axis, on top of `sens`. Unset is 1.";
      calib = number ''
        Calibration: scales the device's counts before the curve, once the motion is turned
        by `angle_x` and `angle_y`. It scales the motion, and the curve reads the speed of
        the result. It normalises the DPI, so that the settings of a curve can be reused
        across devices. Unset is 1.
      '';
      calib_x = number ''
        Extra calibration for the horizontal axis, on top of `calib`: with `calib_y`, it
        brings the counts to units that the user feels as equal on both axes, for a device
        whose axes are different physical motions, such as a roller mouse. Unset is 1.
      '';
      calib_y = number "Like `calib_x`, for the vertical axis.";
      angle_x = number ''
        Degrees to turn the direction of horizontal counts, clockwise on screen, from -180
        to 180. It is the correction: when rolling the ball sideways drifts the cursor 10
        degrees clockwise, set -10. Applied first: the curve reads the speed of the corrected
        motion, and `calib_x`/`calib_y` and `sens_x`/`sens_y` act on the corrected axes.
        Must be within 45 degrees of `angle_y`; the same value in both is a plain rotation.
        Unset is 0.
      '';
      angle_y = number "Like `angle_x`, for the direction of vertical counts.";
      accel = number "Linear, must be set: half the gain growth per count/ms (0 or more).";
      offset = number "Linear, must be set: speed in counts/ms below which there is no acceleration.";
      cap = number "Linear: highest gain (at least 1). Unset for no cap.";
      step = number "Lut, must be set: spacing of the points in counts/ms.";
      points = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.number);
        default = null;
        description = "Lut, must be set: output speeds, from 2 to 1024 of them, starting at 0 and never decreasing.";
      };
    };
  };

  pointerOption = lib.mkOption {
    type = pointerType;
    default = { };
    description = "How motion moves the cursor. When unset, motion passes through unchanged. `agogica show <name> --format nix` prints the settings in force as an entry of `devices`, or as `default`, to paste into the configuration.";
  };

  whole =
    low: high: description:
    lib.mkOption {
      type = lib.types.nullOr (lib.types.ints.between low high);
      default = null;
      inherit description;
    };

  string =
    example: description:
    lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      inherit example description;
    };

  scrollOption = lib.mkOption {
    default = { };
    example = {
      step = 20;
    };
    description = "How motion scrolls while a scroll mode of `keys` is in force.";
    type = lib.types.submodule {
      options = {
        step = number ''
          The motion that makes one notch of a wheel, in counts after `pointer.calib`,
          from 0.01 to 1000000. A larger step scrolls more slowly. Unset is 15.
        '';
        window = number ''
          The distance over which a snap mode reads the direction of the motion, in
          counts after `pointer.calib`, from 1 to 1000000: motion further back than this
          counts for little. A larger window is slower to snap and to release. Unset is 30.
        '';
        snap_angle = number ''
          Degrees from an axis, more than 0 and less than `release_angle`: keep moving
          at less than this angle from an axis, and a snap mode that was released goes
          back to one axis (its own, for `scroll_snap_x` and `scroll_snap_y`). Unset is 15.
        '';
        release_angle = number ''
          Degrees from an axis, more than `snap_angle` and less than 45: keep moving at
          more than this angle from the axis that a snap mode is snapped to, and it will
          release the other axis and scroll on both. Unset is 35.
        '';
        idle_ms = whole 1 60000 ''
          Milliseconds without motion after which scrolling starts again as when the
          mode was entered, without what was left of a notch. Unset is 300.
        '';
      };
    };
  };

  keysOption = lib.mkOption {
    default = { };
    example = {
      BTN_SIDE = "KEY_HOME";
      BTN_EXTRA = {
        hold = "scroll_y";
        tap = "BTN_MIDDLE";
      };
      BTN_TASK.toggle = "scroll";
    };
    description = ''
      What the keys and buttons of the device do, by their kernel names (`BTN_SIDE`,
      `KEY_HOME`). A key that is not named here passes unchanged. The name of another
      key sends that key in its place. An attribute set says how the key enters a mode,
      in which the motion scrolls and the pointer stays: `scroll` on both axes,
      `scroll_x` sideways only, `scroll_y` up and down only. The snap modes scroll on
      one axis while the motion keeps along it, and on both while it is at an angle
      (`scroll.snap_angle`, `scroll.release_angle`): `scroll_snap_x` and
      `scroll_snap_y` start on their axis and come back to it, and `scroll_snap`
      takes the axis that the motion is along. In the set, `hold` names
      the mode that is in force while the key is held, and `toggle` the mode that each
      press enters, or leaves when it is in force; a set has one of the two. With
      `hold`, `tap` names a key to press and release when the key is let go within
      `tap_ms` milliseconds (200 when unset, from 0 to 10000) and before the motion
      made one notch. These settings are read when the device is grabbed, and
      `agogica try` does not change them. An unknown name, or a set without `hold` or
      `toggle`, fails the build.
    '';
    type = lib.types.attrsOf (
      lib.types.either lib.types.str (
        lib.types.submodule {
          options = {
            hold = string "scroll_y" ''
              The mode that is in force while the key is held. The key itself sends
              nothing. Not together with `toggle`.
            '';
            toggle = string "scroll" ''
              The mode that each press of the key enters, or leaves when it is in force.
              A key with `hold` takes over while it is held.
            '';
            tap = string "BTN_MIDDLE" ''
              With `hold`: the key to press and release when the key is let go within
              `tap_ms` and before the motion made one notch (`scroll.step`).
            '';
            tap_ms = whole 0 10000 ''
              With `hold`: the milliseconds within which letting go counts for `tap`.
              Unset is 200.
            '';
          };
        }
      )
    );
  };

  # The settings, which `default` has too: what a device has besides how it is matched
  # and `grabKeyboard`.
  settingsOptions = {
    pointer = pointerOption;
    scroll = scrollOption;
    keys = keysOption;
  };

  settingsFile =
    name: dev:
    let
      # An option that is unset is null, at any depth, and TOML has no null.
      settings = lib.filterAttrsRecursive (_: v: v != null) {
        inherit (dev) pointer scroll keys;
      };
      generated = tomlFormat.generate "agogica-${name}.toml" settings;
    in
    pkgs.runCommand "agogica-${name}.toml" { nativeBuildInputs = [ cfg.package ]; } ''
      agogica check ${generated}
      cp ${generated} $out
    '';

  node = ''ACTION=="add|change", SUBSYSTEM=="input", KERNEL=="event*"'';
  # A node of a plugged device of that vendor and product. Its clones have the same ids.
  ofDevice =
    dev:
    ''DEVPATH!="/devices/virtual/input/*", SUBSYSTEMS=="input", ATTRS{id/vendor}=="${lib.toLower dev.vendor}", ATTRS{id/product}=="${lib.toLower dev.product}"'';
  # What tells a plugged device from another of its model, the same on each of its nodes.
  # It is part of the names of the links and of the instance, so it has no dot, after
  # which NixOS would not find the template of an instance to start it again at a switch,
  # no - and nothing else that systemd would escape in the name of a link's unit. The
  # last line that matches counts, and each has a line of its own: the keys of one line
  # that look at parents must all match the same parent. udev does not store a property
  # whose name starts with a dot.
  address = lib.concatStringsSep ":" (lib.replicate 6 "[0-9A-Fa-f][0-9A-Fa-f]");
  physical =
    # The interfaces of a USB device, which have a node each, are of one USB device: the
    # numbers of its bus and of the device on it.
    ''
      ${node}, SUBSYSTEMS=="usb", ATTRS{busnum}=="?*", ATTRS{devnum}=="?*", ENV{.AGOGICA_DEVICE}="usb$attr{busnum}:$attr{devnum}"
    ''
    # A Bluetooth device says its address, and may hang under the USB device of the
    # adapter with every other, so the address counts over that. The device chooses what
    # it says, so only an address is taken: nothing else gets into a path or a unit name.
    + ''
      ${node}, SUBSYSTEMS=="input", ATTRS{uniq}=="${address}", ENV{.AGOGICA_DEVICE}="mac$attr{uniq}"
    '';
  # The template of the instances of an entry. A switch starts the instances of a
  # template that changed again under their ids, which a change of grabKeyboard leaves
  # without links: with another name, the old template is gone and its instances are only
  # stopped. The name of a device has no colon, so no other entry has this template.
  template = name: dev: "agogica-${name}${lib.optionalString dev.grabKeyboard ":keyboard"}";
  # A node that an instance serves is named with the entry, the side of the device that
  # it is, and the id of the instance: the node itself, or with grabKeyboard the device,
  # which is the same on both sides.
  line =
    name: dev: match: side:
    let
      id = if dev.grabKeyboard then "$env{.AGOGICA_DEVICE}" else "%k";
    in
    ''
      ${node}, ${match}, ENV{AGOGICA_NAME}="${name}", ENV{AGOGICA_TEMPLATE}="${template name dev}", ENV{AGOGICA_SIDE}="${side}", ENV{AGOGICA_ID}="${id}"
    '';
  rule =
    name: dev:
    let
      of = is: line name dev "${is}, ${ofDevice dev}";
    in
    of ''ENV{ID_INPUT_MOUSE}=="1"'' "pointer"
    + lib.optionalString dev.grabKeyboard (
      of ''ENV{ID_INPUT_KEYBOARD}=="1", ENV{ID_INPUT_MOUSE}!="1"'' "keyboard"
    );
  # What `default` serves: a plugged mouse that no entry names, and that is neither a
  # pointing stick nor a node with keys.
  unnamed = ''ENV{ID_INPUT_MOUSE}=="1", DEVPATH!="/devices/virtual/input/*", ENV{ID_INPUT_POINTINGSTICK}!="1", ENV{ID_INPUT_KEY}!="1", ENV{ID_INPUT_KEYBOARD}!="1", ENV{AGOGICA_NAME}==""'';
  rules =
    lib.optionalString (lib.any (dev: dev.grabKeyboard) (lib.attrValues cfg.devices)) physical
    + lib.concatStrings (lib.mapAttrsToList rule cfg.devices)
    + lib.optionalString (cfg.default != null) (line "default" instances.default unnamed "pointer")
    # Each side wants the instance, which so starts when the last of them comes. A node
    # with a name and no id, as its device could not be told from another, is not served.
    + ''
      ${node}, ENV{AGOGICA_ID}!="", SYMLINK+="agogica/$env{AGOGICA_NAME}/$env{AGOGICA_ID}/$env{AGOGICA_SIDE}", TAG+="systemd", ENV{SYSTEMD_WANTS}+="$env{AGOGICA_TEMPLATE}@$env{AGOGICA_ID}.service"
    '';
  # `default` has no keyboard: it could only be found by a vendor and a product.
  instances =
    cfg.devices
    // lib.optionalAttrs (cfg.default != null) {
      default = cfg.default // {
        grabKeyboard = false;
      };
    };

  # An instance serves the nodes that udev links under its name and its id. Of the
  # devices, it may open only these, /dev/uinput and what `DevicePolicy=closed` leaves
  # open to all, such as /dev/null and /dev/urandom: systemd looks the links up when the
  # instance starts. It is bound to the pointer's link, and a start waits for that. A
  # start without the keyboard's link fails at once, and the keyboard's node starts the
  # instance when it comes: bound to that link as well, a start would wait for it, also
  # for one that never comes, as when a switch that set grabKeyboard starts the instance
  # of a node again. The instance stops when either link goes.
  service =
    name: dev:
    let
      keyboard = dev.grabKeyboard;
      link = side: "/dev/agogica/${name}/%i/${side}";
      # The id needs no escaping, and the name may have a -.
      unit = side: "${utils.escapeSystemdPath "/dev/agogica/${name}"}-%i-${side}.device";
      keyboardUnit = lib.optional keyboard (unit "keyboard");
    in
    {
      description = "agogica for ${name} (%I)";
      bindsTo = [ (unit "pointer") ];
      requisite = keyboardUnit;
      unitConfig.StopPropagatedFrom = keyboardUnit;
      after = [
        (unit "pointer")
        "systemd-tmpfiles-setup.service"
      ]
      ++ keyboardUnit;
      restartTriggers = [ config.environment.etc."agogica/${name}.toml".source ];
      # Another program may hold the grab for a while, and each failed start is a restart:
      # do not count them, or the instance would stay failed after five.
      startLimitIntervalSec = 0;
      serviceConfig = {
        ExecStart =
          "${lib.getExe cfg.package} daemon ${name} ${link "pointer"}"
          + lib.optionalString keyboard " --keyboard ${link "keyboard"}";
        Restart = "on-failure";
        # From a second up to ten, so that a start that keeps failing is not tried every second.
        RestartSec = 1;
        RestartSteps = 4;
        RestartMaxDelaySec = 10;
        # An instance that does not stop when its device is unplugged is killed before the
        # number of its node is likely to be that of another device.
        TimeoutStopSec = 2;
        # Its memory holds what was typed on the keyboard.
        LimitCORE = 0;
        # The nodes are root:input and /dev/uinput is root:uinput, opened through the
        # supplementary groups. PrivateDevices would hide both /dev/input and /dev/uinput
        # (systemd.exec(5)).
        DynamicUser = true;
        SupplementaryGroups = [
          "input"
          "uinput"
        ];
        DevicePolicy = "closed";
        # The nodes are only read: the grab and the other requests of evdev ask for no
        # write access, and the daemon opens them for reading.
        DeviceAllow = [
          "/dev/uinput rw"
          "${link "pointer"} r"
        ]
        ++ lib.optional keyboard "${link "keyboard"} r";
        CapabilityBoundingSet = "";
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateNetwork = true;
        IPAddressDeny = "any";
        RestrictAddressFamilies = "none";
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged @resources"
        ];
        UMask = "0077";
        # It uses about 3M. A member of overrideGroup chooses what it reads.
        MemoryMax = "64M";
      };
    };
in
{
  options.services.agogica = {
    enable = lib.mkEnableOption "agogica, which gives each mouse or trackball its own acceleration curve, key bindings and scroll modes";
    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ../drv/agogica.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ../drv/agogica.nix { }";
      description = "The agogica package.";
    };
    overrideGroup = lib.mkOption {
      type = lib.types.str;
      default = "wheel";
      description = ''
        Members of this group may run `agogica try` and `agogica reset`, which write
        /run/agogica without a rebuild.
      '';
    };
    default = lib.mkOption {
      type = lib.types.nullOr (lib.types.submodule { options = settingsOptions; });
      default = null;
      description = ''
        The settings for every relative pointer that no entry of `devices` matches, except
        pointing sticks and nodes that also carry keys. The virtual device is called "agogica default" and keeps the mouse's
        bus, vendor and product ids, so desktop settings keyed by id cannot name it ahead of
        time and may add their own acceleration; give such a mouse a `devices` entry instead.
        Unset leaves those pointers alone.
      '';
    };
    devices = lib.mkOption {
      default = { };
      description = "Pointers to give settings, by name. The virtual device is called \"agogica <name>\".";
      type = lib.types.attrsOf (
        lib.types.submodule {
          options = {
            vendor = lib.mkOption {
              type = hex4;
              example = "1234";
              description = "USB/Bluetooth vendor id, 4 hex digits (udevadm info -a: ATTRS{id/vendor}).";
            };
            product = lib.mkOption {
              type = hex4;
              example = "abcd";
              description = "Product id, 4 hex digits (ATTRS{id/product}).";
            };
            grabKeyboard = lib.mkOption {
              type = lib.types.bool;
              default = false;
              description = ''
                Also grab the keyboard that is part of the device, so that `keys` may name
                its keys. This is for a mouse whose extra buttons send keys from a second
                input device, a keyboard. The keys that are not bound come out of a second
                virtual device, "agogica <name> keyboard". udev finds the two nodes of a
                device by its USB device or by its Bluetooth address, and the service can
                open only these two. Two devices of this model are served each on its
                own, unless they share one USB device, such as a receiver, which is not
                supported, and neither is a device with more than one keyboard node or
                more than one mouse node: each would claim the one link, and which of
                them is grabbed may change from plug to plug. A device that has neither a
                USB device nor a Bluetooth address,
                or that has no keyboard node, is not served. A button for which the
                device sends the press and the release together cannot be held.
              '';
            };
          }
          // settingsOptions;
        }
      );
    };
  };

  config = lib.mkIf cfg.enable {
    assertions =
      lib.mapAttrsToList (name: _: {
        # agogica refuses other names, and the instance would fail on every start. 61
        # characters are what leaves the name of the keyboard's clone, "agogica <name>
        # keyboard", within the 78 bytes that the evdev crate asserts of a clone's name.
        assertion = builtins.match "[A-Za-z0-9_][A-Za-z0-9_-]{0,60}" name != null;
        message = "services.agogica.devices.${name}: the name may only have letters, digits, - and _, may not start with -, and may not be longer than 61 characters.";
      }) cfg.devices
      # Each entry gets a udev rule, and the last rule that matches names the device.
      ++
        lib.mapAttrsToList
          (id: names: {
            assertion = lib.length names == 1;
            message = "services.agogica.devices: ${lib.concatStringsSep " and " names} have the same vendor and product, ${id}.";
          })
          (
            lib.groupBy (name: with cfg.devices.${name}; lib.toLower "${vendor}:${product}") (
              lib.attrNames cfg.devices
            )
          )
      ++ [
        {
          assertion = !(cfg.devices ? default);
          message = "services.agogica.devices.default: the name is reserved, use services.agogica.default.";
        }
        {
          # tmpfiles does not create /run/agogica for a group that does not exist.
          assertion = config.users.groups ? ${cfg.overrideGroup};
          message = "services.agogica.overrideGroup: ${cfg.overrideGroup} is not a group of users.groups.";
        }
      ];

    hardware.uinput.enable = true;
    environment.systemPackages = [ cfg.package ];

    environment.etc = lib.mapAttrs' (
      name: dev: lib.nameValuePair "agogica/${name}.toml" { source = settingsFile name dev; }
    ) instances;

    systemd.tmpfiles.rules = [ "d /run/agogica 0775 root ${cfg.overrideGroup} -" ];

    # 99-local runs after 60-input-id.rules, which sets ID_INPUT_MOUSE.
    services.udev.extraRules = rules;

    systemd.services =
      lib.mapAttrs' (name: dev: lib.nameValuePair "${template name dev}@" (service name dev)) instances
      // {
        # systemd starts what a node wants when the node appears and at each of its change
        # events while that is not active, and udev names what a node wants when it runs
        # the rules. So that a device that is plugged already gets the instance of new
        # rules, and loses the links of the old, with which their instance stops, run the
        # rules again. The switch waits until udev is done.
        agogica-attach = lib.mkIf (instances != { }) {
          description = "Start agogica for pointers that are already present";
          wantedBy = [ "multi-user.target" ];
          after = [
            "systemd-udevd.service"
            "systemd-tmpfiles-setup.service"
          ];
          # Also the templates, so that instances that failed under an older one start again.
          restartTriggers = [
            rules
          ]
          ++ lib.mapAttrsToList (
            name: dev: config.systemd.units."${template name dev}@.service".unit
          ) instances;
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = "${config.systemd.package}/bin/udevadm trigger --settle --action=change --subsystem-match=input --sysname-match=event*";
          };
        };
      };
  };
}
