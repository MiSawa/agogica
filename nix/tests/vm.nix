# written without being run, 2026-12-27; remove this line once it has passed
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
    { lib, ... }:
    {
      imports = [ ../module.nix ];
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
        };
        default.pointer = {
          sens = 0.5;
          accel = 0.0;
          offset = 0.0;
        };
      };
      specialisation = {
        sens.configuration.services.agogica.devices.test.pointer.sens = lib.mkForce 0.3;
        nodev.configuration.services.agogica.devices = lib.mkForce { };
      };
      boot.kernelModules = [ "uhid" ];
      environment.systemPackages = [ py ];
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
    SOON = timedelta(seconds=60)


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


    def served(since, name, mouse):
        """Waits until the instance of `name` has grabbed the mouse, and names its unit."""
        unit = f"agogica-{name}@{node(mouse)}.service"
        logged(since, unit, f'serving as "agogica {name}" (Base settings)')
        return unit


    def fake(fifo, name, vendor, product):
        machine.succeed(f"mkfifo {fifo}", f"systemd-run --unit=fake-{name} {TOOLS} fake {fifo} {name} {vendor} {product}")


    def send(*cmds, fifo=FIFO):
        machine.succeed(*(f"echo '{c}' > {fifo}" for c in cmds))


    def collect(*cmds, fifo=FIFO, phys=MOUSE, virt="agogica test"):
        """What readers of the mouse ("phys") and of its clone ("out") see of the commands."""
        return json.loads(machine.succeed(f"{TOOLS} collect {fifo} {phys} '{virt}' " + " ".join(f"'{c}'" for c in cmds)))


    def moved(*cmds, **kwargs):
        return collect(*cmds, **kwargs)["out"]["frames"]


    def keys(name):
        return json.loads(machine.succeed(f"{TOOLS} keys '{name}'"))


    def wait_keys(name, down):
        machine.wait_until_succeeds(f'test "$({TOOLS} keys {name})" = "{json.dumps(down)}"', timeout=SOON)


    machine.wait_for_unit("multi-user.target")
    base = machine.succeed("readlink -f /run/current-system").strip()
    since = cursor()
    fake(FIFO, MOUSE, "12ab", "5678")
    unit = served(since, "test", MOUSE)
    mouse = node(MOUSE)


    def main_pid():
        return machine.succeed(f"systemctl show -p MainPID --value {unit}").strip()


    def reloaded(cmd, source):
        """Runs a command that changes the effective settings, and waits for the daemon to take them."""
        since = cursor()
        machine.succeed(cmd)
        logged(since, unit, f"settings reloaded ({source})")


    with subtest("udev starts an instance for the mouse, which does not run as root"):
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
        assert r == {"phys": {"frames": [], "keys": []}, "out": {"frames": [[12, 0]], "keys": [[272, 1], [272, 0]]}}, r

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
        # The control for the reader of a grabbed mouse: without an instance, it sees the frame.
        machine.succeed(f"systemctl stop {other}")
        r = collect("move 5 5", fifo=f"{FIFO}.2", phys=OTHER, virt=OTHER)
        assert r["phys"]["frames"] == [[5, 5]], r
        send("destroy", fifo=f"{FIFO}.2")

    with subtest("agogica try changes the curve, for members of the override group only, until agogica reset"):
        status, out = machine.execute(su("bob", "agogica try test pointer.sens=9") + " 2>&1")
        assert status != 0 and "Permission denied" in out, (status, out)
        reloaded(su("alice", "agogica try test pointer.sens=0.5"), "Override")
        machine.succeed("agogica show test | grep -i override")
        assert moved("move 100 0") == [[50, 0]]
        reloaded(su("alice", "agogica try test pointer.mode=lut pointer.step=1 pointer.points=[0,2,4] pointer.sens=1"), "Override")
        assert moved("move 50 0") == [[100, 0]]
        reloaded(su("alice", "agogica try test pointer.angle_x=90 pointer.angle_y=90"), "Override")
        assert moved("move 50 0") == [[0, 100]]
        machine.fail(su("alice", "agogica try test pointer.sens=nan"))
        assert moved("move 50 0") == [[0, 100]], "a try that is refused must change nothing"
        reloaded(su("alice", "agogica reset test"), "Base")
        machine.succeed("agogica show test | grep -i base")
        assert moved("move 100 0") == [[12, 0]]
        machine.fail("agogica reset nosuch")
        # The reader of the pipe has gone: an error, but not a panic.
        status, out = machine.execute("agogica show test | true")
        assert status != 101, status

    with subtest("an invalid override falls back to the base, and agogica try builds on the base"):
        reloaded(su("alice", "agogica try test pointer.sens=0.5"), "Override")
        reloaded("echo 'sens = ' > /run/agogica/test.toml", "Base")
        assert moved("move 100 0") == [[12, 0]]
        machine.succeed("agogica show test | grep -i base")
        reloaded(su("alice", "agogica try test pointer.sens=0.25"), "Override")
        assert moved("move 100 0") == [[25, 0]]
        reloaded(su("alice", "agogica reset test"), "Base")

    with subtest("an override that is a FIFO or a link to /dev/zero leaves the mouse working, and show and try return"):
        pid = main_pid()
        for plant in ["mkfifo /run/agogica/test.toml", "ln -s /dev/zero /run/agogica/test.toml"]:
            machine.succeed(su("alice", plant))
            machine.succeed("timeout 10 agogica show test | grep -i base")
            assert moved("move 100 0") == [[12, 0]], plant
            reloaded("timeout 10 " + su("alice", "agogica try test pointer.sens=0.5"), "Override")
            assert moved("move 100 0") == [[50, 0]], plant
            reloaded(su("alice", "agogica reset test"), "Base")
        assert main_pid() == pid, "the daemon was restarted"

    with subtest("agogica try as root does not write through a link that a member of the group planted"):
        machine.succeed("echo secret > /root/victim", "chmod 600 /root/victim")
        # As the override itself, which try replaces.
        machine.succeed(su("alice", "ln -s /root/victim /run/agogica/test.toml"))
        reloaded("agogica try test pointer.sens=0.5", "Override")
        machine.succeed("test -f /run/agogica/test.toml -a ! -L /run/agogica/test.toml")
        # As the temporary file of 0.1.0, .test.toml.tmp<pid>. This says nothing about a
        # temporary file of another name, and try may fail here.
        machine.succeed(su("alice", f"{TOOLS} plant /root/victim /run/agogica/.test.toml.tmp"))
        machine.execute("agogica try test pointer.sens=0.25")
        machine.succeed("echo secret | cmp - /root/victim", "stat -c %a /root/victim | grep -x 600")
        machine.succeed("find /run/agogica -name '.test.toml.tmp*' -delete")
        reloaded("agogica try test pointer.sens=0.75", "Override")
        reloaded("agogica reset test", "Base")

    with subtest("zsh completes subcommands and device names, also inside a word"):
        # | is the cursor; the file named first on the line must not be run.
        machine.succeed("mkdir /tmp/other", "printf '#!/bin/sh\\ntouch /tmp/ran\\n' > /tmp/other/agogica", "chmod +x /tmp/other/agogica")
        for typed, line in [
            ("agogica sh|", "agogica show "),
            ("agogica sh|w", "agogica show"),
            ("agogica show te|", "agogica show test "),
            ("agogica reset def|", "agogica reset default "),
            ("/tmp/other/agogica sh|", "/tmp/other/agogica show "),
        ]:
            got = machine.succeed(f"timeout 120 zsh -f ${./complete-line.zsh} '{typed}'").removesuffix("\n")
            assert got.rstrip() == line.rstrip(), (typed, got)
        machine.fail("test -e /tmp/ran")

    with subtest("agogica-attach starts an instance for a mouse that is already there"):
        machine.succeed(f"systemctl stop {unit}")
        since = cursor()
        machine.succeed("systemctl restart agogica-attach")
        served(since, "test", MOUSE)
        assert moved("move 100 0") == [[12, 0]]

    with subtest("agogica-attach hands a mouse from the default instance to its named one"):
        since = cursor()
        machine.succeed(f"systemctl stop {unit}", f"systemctl start agogica-default@{mouse}.service")
        served(since, "default", MOUSE)
        since = cursor()
        machine.succeed("systemctl restart agogica-attach")
        served(since, "test", MOUSE)
        machine.fail(f"systemctl is-active agogica-default@{mouse}.service")
        assert moved("move 100 0") == [[12, 0]]

    with subtest("an instance starts when a uaccess ACL on /dev/uinput has group::---"):
        # logind adds the user entry while the node is still 0600 root:root (Steam tags
        # uinput uaccess); the later chmod 0660 then changes only the mask.
        machine.succeed(f"systemctl stop {unit}", "setfacl -b /dev/uinput", "chmod 0600 /dev/uinput", "setfacl -m u:bob:rw /dev/uinput", "chmod 0660 /dev/uinput")
        acl = machine.succeed("getfacl -p /dev/uinput")
        assert "group::---" in acl.splitlines(), acl
        since = cursor()
        machine.succeed(f"systemctl start {unit}")
        served(since, "test", MOUSE)
        assert moved("move 100 0") == [[12, 0]]

    with subtest("after a full buffer, the clone's buttons are the mouse's"):
        pid = main_pid()
        # The reports before the first change of the button, and between the two changes.
        # Which of these lose which change depends on how the daemon reads: 0.1.0 left the
        # button wrong in the first, second and fourth.
        for before, between in [(43, 12), (43, 20), (43, 2), (50, 12), (60, 12)]:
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
        machine.succeed(f"systemctl stop {unit}", f"systemd-run --unit=watch {TOOLS} watch {MOUSE} /tmp/watch")
        machine.wait_until_succeeds("grep -x ready /tmp/watch", timeout=SOON)
        send("btn 1")
        machine.wait_until_succeeds("grep -x '272 1' /tmp/watch", timeout=SOON)
        since = cursor()
        machine.succeed(f"systemctl start {unit}")
        # With the mouse open, a daemon that does not wait for the release has grabbed it.
        machine.wait_until_succeeds(f"ls -l /proc/$(systemctl show -p MainPID --value {unit})/fd | grep -F /dev/input/{mouse}", timeout=SOON)
        send("btn 0")
        machine.wait_until_succeeds("grep -x '272 0' /tmp/watch", timeout=SOON)
        served(since, "test", MOUSE)
        machine.succeed("systemctl stop watch")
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

    with subtest("a switch of configuration takes a changed curve, and gives a mouse whose entry is gone the default"):
        since = cursor()
        machine.succeed(f"{base}/specialisation/sens/bin/switch-to-configuration test")
        served(since, "test", MOUSE)
        assert moved("move 100 0") == [[30, 0]]
        since = cursor()
        machine.succeed(f"{base}/specialisation/nodev/bin/switch-to-configuration test")
        served(since, "default", MOUSE)
        machine.fail(f"systemctl is-active {unit}")
        assert moved("move 100 0", virt="agogica default") == [[50, 0]]
        since = cursor()
        machine.succeed(f"{base}/bin/switch-to-configuration test")
        served(since, "test", MOUSE)
        assert moved("move 100 0") == [[12, 0]]

    with subtest("destroying the mouse stops the instance and removes the clone"):
        send("destroy")
        machine.wait_until_fails(f"systemctl is-active {unit}", timeout=SOON)
        machine.wait_until_succeeds("! grep -x 'agogica test' /sys/class/input/*/name", timeout=SOON)
  '';
}
