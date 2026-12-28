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

  # Nothing here waits for a length of time. What the daemon does is waited for in its
  # journal, after a cursor taken before the cause; what the mouse sends, with a mark that
  # `collect` sends after it (tools.py). Each subtest leaves the instance of the mouse
  # running, on the base settings.
  testScript = ''
    import json
    from datetime import timedelta

    TOOLS = "${py}/bin/python3 ${./tools.py}"
    FIFO = "/tmp/fake.fifo"
    MOUSE = "test-mouse"
    OTHER = "other-mouse"
    # Two devices of the entry `with-keys`: one HID device each with a mouse and a keyboard,
    # whose nodes the kernel names after the device with " Mouse" and " Keyboard".
    COMBO = "combo"
    TWIN = "twin"
    # A mouse that is plugged after others, to tell that systemd has acted on what came before.
    LATE = "late-mouse"
    SOON = timedelta(seconds=60)
    # Which settings the daemon says are in force.
    BASE = "configured settings"
    TEMP = "temporary changes"
    # Codes of linux/input-event-codes.h.
    REL_WHEEL, REL_WHEEL_HI_RES = 8, 11
    KEY_HOME, BTN_MIDDLE = 102, 274
    # What comes out of 30 counts downwards in scroll_y: two notches.
    SCROLLED = {"frames": [], "keys": [], "wheel": [[REL_WHEEL_HI_RES, -240], [REL_WHEEL, -2]]}
    KEY_A, KEY_X, KEY_F1 = 30, 45, 59
    # The usages by which a HID keyboard reports KEY_A, KEY_F1 and KEY_F2.
    USAGE_A, USAGE_F1, USAGE_F2 = 4, 58, 59


    def su(user, cmd):
        return f"su {user} -s /bin/sh -c '{cmd}'"


    def cursor():
        return machine.succeed("journalctl -n 1 --show-cursor").rsplit("cursor: ", 1)[1].strip()


    def logged(since, unit, text):
        machine.wait_until_succeeds(
            f"journalctl --no-pager -o cat --after-cursor='{since}' _SYSTEMD_UNIT={unit} | grep -F '{text}'",
            timeout=SOON,
        )


    def node(name):
        return machine.succeed(f"{TOOLS} node '{name}'").strip()


    # written without being run, 2026-12-28; remove this line once it has passed
    def instance_id(mouse):
        """What udev names the instance of the mouse by, once it has: its node, or its device when its keyboard is served with it."""
        found = f"udevadm info --query=property --property=AGOGICA_ID --value /dev/input/{node(mouse)}"
        return machine.wait_until_succeeds(f"{found} | grep .", timeout=SOON).strip()


    def served(since, name, mouse, source=BASE, suffix=""):
        """Waits until the instance of `name` has grabbed the mouse, and names its unit, whose template has the suffix."""
        unit = f"agogica-{name}{suffix}@{instance_id(mouse)}.service"
        logged(since, unit, f'serving as "agogica {name}" with the {source}')
        return unit


    def fake(fifo, name, vendor, product, uniq="", kind="mouse"):
        machine.succeed(f"mkfifo {fifo}", f"systemd-run --unit=fake-{name} {TOOLS} fake {fifo} {name} {vendor} {product} '{uniq}' {kind}")


    def send(*cmds, fifo=FIFO):
        machine.succeed(*(f"echo '{c}' > {fifo}" for c in cmds))


    def collect(*cmds, fifo=FIFO, phys=MOUSE, virt="agogica test"):
        """What readers of the mouse ("phys") and of its clone ("out") see of the commands."""
        return json.loads(machine.succeed(f"{TOOLS} collect {fifo} '{phys}' '{virt}' " + " ".join(f"'{c}'" for c in cmds)))


    def moved(*cmds, **kwargs):
        return collect(*cmds, **kwargs)["out"]["frames"]


    def keys(name):
        return json.loads(machine.succeed(f"{TOOLS} keys '{name}'"))


    def wait_keys(name, down):
        machine.wait_until_succeeds(f"test \"$({TOOLS} keys '{name}')\" = '{json.dumps(down)}'", timeout=SOON)


    def stroke(usage, fifo):
        """Presses and releases a key of a fake keyboard in one write: after 250 ms between the two, the kernel repeats the key."""
        machine.succeed(f"printf 'key {usage}\\nkey\\n' > {fifo}")


    def watching(name, out):
        """Starts a reader that writes the key events of the device to the file `out`, and names its unit."""
        reader = "watch-" + out.rsplit("/", 1)[1]
        machine.succeed(f"systemd-run --unit={reader} {TOOLS} watch '{name}' {out}")
        machine.wait_until_succeeds(f"grep -x ready {out}", timeout=SOON)
        return reader


    machine.wait_for_unit("multi-user.target")
    base = machine.succeed("readlink -f /run/current-system").strip()
    since = cursor()
    fake(FIFO, MOUSE, "12ab", "5678")
    unit = served(since, "test", MOUSE)
    mouse = node(MOUSE)


    def main_pid(of=unit):
        return machine.succeed(f"systemctl show -p MainPID --value {of}").strip()


    def reloaded(cmd, source):
        """Runs a command that changes the effective settings, and waits for the daemon to take them."""
        since = cursor()
        out = machine.succeed(cmd)
        logged(since, unit, f"settings reloaded: {source}")
        return out


    with subtest("udev starts an instance for the mouse by its node, which does not run as root"):
        assert unit == f"agogica-test@{mouse}.service", unit
        machine.succeed(f"test /dev/agogica/test/{mouse}/pointer -ef /dev/input/{mouse}")
        user = machine.succeed(f"ps -o user= -p {main_pid()}").strip()
        assert user != "root", user

    with subtest("a slow frame is scaled by sens, a fast burst by about 1.1"):
        assert moved("move 100 0") == [[12, 0]]
        frames = moved("burst 3 60 -60")
        assert len(frames) == 3 and frames[0][0] > 0, frames
        for fx, fy in frames[1:]:
            assert 1.05 <= fx / 60 <= 1.2 and -1.2 <= fy / 60 <= -1.05, frames

    with subtest("buttons pass through, and a second reader of the grabbed mouse sees nothing"):
        r = collect("move 100 0", "btn 1", "btn 0")
        assert r["phys"] == {"frames": [], "keys": [], "wheel": []}, r
        assert r["out"] == {"frames": [[12, 0]], "keys": [[272, 1], [272, 0]], "wheel": []}, r

    with subtest("a button bound to a key comes out as that key"):
        r = collect("btn 2", "btn 0")
        assert r["out"] == {"frames": [], "keys": [[KEY_HOME, 1], [KEY_HOME, 0]], "wheel": []}, r

    with subtest("a held button scrolls by the motion, and the pointer stays"):
        # 30 counts are two notches. The release comes too far for a tap.
        r = collect("btn 4", "move 0 30", "btn 0")
        assert r["out"] == {"frames": [], "keys": [], "wheel": [[REL_WHEEL_HI_RES, -240], [REL_WHEEL, -2]]}, r
        assert moved("move 100 0") == [[12, 0]]

    with subtest("a held button that is let go without motion taps"):
        r = collect("btn 4", "btn 0")
        assert r["out"] == {"frames": [], "keys": [[BTN_MIDDLE, 1], [BTN_MIDDLE, 0]], "wheel": []}, r

    with subtest("each click of the mouse's wheel comes with its high-resolution event, once"):
        # In either order: the kernel sends it for a HID wheel, and agogica adds it otherwise.
        r = collect("wheel -3")
        assert sorted(r["out"]["wheel"]) == [[REL_WHEEL, -3], [REL_WHEEL_HI_RES, -360]], r

    with subtest("libinput scrolls by the motion under a held button, and by the mouse's wheel"):
        # The fake mouse is a HID one, for whose wheel the kernel sends the high-resolution
        # event itself. That agogica adds it for a wheel without one is tested in daemon.rs
        # (a_wheel_whose_high_resolution_only_the_clone_has_gets_it_added).
        clone = node("agogica test")
        machine.succeed(
            "systemd-run --unit=libinput-reader -p StandardOutput=file:/tmp/libinput "
            f"stdbuf -oL /run/current-system/sw/bin/libinput debug-events --device /dev/input/{clone}"
        )
        machine.wait_until_succeeds("grep -F DEVICE_ADDED /tmp/libinput", timeout=SOON)
        collect("btn 4", "move 0 30", "btn 0", "wheel -1")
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

    with subtest("a pointer that no entry matches gets the default curve"):
        since = cursor()
        fake(f"{FIFO}.2", OTHER, "beef", "0001")
        other = served(since, "default", OTHER)
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys=OTHER, virt="agogica default")
        assert r["out"]["frames"] == [[50, 0]] and r["phys"]["frames"] == [], r

    with subtest("a held button of a snap mode scrolls on its axis only while the motion is mostly along it"):
        # 30 counts down are two notches, and the 3 sideways would be 24 units.
        r = collect("btn 4", "move 3 30", "btn 0", fifo=f"{FIFO}.2", phys=OTHER, virt="agogica default")
        assert r["out"] == {"frames": [], "keys": [], "wheel": [[REL_WHEEL_HI_RES, -240], [REL_WHEEL, -2]]}, r

    with subtest("without an instance, a reader of the mouse sees its frames"):
        # The control for the reader of a grabbed mouse: without an instance, it sees the frame.
        machine.succeed(f"systemctl stop {other}")
        r = collect("move 5 5", fifo=f"{FIFO}.2", phys=OTHER, virt=OTHER)
        assert r["phys"]["frames"] == [[5, 5]], r
        send("destroy", fifo=f"{FIFO}.2")

    with subtest("only members of the override group may run agogica try"):
        status, out = machine.execute(su("bob", "agogica try test pointer.sens=9") + " 2>&1")
        assert status != 0 and "Permission denied" in out, (status, out)

    with subtest("agogica try changes the given keys and leaves the others as configured, and a refused one changes nothing"):
        out = reloaded(su("alice", "agogica try test pointer.sens=0.5 pointer.sens_y=2"), TEMP)
        assert out == "pointer.sens  0.12 -> 0.5\npointer.sens_y  1.0 -> 2.0\n", out
        assert moved("move 100 100") == [[50, 100]]
        machine.fail(su("alice", "agogica try test pointer.sens=nan"))
        assert moved("move 100 100") == [[50, 100]], "a try that is refused must change nothing"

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
        reloaded(su("alice", "agogica reset test pointer.sens"), TEMP)
        assert moved("move 100 100") == [[12, 24]]
        machine.fail(su("alice", "agogica reset test pointer.sens"))
        reloaded(su("alice", "agogica reset test pointer.sens_y"), BASE)
        machine.succeed("test ! -e /run/agogica/test.toml")

    with subtest("agogica reset drops every temporary change, and a device without settings is named as such"):
        reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        reloaded(su("alice", "agogica reset test"), BASE)
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        assert machine.succeed("agogica list") == "default\ntest\nwith-keys\n"
        assert moved("move 100 0") == [[12, 0]]
        machine.succeed("agogica curve test 50")
        for cmd in ["reset nosuch", "reset nosuch pointer.sens", "show nosuch", "curve nosuch", "try nosuch pointer.sens=1"]:
            status, out = machine.execute(f"agogica {cmd} 2>&1")
            assert status != 0 and "nosuch: no such device" in out, (cmd, out)
        # The reader of the pipe has gone, which is no error and no panic.
        machine.succeed("bash -o pipefail -c 'agogica show test | true'")

    with subtest("agogica try changes scroll.step, and a button that is held stays held over the reload"):
        send("btn 4")
        out = reloaded(su("alice", "agogica try test scroll.step=30"), TEMP)
        assert out == "scroll.step  15.0 -> 30.0\n", out
        r = collect("move 0 60", "btn 0")
        assert r["out"] == {"frames": [], "keys": [], "wheel": [[REL_WHEEL_HI_RES, -240], [REL_WHEEL, -2]]}, r
        reloaded(su("alice", "agogica reset test scroll.step"), BASE)

    with subtest("an override with keys is passed over as a whole, and agogica try refuses keys"):
        since = cursor()
        machine.succeed("printf '[pointer]\\nsens = 0.5\\n[keys]\\nBTN_LEFT = \"KEY_A\"\\n' > /run/agogica/test.toml")
        logged(since, unit, "temporary changes ignored")
        r = collect("move 100 0", "btn 1", "btn 0")
        assert r["out"] == {"frames": [[12, 0]], "keys": [[272, 1], [272, 0]], "wheel": []}, r
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        machine.succeed(su("alice", "agogica reset test"))
        status, out = machine.execute(su("alice", "agogica try test keys.BTN_LEFT=KEY_A") + " 2>&1")
        assert status != 0 and "keys can only be set in the configuration" in out, (status, out)
        machine.succeed("test ! -e /run/agogica/test.toml")

    with subtest("an invalid override falls back to the base, and agogica try starts from the base"):
        reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        reloaded("echo 'sens = ' > /run/agogica/test.toml", BASE)
        assert moved("move 100 0") == [[12, 0]]
        machine.succeed("agogica show test | grep -x 'test: no temporary changes'")
        machine.succeed("agogica show test 2>&1 >/dev/null | grep -F '`agogica reset test` removes them'")
        assert machine.succeed("agogica list 2>/dev/null") == "default\ntest\nwith-keys\n"
        machine.succeed("agogica list 2>&1 >/dev/null | grep -F /run/agogica/test.toml")
        reloaded(su("alice", "agogica try test pointer.sens=0.25"), TEMP)
        assert moved("move 100 0") == [[25, 0]]
        reloaded(su("alice", "agogica reset test"), BASE)

    with subtest("overrides still work after /run/agogica was removed and made again"):
        machine.succeed("rm -r /run/agogica", "systemd-tmpfiles --create")
        reloaded(su("alice", "agogica try test pointer.sens=0.5"), TEMP)
        reloaded(su("alice", "agogica reset test"), BASE)

    with subtest("an override that is a FIFO or a link to /dev/zero leaves the mouse working, and show and try return"):
        pid = main_pid()
        for plant in ["mkfifo /run/agogica/test.toml", "ln -s /dev/zero /run/agogica/test.toml"]:
            machine.succeed(su("alice", plant))
            machine.succeed("timeout 10 agogica show test | grep -x 'test: no temporary changes'")
            assert moved("move 100 0") == [[12, 0]], plant
            reloaded("timeout 10 " + su("alice", "agogica try test pointer.sens=0.5"), TEMP)
            assert moved("move 100 0") == [[50, 0]], plant
            reloaded(su("alice", "agogica reset test"), BASE)
        assert main_pid() == pid, "the daemon was restarted"

    with subtest("agogica try as root does not write through a link that a member of the group planted"):
        machine.succeed("echo secret > /root/victim", "chmod 600 /root/victim")
        # As the override itself, which try replaces. The temporary file's name cannot be
        # guessed, so no test plants a link there.
        machine.succeed(su("alice", "ln -s /root/victim /run/agogica/test.toml"))
        reloaded("agogica try test pointer.sens=0.5", TEMP)
        machine.succeed("test -f /run/agogica/test.toml -a ! -L /run/agogica/test.toml")
        machine.succeed("echo secret | cmp - /root/victim", "stat -c %a /root/victim | grep -x 600")
        reloaded("agogica reset test", BASE)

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
        pid = main_pid()
        # The reports before the first change of the button, and between the two changes.
        # Which of these lose which change depends on how the daemon reads.
        for before, between in [(43, 12), (43, 20), (50, 12)]:
            for first, second in [(0, 1), (1, 0)]:
                send(f"btn {second}")
                collect()
                machine.succeed(f"kill -STOP {pid}")
                machine.wait_until_succeeds(f"grep -x 'State:.T (stopped)' /proc/{pid}/status", timeout=SOON)
                send(f"burst {before} 1 1", f"btn {first}")
                wait_keys(MOUSE, [272] if first else [])
                send(f"burst {between} 1 1", f"btn {second}")
                wait_keys(MOUSE, [272] if second else [])
                machine.succeed(f"kill -CONT {pid}")
                collect()
                state = (keys(MOUSE), keys("agogica test"))
                assert state == ([272] * second, [272] * second), (before, between, first, second, state)

    with subtest("a button held while the instance starts is released for a reader that was there before"):
        machine.succeed(f"systemctl stop {unit}")
        reader = watching(MOUSE, "/tmp/watch")
        send("btn 1")
        machine.wait_until_succeeds("grep -x '272 1' /tmp/watch", timeout=SOON)
        since = cursor()
        machine.succeed(f"systemctl start {unit}")
        logged(since, unit, "waiting for its release")
        send("btn 0")
        machine.wait_until_succeeds("grep -x '272 0' /tmp/watch", timeout=SOON)
        served(since, "test", MOUSE)
        machine.succeed(f"systemctl stop {reader}")
        assert collect("btn 1", "btn 0")["out"]["keys"] == [[272, 1], [272, 0]]

    with subtest("an instance whose mouse another program has grabbed starts once the grab is released"):
        machine.succeed(f"systemctl stop {unit}", f"systemd-run --unit=hold {TOOLS} watch {MOUSE} /tmp/hold grab")
        machine.wait_until_succeeds("grep -x ready /tmp/hold", timeout=SOON)
        since = cursor()
        machine.succeed(f"systemctl start {unit}")
        # More starts than systemd allows a unit by default, 5 in 10 seconds.
        machine.wait_until_succeeds(f"test $(systemctl show -p NRestarts --value {unit}) -ge 6", timeout=SOON)
        machine.succeed("systemctl stop hold")
        served(since, "test", MOUSE)
        assert moved("move 100 0") == [[12, 0]]

    with subtest("a switch of configuration takes a changed curve under a temporary change of another key, and hands a mouse whose entry is gone to the default and back"):
        reloaded(su("alice", "agogica try test pointer.sens_y=2"), TEMP)
        since = cursor()
        machine.succeed(f"{base}/specialisation/sens/bin/switch-to-configuration test")
        served(since, "test", MOUSE, TEMP)
        assert moved("move 100 100") == [[30, 60]]
        reloaded(su("alice", "agogica reset test"), BASE)
        assert moved("move 100 0") == [[30, 0]]
        since = cursor()
        machine.succeed(f"{base}/specialisation/nodev/bin/switch-to-configuration test")
        default = served(since, "default", MOUSE)
        machine.fail(f"systemctl is-active {unit}")
        assert moved("move 100 0", virt="agogica default") == [[50, 0]]
        since = cursor()
        machine.succeed(f"{base}/bin/switch-to-configuration test")
        served(since, "test", MOUSE)
        machine.wait_until_fails(f"systemctl is-active {default}", timeout=SOON)
        assert moved("move 100 0") == [[12, 0]]

    with subtest("the keys of a device's keyboard go through the bindings, and a second reader of the grabbed keyboard sees nothing"):
        # written without being run, 2026-12-28; remove this line once it has passed
        since = cursor()
        fake(f"{FIFO}.3", COMBO, "12ab", "5679", uniq="02:00:00:00:00:01", kind="combo")
        keyboard = f"{COMBO} Keyboard"
        keyed = dict(fifo=f"{FIFO}.3", phys=f"{COMBO} Mouse", virt="agogica with-keys")
        combo = served(since, "with-keys", keyed["phys"], suffix=":keyboard")
        logged(since, combo, 'serving as "agogica with-keys keyboard"')
        # The instance is named after the device, by which udev links its two nodes.
        assert combo == "agogica-with-keys:keyboard@mac02:00:00:00:00:01.service", combo
        for side, name in [("pointer", keyed["phys"]), ("keyboard", keyboard)]:
            machine.succeed(f"test /dev/agogica/with-keys/mac02:00:00:00:00:01/{side} -ef /dev/input/{node(name)}")
        files = {keyboard: "/tmp/keys-node", "agogica with-keys keyboard": "/tmp/keys-clone", "agogica with-keys": "/tmp/mouse-clone"}
        readers = [watching(name, out) for name, out in files.items()]
        # KEY_F1 holds scroll_y, in which the motion of the mouse scrolls. The keyboard
        # repeats the key while it is held, and the daemon reads it before the motion.
        send(f"key {USAGE_F1}", fifo=f"{FIFO}.3")
        wait_keys(keyboard, [KEY_F1])
        assert collect("move 0 30", **keyed)["out"] == SCROLLED
        send("key", fifo=f"{FIFO}.3")
        wait_keys(keyboard, [])
        assert moved("move 100 0", **keyed) == [[12, 0]]
        # KEY_F2 taps KEY_X, which the clone of the mouse has, as it is sent by a binding.
        stroke(USAGE_F2, f"{FIFO}.3")
        machine.wait_until_succeeds(f"grep -x '{KEY_X} 0' /tmp/mouse-clone", timeout=SOON)
        # KEY_A is not bound, and comes out of the clone of the keyboard. It is the last
        # that the daemon sends, so the readers have all there is once it is there.
        stroke(USAGE_A, f"{FIFO}.3")
        machine.wait_until_succeeds(f"grep -x '{KEY_A} 0' /tmp/keys-clone", timeout=SOON)
        machine.succeed(*(f"systemctl stop {reader}" for reader in readers))
        assert machine.succeed("cat /tmp/mouse-clone") == f"ready\n{KEY_X} 1\n{KEY_X} 0\n"
        assert machine.succeed("cat /tmp/keys-clone") == f"ready\n{KEY_A} 1\n{KEY_A} 0\n"
        # A second reader of the grabbed keyboard sees nothing.
        assert machine.succeed("cat /tmp/keys-node") == "ready\n"

    with subtest("the start of an instance without the link of its keyboard fails at once, and leaves it inactive"):
        # written without being run, 2026-12-28; remove this line once it has passed
        # No device has this address. The unit of a link that is not there would be waited for.
        absent = "agogica-with-keys:keyboard@mac02:00:00:00:00:09.service"
        status, _ = machine.execute(f"timeout 10 systemctl start {absent}")
        assert status not in (0, 124), status
        assert machine.succeed(f"systemctl show -p ActiveState --value {absent}") == "inactive\n"

    with subtest("a change event of its nodes does not start an instance again"):
        # agogica-attach sends one to every node.
        pids = main_pid(), main_pid(combo)
        machine.succeed("udevadm trigger --action=change --subsystem-match=input", "udevadm settle")
        # udev being done does not say that systemd is. systemd takes the events in their
        # order, so it has acted on these once it has started the instance of a mouse that
        # was plugged after them, and a start that they caused is then done or queued.
        since = cursor()
        fake(f"{FIFO}.5", LATE, "beef", "0002")
        late = served(since, "default", LATE)
        machine.wait_until_fails("systemctl list-jobs --no-legend | grep -F agogica-", timeout=SOON)
        assert (main_pid(), main_pid(combo)) == pids
        send("destroy", fifo=f"{FIFO}.5")
        machine.wait_until_fails(f"systemctl is-active {late}", timeout=SOON)

    with subtest("a second device of the model is served on its own, and a key of one holds no mode for the other"):
        # written without being run, 2026-12-28; remove this line once it has passed
        clone = node("agogica with-keys")
        pid = main_pid(combo)
        since = cursor()
        fake(f"{FIFO}.4", TWIN, "12ab", "5679", uniq="02:00:00:00:00:02", kind="combo")
        twin = served(since, "with-keys", f"{TWIN} Mouse", suffix=":keyboard")
        logged(since, twin, 'serving as "agogica with-keys keyboard"')
        assert twin != combo and main_pid(combo) == pid, twin
        # The clones of the two differ in nothing but their nodes.
        clones = machine.succeed("grep -lx 'agogica with-keys' /sys/class/input/event*/device/name").split()
        (other,) = {path.split("/")[4] for path in clones} - {clone}
        first = dict(keyed, virt=f"/dev/input/{clone}")
        second = dict(fifo=f"{FIFO}.4", phys=f"{TWIN} Mouse", virt=f"/dev/input/{other}")
        for held, idle in [(second, first), (first, second)]:
            keyboard = held["phys"].replace("Mouse", "Keyboard")
            send(f"key {USAGE_F1}", fifo=held["fifo"])
            wait_keys(keyboard, [KEY_F1])
            assert moved("move 100 0", **idle) == [[12, 0]]
            assert collect("move 0 30", **held)["out"] == SCROLLED
            send("key", fifo=held["fifo"])
            wait_keys(keyboard, [])

    with subtest("unplugging a device stops its instance, and leaves that of the other of the model"):
        send("destroy", fifo=f"{FIFO}.4")
        machine.wait_until_fails(f"systemctl is-active {twin}", timeout=SOON)
        machine.wait_until_fails(f"test -e /sys/class/input/{other}", timeout=SOON)
        assert main_pid(combo) == pid
        assert moved("move 100 0", **keyed) == [[12, 0]]

    with subtest("a switch that takes grabKeyboard from a plugged device, and one that gives it back, serve the device under the other template"):
        # written without being run, 2026-12-28; remove this line once it has passed
        since = cursor()
        machine.succeed(f"{base}/specialisation/plain/bin/switch-to-configuration test")
        plain = served(since, "with-keys", keyed["phys"])
        # Its keys are bound to keys of the keyboard, which is not grabbed now.
        logged(since, plain, "no grabbed node has KEY_F1, KEY_F2, so what is bound to it can never fire")
        machine.wait_until_fails(f"systemctl is-active {combo}", timeout=SOON)
        assert moved("move 100 0", **keyed) == [[12, 0]]
        since = cursor()
        machine.succeed(f"{base}/bin/switch-to-configuration test")
        assert served(since, "with-keys", keyed["phys"], suffix=":keyboard") == combo
        machine.wait_until_fails(f"systemctl is-active {plain}", timeout=SOON)
        assert moved("move 100 0", **keyed) == [[12, 0]]

    with subtest("destroying the mouse stops the instance and removes the clone"):
        send("destroy")
        machine.wait_until_fails(f"systemctl is-active {unit}", timeout=SOON)
        machine.wait_until_succeeds("! grep -x 'agogica test' /sys/class/input/*/name", timeout=SOON)
  '';
}
