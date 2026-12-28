{
  testers,
  python3,
  agogica,
}:

let
  py = python3.withPackages (ps: [ ps.evdev ]);
in
testers.runNixOSTest {
  name = "agogica";

  nodes.machine =
    { lib, pkgs, ... }:
    {
      imports = [ ../nixos/module.nix ];
      services.agogica = {
        enable = true;
        package = agogica;
        devices.test = {
          # The fake mouse has 12ab: sysfs writes ids in lower case.
          vendor = "12AB";
          product = "5678";
          pointer = {
            mode = "linear";
            sens = 0.12;
            accel = 0.6;
            offset = 1.6;
            cap = 10.0;
          };
          # The fake mouse has three buttons, and the left one is left as it is.
          keys = {
            BTN_RIGHT = "KEY_HOME";
            BTN_MIDDLE = {
              hold = "scroll_y";
              tap = "BTN_MIDDLE";
              # `collect` sends a release 0.3 s after the press.
              tap_ms = 10000;
            };
          };
        };
        # A mouse whose extra buttons are the keys of a keyboard that is part of it. The
        # name has a -, which systemd escapes in the names of the units of the links.
        devices.with-keys = {
          vendor = "12ab";
          product = "5679";
          pointer.sens = 0.12;
          keys = {
            KEY_F1.hold = "scroll_y";
            KEY_F2 = {
              hold = "scroll_y";
              tap = "KEY_X";
              # `stroke` sends the release at once.
              tap_ms = 10000;
            };
          };
          grabKeyboard = true;
        };
        default = {
          pointer.sens = 0.5;
          keys.BTN_MIDDLE.hold = "scroll_snap_y";
        };
      };
      specialisation = {
        sens.configuration.services.agogica.devices.test.pointer.sens = lib.mkForce 0.3;
        nodev.configuration.services.agogica.devices = lib.mkForce { };
        plain.configuration.services.agogica.devices.with-keys.grabKeyboard = lib.mkForce false;
      };
      boot.kernelModules = [ "uhid" ];
      environment.systemPackages = [
        py
        pkgs.libinput
      ];
      programs.zsh.enable = true;
      users.users.alice = {
        isNormalUser = true;
        extraGroups = [ "wheel" ];
      };
      users.users.bob.isNormalUser = true;
    };

  # One machine for every subtest: they share its boot and the mice that stay plugged, so
  # they run in this order, and each names the mice that it uses. Each but the last of a
  # mouse, which unplugs it, leaves the instance of the mouse running on the base settings.
  #
  # Nothing waits a length of time for the daemon. What it does is waited for in its
  # journal, after a cursor taken before the cause; what a mouse sends, with a mark that
  # `collect` sends after it.
  # written without being run, 2026-12-28; remove this line once it has passed
  testScript = ''
    import json
    from datetime import timedelta

    TOOLS = "${py}/bin/python3 ${./tools.py}"
    SOON = timedelta(seconds=60)
    # Which settings the daemon says are active.
    BASE = "configured settings"
    TEMP = "temporary changes"
    # Codes of linux/input-event-codes.h.
    REL_WHEEL, REL_WHEEL_HI_RES = 8, 11
    KEY_HOME, BTN_LEFT, BTN_MIDDLE = 102, 272, 274
    # What comes out of 30 counts downwards in scroll_y: two notches.
    SCROLLED = {"frames": [], "keys": [], "wheel": [[REL_WHEEL_HI_RES, -240], [REL_WHEEL, -2]]}
    KEY_A, KEY_X, KEY_F1 = 30, 45, 59
    # The usages by which a HID keyboard reports KEY_A, KEY_F1 and KEY_F2.
    USAGE_A, USAGE_F1, USAGE_F2 = 4, 58, 59


    def su(user, cmd):
        return f"su {user} -s /bin/sh -c '{cmd}'"


    def cursor():
        return machine.succeed("journalctl -n 1 --show-cursor").rsplit("cursor: ", 1)[1].strip()


    def logged(since, unit, text, times=1):
        """Waits until the unit has logged the text that often after the cursor."""
        lines = f"journalctl --no-pager -o cat --after-cursor='{since}' _SYSTEMD_UNIT={unit} | grep -cF '{text}'"
        machine.wait_until_succeeds(f'test "$({lines})" -ge {times}', timeout=SOON)


    def node(name):
        return machine.succeed(f"{TOOLS} node '{name}'").strip()


    def keys(name):
        return json.loads(machine.succeed(f"{TOOLS} keys '{name}'"))


    def wait_keys(name, down):
        machine.wait_until_succeeds(f"test \"$({TOOLS} keys '{name}')\" = '{json.dumps(down)}'", timeout=SOON)


    def watching(name, out):
        """Starts a reader that writes the key events of the device to the file `out`, and names its unit."""
        reader = "watch-" + out.rsplit("/", 1)[1]
        machine.succeed(f"systemd-run --unit={reader} {TOOLS} watch '{name}' {out}")
        machine.wait_until_succeeds(f"grep -x ready {out}", timeout=SOON)
        return reader


    class Mouse:
        """A fake device that is plugged, and the instance that serves it."""

        def __init__(self, device, vendor, product, uniq="", kind="mouse"):
            # What takes the commands of tools.py for the device.
            self.fifo = f"/tmp/{device}.fifo"
            # The names of its nodes. A combo is one HID device with a mouse and a keyboard,
            # whose nodes the kernel names after the device with " Mouse" and " Keyboard".
            self.phys = f"{device} Mouse" if kind == "combo" else device
            self.keyboard = f"{device} Keyboard"
            # What `served` finds: the unit of the instance, and the clone of the mouse, by
            # its name, or by its path where two clones have one name.
            self.unit = ""
            self.virt = ""
            machine.succeed(
                f"mkfifo {self.fifo}",
                f"systemd-run --unit=fake-{device} {TOOLS} fake {self.fifo} {device} {vendor} {product} '{uniq}' {kind}",
            )

        def served(self, since, name, source=BASE, suffix=""):
            """Waits until an instance of the entry `name` has grabbed the mouse, and names its unit, whose template has the suffix."""
            # What udev names the instance by, once it has: the node, or the device when its keyboard is served with it.
            found = f"udevadm info --query=property --property=AGOGICA_ID --value /dev/input/{node(self.phys)}"
            instance = machine.wait_until_succeeds(f"{found} | grep .", timeout=SOON).strip()
            self.unit = f"agogica-{name}{suffix}@{instance}.service"
            self.virt = f"agogica {name}"
            logged(since, self.unit, f'serving as "{self.virt}" with the {source}')
            return self.unit

        def send(self, *cmds):
            machine.succeed(*(f"echo '{c}' > {self.fifo}" for c in cmds))

        def stroke(self, usage):
            """Presses and releases a key of the keyboard in one write: after 250 ms between the two, the kernel repeats the key."""
            machine.succeed(f"printf 'key {usage}\\nkey\\n' > {self.fifo}")

        def collect(self, *cmds):
            """What readers of the mouse ("phys") and of its clone ("out") see of the commands."""
            words = " ".join(f"'{w}'" for w in (self.fifo, self.phys, self.virt, *cmds))
            return json.loads(machine.succeed(f"{TOOLS} collect {words}"))

        def moved(self, *cmds):
            return self.collect(*cmds)["out"]["frames"]

        def pid(self):
            return machine.succeed(f"systemctl show -p MainPID --value {self.unit}").strip()

        def reloaded(self, cmd, source):
            """Runs a command that changes the effective settings, and waits for the instance to take them."""
            since = cursor()
            out = machine.succeed(cmd)
            logged(since, self.unit, f"settings reloaded: {source}")
            return out

        def unplug(self):
            """Destroys the device, with which its instance stops."""
            self.send("destroy")
            machine.wait_until_fails(f"systemctl is-active {self.unit}", timeout=SOON)


    machine.wait_for_unit("multi-user.target")
    base = machine.succeed("readlink -f /run/current-system").strip()
    since = cursor()
    # The mouse of the entry `test`, which stays to the end.
    test = Mouse("test-mouse", "12ab", "5678")
    test.served(since, "test")

    with subtest("udev starts an instance for the mouse by its node, which does not run as root"):
        event = node(test.phys)
        assert test.unit == f"agogica-test@{event}.service", test.unit
        machine.succeed(f"test /dev/agogica/test/{event}/pointer -ef /dev/input/{event}")
        user = machine.succeed(f"ps -o user= -p {test.pid()}").strip()
        assert user != "root", user

    with subtest("a slow frame is scaled by sens, a fast burst by clearly more"):
        assert test.moved("move 100 0") == [[12, 0]]
        frames = test.moved("burst 3 60 -60")
        assert len(frames) == 3 and frames[0][0] > 0, frames
        # More than twice sens, which the curve gives from 4.3 counts/ms: reports of 85
        # counts that are less than 19 ms apart. No more than sens times the cap.
        for fx, fy in frames[1:]:
            assert 0.24 < fx / 60 <= 1.2 and -1.2 <= fy / 60 < -0.24, frames

    with subtest("buttons pass through, and a second reader of the grabbed mouse sees nothing"):
        r = test.collect("move 100 0", "btn 1", "btn 0")
        assert r["phys"] == {"frames": [], "keys": [], "wheel": []}, r
        assert r["out"] == {"frames": [[12, 0]], "keys": [[BTN_LEFT, 1], [BTN_LEFT, 0]], "wheel": []}, r

    with subtest("a button bound to a key comes out as that key"):
        r = test.collect("btn 2", "btn 0")
        assert r["out"] == {"frames": [], "keys": [[KEY_HOME, 1], [KEY_HOME, 0]], "wheel": []}, r

    with subtest("a held button scrolls by the motion, and the pointer stays"):
        # 30 counts are two notches. The release comes too far for a tap.
        r = test.collect("btn 4", "move 0 30", "btn 0")
        assert r["out"] == SCROLLED, r
        assert test.moved("move 100 0") == [[12, 0]]

    with subtest("a held button that is released without motion taps"):
        r = test.collect("btn 4", "btn 0")
        assert r["out"] == {"frames": [], "keys": [[BTN_MIDDLE, 1], [BTN_MIDDLE, 0]], "wheel": []}, r

    with subtest("each click of the mouse's wheel comes with its high-resolution event, once"):
        # In either order: the kernel sends it for a HID wheel, and agogica adds it otherwise.
        r = test.collect("wheel -3")
        assert sorted(r["out"]["wheel"]) == [[REL_WHEEL, -3], [REL_WHEEL_HI_RES, -360]], r

    with subtest("libinput scrolls by the motion under a held button, and by the mouse's wheel"):
        # The fake mouse is a HID one, for whose wheel the kernel sends the high-resolution
        # event itself. That agogica adds it for a wheel without one is tested in core.rs
        # (a_wheel_whose_high_resolution_only_the_clone_has_gets_it_added).
        clone = node(test.virt)
        machine.succeed(
            "systemd-run --unit=libinput-reader -p StandardOutput=file:/tmp/libinput "
            f"stdbuf -oL /run/current-system/sw/bin/libinput debug-events --device /dev/input/{clone}"
        )
        machine.wait_until_succeeds("grep -F DEVICE_ADDED /tmp/libinput", timeout=SOON)
        test.collect("btn 4", "move 0 30", "btn 0", "wheel -1")
        # Downwards only, which leaves the marks out: degrees, then units of 120 a notch.
        down = "grep -F POINTER_SCROLL_WHEEL /tmp/libinput | grep -o 'vert [0-9.]*/[0-9.]*'"
        machine.wait_until_succeeds(f'test "$({down} | wc -l)" -ge 2', timeout=SOON)
        scrolled = machine.succeed(down).split("\n")[:2]
        assert scrolled == ["vert 30.00/240.0", "vert 15.00/120.0"], machine.succeed("cat /tmp/libinput")
        machine.succeed("systemctl stop libinput-reader")

    with subtest("the default curve leaves an absolute pointer alone"):
        tablet = node("QEMU QEMU USB Tablet")
        machine.wait_until_fails(f"systemctl is-active agogica-default@{tablet}.service", timeout=SOON)
        machine.succeed(f"{TOOLS} grab 'QEMU QEMU USB Tablet'")

    def defaults():
        """The instances of `default` that are active."""
        units = machine.succeed("systemctl list-units --plain --no-legend --state=active 'agogica-default@*'")
        return {line.split()[0] for line in units.splitlines()}


    with subtest("a pointer that no entry matches gets the default curve, and neither its clone nor the mouse of an entry does"):
        # The mouse of the machine has one already.
        before = defaults()
        assert f"agogica-default@{node(test.phys)}.service" not in before, before
        since = cursor()
        # A mouse of no entry, for this subtest and the two after it.
        other = Mouse("other-mouse", "beef", "0001")
        other.served(since, "default")
        r = other.collect("move 100 0")
        assert r["out"]["frames"] == [[50, 0]] and r["phys"]["frames"] == [], r
        machine.succeed("udevadm settle")
        assert defaults() - before == {other.unit}, defaults()

    with subtest("a held button of a snap mode scrolls on its axis only while the motion is mostly along it"):
        # 30 counts down are two notches, and the 3 sideways would be 24 units.
        r = other.collect("btn 4", "move 3 30", "btn 0")
        assert r["out"] == SCROLLED, r

    with subtest("without an instance, a reader of the mouse sees its frames"):
        # The control for the reader of a grabbed mouse.
        machine.succeed(f"systemctl stop {other.unit}")
        # Its own clone, as nothing stands between it and a reader.
        other.virt = other.phys
        r = other.collect("move 5 5")
        assert r["phys"]["frames"] == [[5, 5]], r
        other.unplug()

    with subtest("only members of the override group may run agogica try, which names the option to one who is not"):
        status, out = machine.execute(su("bob", "agogica try test pointer.sens=9") + " 2>&1")
        assert status != 0 and "Permission denied" in out and "services.agogica.overrideGroup" in out, (status, out)

    with subtest("agogica try changes the given keys and leaves the others as configured, and a refused one changes nothing"):
        out = test.reloaded(su("alice", "agogica try test pointer.sens=0.5 pointer.sens_y=2"), TEMP)
        assert out == "pointer.sens  0.12 -> 0.5\npointer.sens_y  1.0 -> 2.0\n", out
        assert test.moved("move 100 100") == [[50, 100]]
        machine.fail(su("alice", "agogica try test pointer.sens=nan"))
        assert test.moved("move 100 100") == [[50, 100]], "a try that is refused must change nothing"

    with subtest("agogica show and list tell the temporary changes"):
        shown = machine.succeed("agogica show test")
        assert shown.startswith("test: 2 temporary changes"), shown
        assert [l.split() for l in shown.splitlines() if l.startswith("*")] == [
            ["*", "pointer.sens", "0.5", "(configured:", "0.12)"],
            ["*", "pointer.sens_y", "2.0", "(configured:", "1.0)"],
        ], shown
        assert machine.succeed("agogica show test --changed --format toml") == "[pointer]\nsens = 0.5\nsens_y = 2.0\n"
        nix = machine.succeed("agogica show test --changed --format nix")
        assert nix == 'services.agogica.devices."test" = {\n  pointer = {\n    sens = 0.5;\n    sens_y = 2.0;\n  };\n};\n', nix
        assert "  scroll.step  " in shown and '  keys.BTN_RIGHT        "KEY_HOME"\n' in shown, shown
        assert 'BTN_MIDDLE = { hold = "scroll_y"; tap = "BTN_MIDDLE"; tap_ms = 10000; };' in machine.succeed("agogica show test --format nix")
        machine.succeed("agogica show test --format toml > /tmp/shown.toml", "agogica check /tmp/shown.toml", "grep -x 'sens = 0.5' /tmp/shown.toml")
        assert machine.succeed("agogica list") == "default\ntest\tchanged\nwith-keys\n"

    with subtest("agogica reset with keys puts those back, and removes the override with the last"):
        test.reloaded(su("alice", "agogica reset test pointer.sens"), TEMP)
        assert test.moved("move 100 100") == [[12, 24]]
        machine.fail(su("alice", "agogica reset test pointer.sens"))
        test.reloaded(su("alice", "agogica reset test pointer.sens_y"), BASE)
        machine.succeed("test ! -e /run/agogica/test.toml")

    with subtest("agogica reset drops every temporary change, and a device without settings is named as such"):
        test.reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        test.reloaded(su("alice", "agogica reset test"), BASE)
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        assert machine.succeed("agogica list") == "default\ntest\nwith-keys\n"
        assert test.moved("move 100 0") == [[12, 0]]
        machine.succeed("agogica curve test 50")
        for cmd in ["reset nosuch", "reset nosuch pointer.sens", "show nosuch", "curve nosuch", "try nosuch pointer.sens=1"]:
            status, out = machine.execute(f"agogica {cmd} 2>&1")
            assert status != 0 and "nosuch: no such device" in out, (cmd, out)
        # The reader of the pipe has gone, which is no error and no panic.
        machine.succeed("bash -o pipefail -c 'agogica show test | true'")

    with subtest("agogica try changes scroll.step, and a button that is held stays held over the reload"):
        test.send("btn 4")
        out = test.reloaded(su("alice", "agogica try test scroll.step=30"), TEMP)
        assert out == "scroll.step  15.0 -> 30.0\n", out
        r = test.collect("move 0 60", "btn 0")
        assert r["out"] == SCROLLED, r
        test.reloaded(su("alice", "agogica reset test scroll.step"), BASE)

    with subtest("an override with keys is ignored as a whole, and agogica try refuses keys"):
        since = cursor()
        machine.succeed("printf '[pointer]\\nsens = 0.5\\n[keys]\\nBTN_LEFT = \"KEY_A\"\\n' > /run/agogica/test.toml")
        logged(since, test.unit, "temporary changes ignored")
        r = test.collect("move 100 0", "btn 1", "btn 0")
        assert r["out"] == {"frames": [[12, 0]], "keys": [[BTN_LEFT, 1], [BTN_LEFT, 0]], "wheel": []}, r
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        machine.succeed(su("alice", "agogica reset test"))
        status, out = machine.execute(su("alice", "agogica try test keys.BTN_LEFT=KEY_A") + " 2>&1")
        assert status != 0 and "keys can only be set in the configuration" in out, (status, out)
        machine.succeed("test ! -e /run/agogica/test.toml")

    with subtest("an invalid override falls back to the base, and agogica try starts from the base"):
        test.reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        test.reloaded("echo 'sens = ' > /run/agogica/test.toml", BASE)
        assert test.moved("move 100 0") == [[12, 0]]
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        machine.succeed("agogica show test 2>&1 >/dev/null | grep -F '`agogica reset test` removes them'")
        assert machine.succeed("agogica list 2>/dev/null") == "default\ntest\nwith-keys\n"
        machine.succeed("agogica list 2>&1 >/dev/null | grep -F /run/agogica/test.toml")
        test.reloaded(su("alice", "agogica try test pointer.sens=0.25"), TEMP)
        assert test.moved("move 100 0") == [[25, 0]]
        test.reloaded(su("alice", "agogica reset test"), BASE)

    with subtest("overrides still work after /run/agogica was removed and made again"):
        machine.succeed("rm -r /run/agogica", "systemd-tmpfiles --create")
        test.reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        test.reloaded(su("alice", "agogica reset test"), BASE)

    with subtest("an override that is a FIFO or a link to /dev/zero leaves the mouse working, and show and try return"):
        pid = test.pid()
        for plant in ["mkfifo /run/agogica/test.toml", "ln -s /dev/zero /run/agogica/test.toml"]:
            machine.succeed(su("alice", plant))
            machine.succeed("timeout 10 agogica show test | grep -x 'test: no temporary changes'")
            assert test.moved("move 100 0") == [[12, 0]], plant
            test.reloaded("timeout 10 " + su("alice", "agogica try test pointer.sens=0.5"), TEMP)
            assert test.moved("move 100 0") == [[50, 0]], plant
            test.reloaded(su("alice", "agogica reset test"), BASE)
        assert test.pid() == pid, "the daemon was restarted"

    with subtest("agogica try as root does not write through a link that a member of the group planted"):
        machine.succeed("echo secret > /root/victim", "chmod 600 /root/victim")
        # As the override itself, which try replaces. The temporary file's name cannot be
        # guessed, so no test plants a link there.
        machine.succeed(su("alice", "ln -s /root/victim /run/agogica/test.toml"))
        test.reloaded("agogica try test pointer.sens=0.5", TEMP)
        machine.succeed("test -f /run/agogica/test.toml -a ! -L /run/agogica/test.toml")
        machine.succeed("echo secret | cmp - /root/victim", "stat -c %a /root/victim | grep -x 600")
        test.reloaded("agogica reset test", BASE)

    with subtest("zsh completes subcommands, device names and settings keys, also inside a word"):
        # | is the cursor; the file named first on the line must not be run.
        machine.succeed("mkdir /tmp/other", "printf '#!/bin/sh\\ntouch /tmp/ran\\n' > /tmp/other/agogica", "chmod +x /tmp/other/agogica")
        for typed, line in [
            ("agogica sh|", "agogica show "),
            ("agogica sh|w", "agogica show "),
            ("agogica show te|", "agogica show test "),
            ("agogica reset def|", "agogica reset default "),
            ("agogica show test --f|", "agogica show test --format "),
            ("agogica try test pointer.ac|", "agogica try test pointer.accel="),
            ("agogica try test pointer.sens=1 pointer.of|", "agogica try test pointer.sens=1 pointer.offset="),
            ("agogica reset test pointer.of|", "agogica reset test pointer.offset "),
            ("agogica try test scroll.st|", "agogica try test scroll.step="),
            ("/tmp/other/agogica sh|", "/tmp/other/agogica show "),
        ]:
            got = machine.succeed(f"timeout 120 zsh -f ${./complete-line.zsh} '{typed}'").removesuffix("\n")
            assert got == line, (typed, got)
        machine.fail("test -e /tmp/ran")
        machine.succeed("agogica completions zsh | cmp - /run/current-system/sw/share/zsh/site-functions/_agogica")

    with subtest("after a full buffer, the clone's buttons are the mouse's"):
        pid = test.pid()
        # The reports before the first change of the button, and between the two changes.
        # Which of these lose which change depends on how the daemon reads.
        for before, between in [(43, 12), (43, 20), (50, 12)]:
            for first, second in [(0, 1), (1, 0)]:
                test.send(f"btn {second}")
                test.collect()
                machine.succeed(f"kill -STOP {pid}")
                machine.wait_until_succeeds(f"grep -x 'State:.T (stopped)' /proc/{pid}/status", timeout=SOON)
                test.send(f"burst {before} 1 1", f"btn {first}")
                wait_keys(test.phys, [BTN_LEFT] if first else [])
                test.send(f"burst {between} 1 1", f"btn {second}")
                wait_keys(test.phys, [BTN_LEFT] if second else [])
                machine.succeed(f"kill -CONT {pid}")
                test.collect()
                state = (keys(test.phys), keys(test.virt))
                assert state == ([BTN_LEFT] * second, [BTN_LEFT] * second), (before, between, first, second, state)

    with subtest("a button held while the instance starts is released for a reader that was there before"):
        machine.succeed(f"systemctl stop {test.unit}")
        reader = watching(test.phys, "/tmp/watch")
        test.send("btn 1")
        machine.wait_until_succeeds(f"grep -x '{BTN_LEFT} 1' /tmp/watch", timeout=SOON)
        since = cursor()
        machine.succeed(f"systemctl start {test.unit}")
        logged(since, test.unit, "waiting for its release")
        test.send("btn 0")
        machine.wait_until_succeeds(f"grep -x '{BTN_LEFT} 0' /tmp/watch", timeout=SOON)
        test.served(since, "test")
        machine.succeed(f"systemctl stop {reader}")
        assert test.collect("btn 1", "btn 0")["out"]["keys"] == [[BTN_LEFT, 1], [BTN_LEFT, 0]]

    with subtest("an instance whose mouse another program has grabbed says so and tries again until the grab is released"):
        machine.succeed(f"systemctl stop {test.unit}", f"systemd-run --unit=hold {TOOLS} watch {test.phys} /tmp/hold grab")
        machine.wait_until_succeeds("grep -x ready /tmp/hold", timeout=SOON)
        since = cursor()
        machine.succeed(f"systemctl start {test.unit}")
        # Twice: the start that failed was followed by another, a second later.
        logged(since, test.unit, "another program has grabbed the device; the service tries again until it is free", times=2)
        machine.succeed("systemctl stop hold")
        test.served(since, "test")
        assert test.moved("move 100 0") == [[12, 0]]

    with subtest("a switch of configuration takes a changed curve under a temporary change of another key, and hands a mouse whose entry is gone to the default and back"):
        test.reloaded(su("alice", "agogica try test pointer.sens_y=2"), TEMP)
        since = cursor()
        machine.succeed(f"{base}/specialisation/sens/bin/switch-to-configuration test")
        test.served(since, "test", TEMP)
        assert test.moved("move 100 100") == [[30, 60]]
        test.reloaded(su("alice", "agogica reset test"), BASE)
        assert test.moved("move 100 0") == [[30, 0]]
        named = test.unit
        since = cursor()
        machine.succeed(f"{base}/specialisation/nodev/bin/switch-to-configuration test")
        default = test.served(since, "default")
        machine.fail(f"systemctl is-active {named}")
        assert test.moved("move 100 0") == [[50, 0]]
        since = cursor()
        machine.succeed(f"{base}/bin/switch-to-configuration test")
        assert test.served(since, "test") == named
        machine.wait_until_fails(f"systemctl is-active {default}", timeout=SOON)
        assert test.moved("move 100 0") == [[12, 0]]

    with subtest("the keys of a device's keyboard go through the bindings, and a second reader of the grabbed keyboard sees nothing"):
        since = cursor()
        # A device of the entry `with-keys`, which stays to the end.
        combo = Mouse("combo", "12ab", "5679", uniq="02:00:00:00:00:01", kind="combo")
        combo.served(since, "with-keys", suffix=":keyboard")
        logged(since, combo.unit, 'serving as "agogica with-keys keyboard"')
        # The instance is named after the device, by which udev links its two nodes.
        assert combo.unit == "agogica-with-keys:keyboard@mac02:00:00:00:00:01.service", combo.unit
        for side, name in [("pointer", combo.phys), ("keyboard", combo.keyboard)]:
            machine.succeed(f"test /dev/agogica/with-keys/mac02:00:00:00:00:01/{side} -ef /dev/input/{node(name)}")
        files = {combo.keyboard: "/tmp/keys-node", "agogica with-keys keyboard": "/tmp/keys-clone", combo.virt: "/tmp/mouse-clone"}
        readers = [watching(name, file) for name, file in files.items()]
        # KEY_F1 holds scroll_y, in which the motion of the mouse scrolls. The keyboard
        # repeats the key while it is held, and the daemon reads it before the motion.
        combo.send(f"key {USAGE_F1}")
        wait_keys(combo.keyboard, [KEY_F1])
        assert combo.collect("move 0 30")["out"] == SCROLLED
        combo.send("key")
        wait_keys(combo.keyboard, [])
        assert combo.moved("move 100 0") == [[12, 0]]
        # KEY_F2 taps KEY_X, which the clone of the mouse has, as it is sent by a binding.
        combo.stroke(USAGE_F2)
        machine.wait_until_succeeds(f"grep -x '{KEY_X} 0' /tmp/mouse-clone", timeout=SOON)
        # KEY_A is not bound, and comes out of the clone of the keyboard. It is the last
        # that the daemon sends, so the readers have all there is once it is there.
        combo.stroke(USAGE_A)
        machine.wait_until_succeeds(f"grep -x '{KEY_A} 0' /tmp/keys-clone", timeout=SOON)
        machine.succeed(*(f"systemctl stop {reader}" for reader in readers))
        assert machine.succeed("cat /tmp/mouse-clone") == f"ready\n{KEY_X} 1\n{KEY_X} 0\n"
        assert machine.succeed("cat /tmp/keys-clone") == f"ready\n{KEY_A} 1\n{KEY_A} 0\n"
        assert machine.succeed("cat /tmp/keys-node") == "ready\n"

    with subtest("the start of an instance without the link of its keyboard fails at once, and leaves it inactive"):
        # No device has this address. The unit of a link that is not there would be waited for.
        absent = "agogica-with-keys:keyboard@mac02:00:00:00:00:09.service"
        status, _ = machine.execute(f"timeout 10 systemctl start {absent}")
        assert status not in (0, 124), status
        assert machine.succeed(f"systemctl show -p ActiveState --value {absent}") == "inactive\n"

    with subtest("a change event of its nodes does not start an instance again"):
        # agogica-attach sends one to every node.
        pids = test.pid(), combo.pid()
        machine.succeed("udevadm trigger --action=change --subsystem-match=input", "udevadm settle")
        # udev being done does not say that systemd is. systemd takes the events in their
        # order, so it has acted on these once it has started the instance of a mouse that
        # was plugged after them, and a start that they caused is then done or queued.
        since = cursor()
        late = Mouse("late-mouse", "beef", "0002")
        late.served(since, "default")
        machine.wait_until_fails("systemctl list-jobs --no-legend | grep -F agogica-", timeout=SOON)
        assert (test.pid(), combo.pid()) == pids
        late.unplug()

    with subtest("a second device of the model is served on its own, and a key of one holds no mode for the other"):
        clone = node(combo.virt)
        pid = combo.pid()
        since = cursor()
        # A second device of the entry `with-keys`, for this subtest and the next.
        twin = Mouse("twin", "12ab", "5679", uniq="02:00:00:00:00:02", kind="combo")
        twin.served(since, "with-keys", suffix=":keyboard")
        logged(since, twin.unit, 'serving as "agogica with-keys keyboard"')
        assert twin.unit != combo.unit and combo.pid() == pid, twin.unit
        # The clones of the two differ in nothing but their nodes, by which they are read
        # while both are there.
        clones = machine.succeed("grep -lx 'agogica with-keys' /sys/class/input/event*/device/name").split()
        (added,) = {path.split("/")[4] for path in clones} - {clone}
        combo.virt, twin.virt = f"/dev/input/{clone}", f"/dev/input/{added}"
        for held, idle in [(twin, combo), (combo, twin)]:
            held.send(f"key {USAGE_F1}")
            wait_keys(held.keyboard, [KEY_F1])
            assert idle.moved("move 100 0") == [[12, 0]]
            assert held.collect("move 0 30")["out"] == SCROLLED
            held.send("key")
            wait_keys(held.keyboard, [])

    with subtest("unplugging a device stops its instance, and leaves that of the other of the model"):
        pid = combo.pid()
        twin.unplug()
        machine.wait_until_fails(f"test -e {twin.virt}", timeout=SOON)
        assert combo.pid() == pid
        assert combo.moved("move 100 0") == [[12, 0]]

    with subtest("a switch that takes grabKeyboard from a plugged device, and one that gives it back, serve the device under the other template"):
        keyed = combo.unit
        since = cursor()
        machine.succeed(f"{base}/specialisation/plain/bin/switch-to-configuration test")
        plain = combo.served(since, "with-keys")
        # The keys that are bound are the keyboard's, which is not grabbed now.
        logged(since, plain, "no grabbed node has KEY_F1, KEY_F2, so what is bound to it can never fire")
        machine.wait_until_fails(f"systemctl is-active {keyed}", timeout=SOON)
        assert combo.moved("move 100 0") == [[12, 0]]
        since = cursor()
        machine.succeed(f"{base}/bin/switch-to-configuration test")
        assert combo.served(since, "with-keys", suffix=":keyboard") == keyed
        machine.wait_until_fails(f"systemctl is-active {plain}", timeout=SOON)
        assert combo.moved("move 100 0") == [[12, 0]]

    with subtest("destroying the mouse stops the instance and removes the clone"):
        test.unplug()
        machine.wait_until_succeeds("! grep -x 'agogica test' /sys/class/input/*/name", timeout=SOON)
  '';
}
