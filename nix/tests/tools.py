import json
import os
import select
import struct
import sys
import time

UHID_DESTROY, UHID_CREATE2, UHID_INPUT2 = 1, 11, 12
BUS_USB = 0x03

# A mouse: 3 buttons, relative X/Y/wheel as signed bytes; reports are <buttons, x, y,
# wheel>. A boot keyboard without LEDs: reports are <modifiers, 0, six usages of keys
# that are down>, and its keys make udev set ID_INPUT_KEYBOARD. The {} is for a report id.
MOUSE = (
    "05010902a101{}0901a100"  # usage page generic desktop, mouse, collection
    "05091901290315002501950375018102"  # 3 button bits
    "950175058103"  # 5 bits of padding
    "05010930093109381581257f750895038106"  # X Y wheel
    "c0c0"
)
KEYBOARD = (
    "05010906a101{}"  # usage page generic desktop, keyboard, collection
    "050719e029e715002501750195088102"  # 8 modifier bits
    "950175088101"  # a byte of padding
    "95067508150025650507190029658100"  # 6 keys, of the usages 0 to 0x65
    "c0"
)
# By the kind of device. A combo is one HID device with a mouse and a keyboard, as a
# mouse whose extra buttons send keys is: the kernel makes a node for each, named after
# the device with " Mouse" and " Keyboard", and each report starts with the id of its own.
DESCRIPTORS = {
    "mouse": bytes.fromhex(MOUSE.format("")),
    "combo": bytes.fromhex(MOUSE.format("8501") + KEYBOARD.format("8502")),
}


def fake(fifo, name, vendor, product, uniq="", kind="mouse"):
    descriptor = DESCRIPTORS[kind]
    uhid = os.open("/dev/uhid", os.O_RDWR)
    create = struct.pack(
        "<I128s64s64sHHIIII",
        UHID_CREATE2,
        name.encode(),
        b"",
        uniq.encode(),
        len(descriptor),
        BUS_USB,
        int(vendor, 16),
        int(product, 16),
        0,
        0,
    ) + descriptor
    os.write(uhid, create)
    buttons = 0

    def write(report_id, data):
        if kind == "combo":
            data = bytes([report_id]) + data
        os.write(uhid, struct.pack("<IH", UHID_INPUT2, len(data)) + data)

    def report(dx=0, dy=0, wheel=0):
        write(1, struct.pack("<Bbbb", buttons, dx, dy, wheel))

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
                report()
            elif w[0] == "wheel":
                report(wheel=int(w[1]))
            elif w[0] == "key":
                # The usages of the keys that are down, none for none.
                write(2, bytes([0, 0] + [int(u) for u in w[1:]]).ljust(8, b"\0"))
            elif w[0] == "destroy":
                os.write(uhid, struct.pack("<I", UHID_DESTROY))
                return


def find(name, like=None, timeout=30):
    """The one device of that name, and of the bus, vendor and product of `like`: a clone
    keeps those of its device, and its name alone may be that of another clone. The clones
    of two devices of one model differ in nothing, and a path names one of them."""
    import evdev

    if name.startswith("/dev/"):
        return evdev.InputDevice(name)

    end = time.monotonic() + timeout
    while True:
        found = []
        for path in evdev.list_devices():
            d = evdev.InputDevice(path)
            if d.name == name and (like is None or d.info[:3] == like.info[:3]):
                found.append(d)
            else:
                d.close()
        if len(found) == 1:
            return found[0]
        if time.monotonic() > end:
            raise SystemExit(f"{len(found)} input devices named {name!r}, expected 1")
        time.sleep(0.1)


def collect(fifo, phys_name, out_name, commands):
    """Sends the commands, and prints what a reader of each device saw of them: the
    frames that move the pointer, the key events, and the wheel events as [code, value]."""
    from evdev import ecodes as e

    phys = find(phys_name)
    devs = {"phys": phys, "out": find(out_name, phys)}
    result = {k: {"frames": [], "keys": [], "wheel": []} for k in devs}
    wheels = (e.REL_WHEEL, e.REL_HWHEEL, e.REL_WHEEL_HI_RES, e.REL_HWHEEL_HI_RES)
    cur = {k: [0, 0] for k in devs}
    # A wheel click that this run alone sends: once it comes out, all before it has. It
    # turns upwards, and so does nothing else: the commands must turn or scroll downwards,
    # or sideways, and a mark that an earlier run sent may still come.
    mark = os.getpid() % 127 + 1
    with open(fifo, "w") as f:
        for c in commands:
            # Not a wait for the daemon: the time between two reports is what the curve
            # reads the speed from, and a report that closely follows another is fast.
            time.sleep(0.3)
            f.write(c + "\n")
            f.flush()
        end = time.monotonic() + 60
        sent = 0.0
        done = False
        while not done:
            now = time.monotonic()
            if now > end:
                raise SystemExit(f"the mark did not come out of {out_name!r}")
            if now - sent > 1:
                # Again, since a daemon that fell behind may drop the first.
                f.write(f"wheel {mark}\n")
                f.flush()
                sent = now
            for d in select.select(list(devs.values()), [], [], 0.1)[0]:
                k = "phys" if d is phys else "out"
                for ev in d.read():
                    if ev.type == e.EV_SYN:
                        if ev.code == e.SYN_REPORT and cur[k] != [0, 0]:
                            result[k]["frames"].append(cur[k])
                        cur[k] = [0, 0]
                    elif ev.type == e.EV_KEY:
                        result[k]["keys"].append([ev.code, ev.value])
                    elif ev.type == e.EV_REL and ev.code == e.REL_X:
                        cur[k][0] += ev.value
                    elif ev.type == e.EV_REL and ev.code == e.REL_Y:
                        cur[k][1] += ev.value
                    elif ev.type == e.EV_REL and ev.code in wheels:
                        if ev.code in (e.REL_WHEEL, e.REL_WHEEL_HI_RES) and ev.value > 0:
                            done = done or (k, ev.code, ev.value) == ("out", e.REL_WHEEL, mark)
                        else:
                            result[k]["wheel"].append([ev.code, ev.value])
    print(json.dumps(result))


def watch(name, out, grab=""):
    """Writes "ready" to the file `out`, then each key event of the device as "code value"."""
    from evdev import ecodes as e

    d = find(name)
    if grab:
        d.grab()
    with open(out, "w") as f:
        print("ready", file=f, flush=True)
        for ev in d.read_loop():
            if ev.type == e.EV_KEY:
                print(ev.code, ev.value, file=f, flush=True)


if __name__ == "__main__":
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "fake":
        fake(*args)
    elif cmd == "collect":
        collect(args[0], args[1], args[2], args[3:])
    elif cmd == "watch":
        watch(*args)
    elif cmd == "node":
        print(os.path.basename(find(args[0]).path))
    elif cmd == "keys":
        print(json.dumps(find(args[0]).active_keys()))
    elif cmd == "grab":
        # fails with EBUSY while another reader holds the grab
        d = find(args[0])
        d.grab()
        d.ungrab()
