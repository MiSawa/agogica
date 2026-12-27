{
  config,
  lib,
  pkgs,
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
        type = lib.types.enum [
          "linear"
          "lut"
        ];
        default = "linear";
        description = ''
          `linear`: Raw Accel "Linear" in gain mode. The gain (slope of output speed) is 1
          up to `offset`, then rises by `2 * accel` per count/ms, up to `cap`.
          `accel = 0` is no acceleration. `accel` and `offset` must be set.
          `lut`: output speeds at 0, `step`, 2 * `step`, ... joined by straight lines.
          `step` and `points` must be set.
          Speeds are counts per millisecond; the output is scaled by `sens`. A key that must
          be set and is not, or a key of the other mode, fails the build.
        '';
      };
      sens = lib.mkOption {
        type = lib.types.number;
        default = 1.0;
        description = "Output scale, applied after the curve.";
      };
      sens_x = number "Extra output scale for the horizontal axis, on top of `sens`. Unset is 1.";
      sens_y = number "Extra output scale for the vertical axis, on top of `sens`. Unset is 1.";
      domain_x = number ''
        Weight of horizontal motion, once turned by `angle_x` and `angle_y`, when measuring
        the speed the curve reads (Raw Accel's Domain), e.g. to even out axes of different
        resolution. Does not scale the motion.
        Unset is 1.
      '';
      domain_y = number "Like `domain_x`, for the vertical axis.";
      angle_x = number ''
        Degrees to turn the direction of horizontal counts, clockwise on screen, from -180
        to 180. It is the correction: when rolling the ball sideways drifts the cursor 10
        degrees clockwise, set -10. Applied first: the curve reads the speed of the corrected
        motion, and `domain_x`/`domain_y` and `sens_x`/`sens_y` act on the corrected axes.
        Must be within 45 degrees of `angle_y`; the same value in both is a plain rotation.
        Unset is 0.
      '';
      angle_y = number "Like `angle_x`, for the direction of vertical counts.";
      accel = number "Linear, must be set: gain growth per count/ms (0 or more).";
      offset = number "Linear, must be set: speed in counts/ms below which there is no acceleration.";
      cap = number "Linear: highest gain (at least 1). Unset for no cap.";
      step = number "Lut, must be set: spacing of the points in counts/ms.";
      points = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.number);
        default = null;
        description = "Lut, must be set: output speeds, at least 2, starting at 0 and never decreasing.";
      };
    };
  };

  pointerOption =
    option:
    lib.mkOption {
      type = pointerType;
      # Left out, a submodule option would take its empty value, which has no curve.
      default = throw "services.agogica.${option}.pointer: not set";
      defaultText = lib.literalMD "none, must be set";
      description = "How motion moves the cursor. See `agogica show <name>` for a value to paste here.";
    };

  settingsFile =
    name: dev:
    let
      generated = tomlFormat.generate "agogica-${name}.toml" {
        pointer = lib.filterAttrs (_: v: v != null) dev.pointer;
      };
    in
    pkgs.runCommand "agogica-${name}.toml" { nativeBuildInputs = [ cfg.package ]; } ''
      agogica check ${generated}
      cp ${generated} $out
    '';

  rule = name: dev: ''
    ACTION=="add|change", SUBSYSTEM=="input", KERNEL=="event*", ENV{ID_INPUT_MOUSE}=="1", DEVPATH!="/devices/virtual/input/*", SUBSYSTEMS=="input", ATTRS{id/vendor}=="${lib.toLower dev.vendor}", ATTRS{id/product}=="${lib.toLower dev.product}", ENV{AGOGICA_NAME}="${name}"
  '';
  pointer = ''ACTION=="add|change", SUBSYSTEM=="input", KERNEL=="event*"'';
  rules =
    # change events keep the properties of the earlier event, so clear the name first.
    ''
      ${pointer}, ENV{AGOGICA_NAME}=""
    ''
    + lib.concatStrings (lib.mapAttrsToList rule cfg.devices)
    + lib.optionalString (cfg.default != null) ''
      ${pointer}, ENV{ID_INPUT_MOUSE}=="1", DEVPATH!="/devices/virtual/input/*", ENV{ID_INPUT_POINTINGSTICK}!="1", ENV{ID_INPUT_KEY}!="1", ENV{ID_INPUT_KEYBOARD}!="1", ENV{AGOGICA_NAME}=="", ENV{AGOGICA_NAME}="default"
    ''
    + ''
      ${pointer}, ENV{AGOGICA_NAME}!="", TAG+="systemd", ENV{SYSTEMD_WANTS}+="agogica-$env{AGOGICA_NAME}@%k.service"
    '';
  instances = cfg.devices // lib.optionalAttrs (cfg.default != null) { inherit (cfg) default; };

  service = name: dev: {
    description = "Pointer curve for ${name} (%I)";
    bindsTo = [ "dev-input-%i.device" ];
    after = [
      "dev-input-%i.device"
      "systemd-tmpfiles-setup.service"
    ];
    restartTriggers = [ config.environment.etc."agogica/${name}.toml".source ];
    # Another program may hold the grab for a while, and each failed start is a restart:
    # do not count them, or the instance would stay failed after five.
    startLimitIntervalSec = 0;
    serviceConfig = {
      # A uaccess tag on uinput (Steam's rule) has logind add a user ACL entry while the
      # node is 0600, and chmod on a file with an ACL changes only the mask, so group::
      # stays ---. A named-group entry does not depend on group::.
      ExecStartPre = "+${pkgs.acl}/bin/setfacl -m g:uinput:rw /dev/uinput";
      ExecStart = "${lib.getExe cfg.package} run ${name} /dev/input/%i";
      Restart = "on-failure";
      # From a second up to ten, so that a start that keeps failing is not tried every second.
      RestartSec = 1;
      RestartSteps = 4;
      RestartMaxDelaySec = 10;
      # The nodes are root:input and /dev/uinput is root:uinput, opened through the
      # supplementary groups. PrivateDevices would hide both /dev/input and /dev/uinput
      # (systemd.exec(5)).
      DynamicUser = true;
      SupplementaryGroups = [
        "input"
        "uinput"
      ];
      DevicePolicy = "closed";
      DeviceAllow = [
        "/dev/input/%i rw"
        "/dev/uinput rw"
      ];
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
    enable = lib.mkEnableOption "per-device pointer acceleration curves (agogica)";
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
      type = lib.types.nullOr (lib.types.submodule { options.pointer = pointerOption "default"; });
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
      description = "Pointers to give a curve, by name. The virtual device is called \"agogica <name>\".";
      type = lib.types.attrsOf (
        lib.types.submodule (
          { name, ... }:
          {
            options = {
              vendor = lib.mkOption {
                type = hex4;
                example = "0782";
                description = "USB/Bluetooth vendor id, 4 hex digits (udevadm info -a: ATTRS{id/vendor}).";
              };
              product = lib.mkOption {
                type = hex4;
                example = "001b";
                description = "Product id, 4 hex digits (ATTRS{id/product}).";
              };
              pointer = pointerOption "devices.${name}";
            };
          }
        )
      );
    };
  };

  config = lib.mkIf cfg.enable {
    assertions =
      lib.mapAttrsToList (name: _: {
        # agogica refuses other names, and the instance would fail on every start.
        assertion = builtins.match "[A-Za-z0-9_][A-Za-z0-9_-]{0,63}" name != null;
        message = "services.agogica.devices.${name}: the name may only have letters, digits, - and _, may not start with -, and may not be longer than 64 characters.";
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
      lib.mapAttrs' (name: dev: lib.nameValuePair "agogica-${name}@" (service name dev)) instances
      // {
        # udev acts on SYSTEMD_WANTS when a device appears, so a device that is already
        # plugged in when a device entry is added would not get an instance. Replay the
        # rules and start what they name.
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
          ++ lib.mapAttrsToList (name: _: config.systemd.units."agogica-${name}@.service".unit) instances;
          path = [ config.systemd.package ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
          };
          script = ''
            udevadm trigger --action=change --subsystem-match=input --sysname-match='event*'
            udevadm settle
            for node in /dev/input/event*; do
              wants=$(udevadm info --query=property --property=SYSTEMD_WANTS --value "$node") || continue
              # An instance the node no longer names (a mouse moved to another entry) still
              # holds the grab, so the one it names now could not start.
              for unit in $(systemctl list-units --plain --no-legend --state=active,activating "agogica-*@''${node##*/}.service" | cut -d' ' -f1); do
                case " $wants " in
                  *" $unit "*) ;;
                  *) systemctl stop "$unit" || true ;;
                esac
              done
              for unit in $wants; do
                case $unit in
                  agogica-*@event*.service) systemctl start --no-block "$unit" ;;
                esac
              done
            done
          '';
        };
      };
  };
}
