import json
import os
import select
import struct
import sys
import time

UHID_DESTROY, UHID_CREATE2, UHID_INPUT2 = 1, 11, 12
BUS_USB = 0x03

# 3 buttons, relative X/Y/wheel as signed bytes; reports are <buttons, x, y, wheel>.
DESCRIPTOR = bytes.fromhex(
    "05010902a1010901a100"  # usage page generic desktop, mouse, collection
    "05091901290315002501950375018102"  # 3 button bits
    "950175058103"  # 5 bits of padding
    "05010930093109381581257f750895038106"  # X Y wheel
    "c0c0"
)


def fake(fifo, name, vendor, product):
    uhid = os.open("/dev/uhid", os.O_RDWR)
    create = struct.pack(
        "<I128s64s64sHHIIII",
        UHID_CREATE2,
        name.encode(),
        b"",
        b"",
        len(DESCRIPTOR),
        BUS_USB,
        int(vendor, 16),
        int(product, 16),
        0,
        0,
    ) + DESCRIPTOR
    os.write(uhid, create)
    buttons = 0

    def report(dx, dy):
        data = struct.pack("<Bbbb", buttons, dx, dy, 0)
        os.write(uhid, struct.pack("<IH", UHID_INPUT2, len(data)) + data)

    with open(os.open(fifo, os.O_RDWR)) as cmds:
        for line in cmds:
            w = line.split()
            if not w:
                continue
            if w[0] == "move":
                report(int(w[1]), int(w[2]))
            elif w[0] == "burst":
                for _ in range(int(w[1])):
                    report(int(w[2]), int(w[3]))
            elif w[0] == "btn":
                buttons = int(w[1])
                report(0, 0)
            elif w[0] == "destroy":
                os.write(uhid, struct.pack("<I", UHID_DESTROY))
                return


def find(name, timeout=10):
    import evdev

    end = time.time() + timeout
    while time.time() < end:
        for path in evdev.list_devices():
            d = evdev.InputDevice(path)
            if d.name == name:
                return d
            d.close()
        time.sleep(0.1)
    raise SystemExit(f"no input device named {name!r}")


def collect(fifo, phys_name, out_name, seconds, commands):
    from evdev import ecodes as e

    devs = {"phys": find(phys_name), "out": find(out_name)}
    result = {k: {"events": 0, "frames": [], "keys": [], "wheel": 0} for k in devs}
    cur = {k: [0, 0] for k in devs}
    with open(fifo, "w") as f:
        for c in commands:
            time.sleep(0.3)
            f.write(c + "\n")
            f.flush()
    end = time.time() + seconds
    while time.time() < end:
        ready, _, _ = select.select(list(devs.values()), [], [], 0.1)
        for d in ready:
            k = "phys" if d is devs["phys"] else "out"
            for ev in d.read():
                if ev.type == e.EV_SYN:
                    if ev.code == e.SYN_REPORT and (cur[k] != [0, 0]):
                        result[k]["frames"].append(cur[k])
                    cur[k] = [0, 0]
                    continue
                result[k]["events"] += 1
                if ev.type == e.EV_REL and ev.code == e.REL_X:
                    cur[k][0] += ev.value
                elif ev.type == e.EV_REL and ev.code == e.REL_Y:
                    cur[k][1] += ev.value
                elif ev.type == e.EV_KEY:
                    result[k]["keys"].append([ev.code, ev.value])
    print(json.dumps(result))


if __name__ == "__main__":
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "fake":
        fake(*args)
    elif cmd == "node":
        print(os.path.basename(find(args[0]).path))
    elif cmd == "keys":
        print(json.dumps(find(args[0]).active_keys()))
    elif cmd == "grab":
        # fails with EBUSY while another reader holds the grab
        d = find(args[0])
        d.grab()
        d.ungrab()
    else:
        collect(args[0], args[1], args[2], float(args[3]), args[4:])
