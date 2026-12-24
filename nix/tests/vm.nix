{
  testers,
  python3,
  rubato,
}:

let
  py = python3.withPackages (ps: [ ps.evdev ]);
  tools = ./test-tools.py;
  gameball = {
    mode = "linear";
    sens = 0.12;
    accel = 0.6;
    offset = 1.6;
    cap = 10.0;
  };
in
testers.runNixOSTest {
  name = "rubato";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ ../../modules/rubato.nix ];
      services.rubato = {
        enable = true;
        package = rubato;
        overrideGroup = "wheel";
        devices.test = {
          vendor = "1234";
          product = "5678";
          settings = gameball;
        };
        default = {
          sens = 0.5;
          accel = 0.0;
          offset = 0.0;
        };
      };
      boot.kernelModules = [ "uhid" ];
      environment.systemPackages = [ py ];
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


    def collect(*cmds, secs=1.0, fifo=FIFO, phys="rubato-test-mouse", virt="rubato test"):
        out = machine.succeed(f"{TOOLS} collect {fifo} {phys} '{virt}' {secs} " + " ".join(f"'{c}'" for c in cmds))
        return json.loads(out.strip().splitlines()[-1])


    def instance():
        out = machine.succeed("systemctl list-units --plain --no-legend --all 'rubato-test@*.service'")
        return out.split()[0] if out.strip() else None


    def node(name):
        return machine.succeed(f"{TOOLS} node '{name}'").strip()


    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -d /run/rubato", "stat -c %a:%G /run/rubato | grep -x 775:wheel")
    machine.succeed(f"mkfifo {FIFO}")
    machine.succeed(f"systemd-run --unit=fake-mouse {TOOLS} fake {FIFO} rubato-test-mouse 1234 5678")

    with subtest("udev starts an instance for the fake mouse, as a sandboxed non-root user"):
        machine.wait_until_succeeds("systemctl is-active 'rubato-test@event*.service'")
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
        machine.wait_until_fails(f"systemctl is-active rubato-default@{tablet}.service", timeout=timedelta(seconds=10))
        machine.succeed(f"{TOOLS} grab 'QEMU QEMU USB Tablet'")

    with subtest("a pointer no entry matches gets the default curve"):
        machine.succeed(f"mkfifo {FIFO}.2")
        machine.succeed(f"systemd-run --unit=fake-mouse2 {TOOLS} fake {FIFO}.2 other-mouse beef 0001")
        mouse2 = node("other-mouse")
        machine.wait_until_succeeds(f"systemctl is-active rubato-default@{mouse2}.service")
        machine.succeed("sleep 1")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="rubato default")
        print("default", r)
        assert r["out"]["frames"] == [[50, 0]], r
        assert r["phys"]["events"] == 0, r
        machine.succeed("rubato show default | grep -i base")
        machine.succeed("su alice -s /bin/sh -c 'rubato try default sens=1'")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="rubato default")
        assert r["out"]["frames"] == [[100, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'rubato reset default'")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0", fifo=f"{FIFO}.2", phys="other-mouse", virt="rubato default")
        assert r["out"]["frames"] == [[50, 0]], r

    with subtest("a clone keeps its device's bus, vendor and product ids"):
        ids = machine.succeed("cd /sys/class/input && for d in input*; do echo $(cat $d/name):$(cat $d/id/bustype $d/id/vendor $d/id/product); done")
        print(ids)
        lines = ids.splitlines()
        assert "rubato test:0003 1234 5678" in lines, ids
        assert "rubato default:0003 beef 0001" in lines, ids

    with subtest("an unserved mouse shows the reader works"):
        machine.succeed("systemctl stop 'rubato-default@event*.service'")
        machine.succeed("sleep 1")
        r = collect("move 5 5", fifo=f"{FIFO}.2", phys="other-mouse", virt="other-mouse")
        print("control", r["phys"])
        assert r["phys"]["frames"] == [[5, 5]], r
        machine.succeed("systemctl list-units --plain --no-legend 'rubato-*@*' | grep -c . | grep -x 1")
        machine.succeed(f"echo destroy > {FIFO}.2")

    with subtest("rubato try as a member of the override group changes the output"):
        status, out = machine.execute("su bob -s /bin/sh -c 'rubato try test sens=9' 2>&1")
        print("bob:", out)
        assert status != 0 and "Permission denied" in out, (status, out)
        machine.succeed("su alice -s /bin/sh -c 'rubato try test sens=0.5 && rubato show test' | tee /dev/stderr | grep -i override")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0")
        print("try sens=0.5", r["out"]["frames"])
        assert r["out"]["frames"] == [[50, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'rubato try test mode=lut step=1 points=[0,2,4] sens=1'")
        machine.succeed("sleep 0.5")
        r = collect("move 50 0")
        print("try lut", r["out"]["frames"])
        assert r["out"]["frames"] == [[100, 0]], r
        machine.succeed("su alice -s /bin/sh -c 'rubato try test angle_x=90 angle_y=90'")
        machine.succeed("sleep 0.5")
        r = collect("move 50 0")
        print("try angle", r["out"]["frames"])
        assert r["out"]["frames"] == [[0, 100]], r
        machine.succeed("su alice -s /bin/sh -c 'rubato try test angle_x=0 angle_y=0'")
        machine.succeed("sleep 0.5")
        status, out = machine.execute("su alice -s /bin/sh -c 'rubato try test sens=nan' 2>&1")
        assert status != 0, out
        r = collect("move 50 0")
        assert r["out"]["frames"] == [[100, 0]], ("an invalid try must not change anything", r)
        machine.succeed("echo 'sens = ' > /run/rubato/test.toml; sleep 0.5")
        r = collect("move 50 0")
        assert r["out"]["frames"] == [[100, 0]], ("an invalid override file keeps the settings", r)

    with subtest("rubato reset restores the base curve"):
        machine.succeed("su alice -s /bin/sh -c 'rubato reset test'")
        machine.fail("test -e /run/rubato/test.toml")
        machine.succeed("sleep 0.5")
        r = collect("move 100 0")
        print("reset", r["out"]["frames"])
        assert r["out"]["frames"] == [[12, 0]], r
        machine.succeed("rubato show test | grep -i base")

    with subtest("rubato-attach starts instances for devices that are already there"):
        unit = instance().split()[0]
        machine.succeed(f"systemctl stop {unit}")
        machine.fail("systemctl is-active 'rubato-test@event*.service'")
        machine.succeed("systemctl restart rubato-attach")
        machine.wait_until_succeeds("systemctl is-active 'rubato-test@event*.service'")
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
        machine.succeed("systemctl restart rubato-attach")
        machine.succeed("sleep 2")
        journal = machine.succeed(f"journalctl -u {unit} --no-pager")
        print(journal)
        assert "Permission denied" not in journal, journal
        machine.wait_until_succeeds(f"systemctl is-active {unit}")
        r = collect("move 100 0")
        assert r["out"]["frames"] == [[12, 0]], r

    with subtest("rubato-attach hands a mouse from the default instance to its named one"):
        mouse = node("rubato-test-mouse")
        machine.succeed(f"systemctl stop rubato-test@{mouse}.service")
        machine.succeed(f"systemctl start rubato-default@{mouse}.service", "sleep 1")
        machine.succeed(f"systemctl is-active rubato-default@{mouse}.service")
        machine.succeed("systemctl restart rubato-attach", "sleep 3")
        print(machine.succeed(f"journalctl -u rubato-default@{mouse} -u rubato-test@{mouse} --no-pager | tail -n 20"))
        machine.fail(f"systemctl is-active rubato-default@{mouse}.service")
        machine.succeed(f"systemctl is-active rubato-test@{mouse}.service")
        r = collect("move 100 0")
        assert r["out"]["frames"] == [[12, 0]], r

    with subtest("a release lost to a full buffer is resynced, not left held"):
        unit = instance()

        def keys():
            return json.loads(machine.succeed(f"{TOOLS} keys 'rubato test'").strip())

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
        machine.wait_until_fails("systemctl is-active 'rubato-test@event*.service'")
        machine.wait_until_succeeds("! grep -rl 'rubato test' /sys/class/input/*/name")
        print(machine.succeed("journalctl -u 'rubato-test@*' --no-pager"))
  '';
}
