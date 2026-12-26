{
  testers,
  python3,
  agogica,
}:

let
  py = python3.withPackages (ps: [ ps.evdev ]);
  tools = ./tools.py;
  completeLine = ./complete-line.zsh;
  gameball = {
    mode = "linear";
    sens = 0.12;
    accel = 0.6;
    offset = 1.6;
    cap = 10.0;
  };
in
testers.runNixOSTest {
  name = "agogica";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ ../module.nix ];
      services.agogica = {
        enable = true;
        package = agogica;
        overrideGroup = "wheel";
        devices.test = {
          vendor = "1234";
          product = "5678";
          pointer = gameball;
        };
        default.pointer = {
          sens = 0.5;
          accel = 0.0;
          offset = 0.0;
        };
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

  testScript = ''
    import json
    from datetime import timedelta

    TOOLS = "${py}/bin/python3 ${tools}"
    FIFO = "/tmp/fake.fifo"


    def collect(*cmds, secs=1.0, fifo=FIFO, phys="agogica-test-mouse", virt="agogica test"):
        out = machine.succeed(f"{TOOLS} collect {fifo} {phys} '{virt}' {secs} " + " ".join(f"'{c}'" for c in cmds))
        return json.loads(out.strip().splitlines()[-1])


    def instance():
        out = machine.succeed("systemctl list-units --plain --no-legend --all 'agogica-test@*.service'")
        return out.split()[0] if out.strip() else None


    def node(name):
        return machine.succeed(f"{TOOLS} node '{name}'").strip()


    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -d /run/agogica", "stat -c %a:%G /run/agogica | grep -x 775:wheel")
    machine.succeed(f"mkfifo {FIFO}")
    machine.succeed(f"systemd-run --unit=fake-mouse {TOOLS} fake {FIFO} agogica-test-mouse 1234 5678")

    with subtest("udev starts an instance for the fake mouse, as a sandboxed non-root user"):
        machine.wait_until_succeeds("systemctl is-active 'agogica-test@event*.service'")
        unit = instance()
        pid = machine.succeed(f"systemctl show -p MainPID --value {unit}").strip()
        user = machine.succeed(f"ps -o user= -p {pid}").strip()
        print("instance", unit, "pid", pid, "user", user)
        assert user != "root", user
        machine.succeed("sleep 1")
        print(machine.succeed(f"journalctl -u {unit} --no-pager"))

    with subtest("a slow frame is scaled by sens, a fast burst by about 1.1"):
        r = collect("move 100 0")
        print("slow", r["out"]["frames"])
        assert r["out"]["frames"] == [[12, 0]], r
        r = collect("burst 3 60 -60")
        print("fast", r["out"]["frames"])
        assert len(r["out"]["frames"]) == 3, r
        for fx, fy in r["out"]["frames"][1:]:
            assert 1.05 <= fx / 60 <= 1.2 and -1.2 <= fy / 60 <= -1.05, r
        assert r["out"]["frames"][0][0] > 0

    with subtest("buttons pass through"):
        r = collect("btn 1", "btn 0")
        print("buttons", r["out"]["keys"])
        assert r["out"]["keys"] == [[272, 1], [272, 0]], r

    with subtest("the physical device is grabbed: a second reader sees nothing"):
        r = collect("move 100 0", "btn 1", "btn 0")
        print("phys", r["phys"], "out", r["out"])
        assert r["phys"]["events"] == 0 and r["phys"]["frames"] == [], r
        assert r["out"]["events"] > 0, r

    with subtest("the default curve leaves an absolute pointer alone"):
        tablet = node("QEMU QEMU USB Tablet")
        machine.wait_until_fails(f"systemctl is-active agogica-default@{tablet}.service", timeout=timedelta(seconds=10))
        machine.succeed(f"{TOOLS} grab 'QEMU QEMU USB Tablet'")

    with subtest("a pointer no entry matches gets the default curve"):
        machine.succeed(f"mkfifo {FIFO}.2")
        machine.succeed(f"systemd-run --unit=fake-mouse2 {TOOLS} fake {FIFO}.2 other-mouse beef 0001")
        mouse2 = node("other-mouse")
        machine.wait_until_succeeds(f"systemctl is-active agogica-default@{mouse2}.service")
        machine.succeed("sleep 1")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="agogica default")
        print("default", r)
        assert r["out"]["frames"] == [[50, 0]], r
        assert r["phys"]["events"] == 0, r
        machine.succeed("agogica show default | grep -i base")
        machine.succeed("su alice -s /bin/sh -c 'agogica try default pointer.sens=1'")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="agogica default")
        assert r["out"]["frames"] == [[100, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'agogica reset default'")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="agogica default")
        assert r["out"]["frames"] == [[50, 0]], r

    with subtest("a clone keeps its device's bus, vendor and product ids"):
        ids = machine.succeed("cd /sys/class/input && for d in input*; do echo $(cat $d/name):$(cat $d/id/bustype $d/id/vendor $d/id/product); done")
        print(ids)
        lines = ids.splitlines()
        assert "agogica test:0003 1234 5678" in lines, ids
        assert "agogica default:0003 beef 0001" in lines, ids

    with subtest("an unserved mouse shows the reader works"):
        machine.succeed("systemctl stop 'agogica-default@event*.service'")
        machine.succeed("sleep 1")
        r = collect("move 5 5", fifo=f"{FIFO}.2", phys="other-mouse", virt="other-mouse")
        print("control", r["phys"])
        assert r["phys"]["frames"] == [[5, 5]], r
        machine.succeed("systemctl list-units --plain --no-legend 'agogica-*@*' | grep -c . | grep -x 1")
        machine.succeed(f"echo destroy > {FIFO}.2")

    with subtest("agogica try as a member of the override group changes the output"):
        status, out = machine.execute("su bob -s /bin/sh -c 'agogica try test pointer.sens=9' 2>&1")
        print("bob:", out)
        assert status != 0 and "Permission denied" in out, (status, out)
        machine.succeed("su alice -s /bin/sh -c 'agogica try test pointer.sens=0.5 && agogica show test' | tee /dev/stderr | grep -i override")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0")
        print("try sens=0.5", r["out"]["frames"])
        assert r["out"]["frames"] == [[50, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'agogica try test pointer.mode=lut pointer.step=1 pointer.points=[0,2,4] pointer.sens=1'")
        machine.succeed("sleep 0.5")
        r = collect("move 50 0")
        print("try lut", r["out"]["frames"])
        assert r["out"]["frames"] == [[100, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'agogica try test pointer.angle_x=90 pointer.angle_y=90'")
        machine.succeed("sleep 0.5")
        r = collect("move 50 0")
        print("try angle", r["out"]["frames"])
        assert r["out"]["frames"] == [[0, 100]], r
        machine.succeed("su alice -s /bin/sh -c 'agogica try test pointer.angle_x=0 pointer.angle_y=0'")
        machine.succeed("sleep 0.5")
        status, out = machine.execute("su alice -s /bin/sh -c 'agogica try test pointer.sens=nan' 2>&1")
        assert status != 0, out
        r = collect("move 50 0")
        assert r["out"]["frames"] == [[100, 0]], ("an invalid try must not change anything", r)
        machine.succeed("echo 'sens = ' > /run/agogica/test.toml; sleep 0.5")
        r = collect("move 50 0")
        assert r["out"]["frames"] == [[100, 0]], ("an invalid override file keeps the settings", r)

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
            got = machine.succeed(f"zsh -f ${completeLine} '{typed}'").removesuffix("\n")
            print(repr(typed), repr(got))
            assert got.rstrip() == line.rstrip(), (typed, got)
        machine.fail("test -e /tmp/ran")

    with subtest("agogica reset restores the base curve"):
        machine.succeed("su alice -s /bin/sh -c 'agogica reset test'")
        machine.fail("test -e /run/agogica/test.toml")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0")
        print("reset", r["out"]["frames"])
        assert r["out"]["frames"] == [[12, 0]], r
        machine.succeed("agogica show test | grep -i base")

    with subtest("agogica-attach starts instances for devices that are already there"):
        unit = instance().split()[0]
        machine.succeed(f"systemctl stop {unit}")
        machine.fail("systemctl is-active 'agogica-test@event*.service'")
        machine.succeed("systemctl restart agogica-attach")
        machine.wait_until_succeeds("systemctl is-active 'agogica-test@event*.service'")
        machine.succeed("sleep 1")
        r = collect("move 100 0")
        assert r["out"]["frames"] == [[12, 0]], r

    with subtest("an instance starts when a uaccess ACL on /dev/uinput has group::---"):
        # logind adds the user entry while the node is still 0600 root:root (Steam tags
        # uinput uaccess); the later chmod 0660 then changes only the mask.
        unit = instance()
        machine.succeed(f"systemctl stop {unit}")
        machine.succeed("setfacl -b /dev/uinput", "chmod 0600 /dev/uinput", "setfacl -m u:bob:rw /dev/uinput", "chmod 0660 /dev/uinput")
        acl = machine.succeed("getfacl -p /dev/uinput")
        print(acl)
        assert "group::---" in acl.splitlines(), acl
        machine.succeed("systemctl restart agogica-attach")
        machine.succeed("sleep 2")
        journal = machine.succeed(f"journalctl -u {unit} --no-pager")
        print(journal)
        assert "Permission denied" not in journal, journal
        machine.wait_until_succeeds(f"systemctl is-active {unit}")
        r = collect("move 100 0")
        assert r["out"]["frames"] == [[12, 0]], r

    with subtest("agogica-attach hands a mouse from the default instance to its named one"):
        mouse = node("agogica-test-mouse")
        machine.succeed(f"systemctl stop agogica-test@{mouse}.service")
        machine.succeed(f"systemctl start agogica-default@{mouse}.service", "sleep 1")
        machine.succeed(f"systemctl is-active agogica-default@{mouse}.service")
        machine.succeed("systemctl restart agogica-attach", "sleep 3")
        print(machine.succeed(f"journalctl -u agogica-default@{mouse} -u agogica-test@{mouse} --no-pager | tail -n 20"))
        machine.fail(f"systemctl is-active agogica-default@{mouse}.service")
        machine.succeed(f"systemctl is-active agogica-test@{mouse}.service")
        r = collect("move 100 0")
        assert r["out"]["frames"] == [[12, 0]], r

    with subtest("a release lost to a full buffer is resynced, not left held"):
        unit = instance()

        def keys():
            return json.loads(machine.succeed(f"{TOOLS} keys 'agogica test'").strip())

        def send(*cmds):
            for c in cmds:
                machine.succeed(f"echo '{c}' > {FIFO}", "sleep 0.3")

        send("btn 1")
        assert keys() == [272], keys()
        machine.succeed(f"systemctl kill -s STOP {unit}")
        # Each burst overflows the client buffer, which then keeps only the newest event.
        send("burst 500 1 1", "btn 0", "burst 500 1 1")
        machine.succeed(f"systemctl kill -s CONT {unit}", "sleep 0.5")
        send("move 1 0")
        print(machine.succeed(f"journalctl -u {unit} --no-pager | tail -n 5"))
        assert keys() == [], keys()

    with subtest("destroying the device stops the instance"):
        unit = instance()
        machine.succeed(f"echo destroy > {FIFO}")
        machine.wait_until_fails("systemctl is-active 'agogica-test@event*.service'")
        machine.wait_until_succeeds("! grep -rl 'agogica test' /sys/class/input/*/name")
        print(machine.succeed("journalctl -u 'agogica-test@*' --no-pager"))
  '';
}
