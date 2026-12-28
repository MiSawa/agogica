use crate::accel::{Accelerator, PointerTransform};
use crate::config::{self, DeviceConfig};
use crate::keys::{Binding, Keys};
use crate::scroll::{Mode, NOTCH, Scroll, ScrollTransform, WHEELS};
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{
    AttributeSet, AttributeSetRef, EventType, InputEvent, KeyCode, PropType, RelativeAxisCode,
    SynchronizationCode,
};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::UNIX_EPOCH;

const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;

/// The nodes of a device, in the order they are held in: the one with the motion, which
/// every device has, and that of its keyboard.
const POINTER: usize = 0;
const KEYBOARD: usize = 1;

/// What a frame needs of the settings that a reload may change.
struct Live {
    pointer: PointerTransform,
    scroll: ScrollTransform,
}

impl From<&DeviceConfig> for Live {
    fn from(c: &DeviceConfig) -> Self {
        Live {
            pointer: PointerTransform::from(&c.pointer),
            scroll: ScrollTransform::from(&c.scroll),
        }
    }
}

/// The frame of one node in progress, up to its SYN_REPORT.
#[derive(Default)]
struct Partial {
    events: Vec<InputEvent>,
    /// After a drop: what is left of the frame that was cut is not whole.
    cut: bool,
}

/// What becomes of one device's events on their way to the clones. It holds no file and
/// reads no clock, so that it can be tested: `run` reads and writes for it, and the time
/// is that of the events. The frames are put together by node, and the keys of both
/// nodes go through the same bindings.
#[derive(Default)]
struct Core {
    acc: Accelerator,
    keys: Keys,
    scroll: Scroll,
    /// The mode that was in force at the end of the last frame.
    mode: Option<Mode>,
    /// The codes of the wheel axes of the device whose high-resolution axis only the
    /// clone has, each with the code of that axis.
    add_hi_res: Vec<(u16, u16)>,
    partial: [Partial; 2],
}

fn time_us(ev: &InputEvent) -> u64 {
    let since_zero = ev.timestamp().duration_since(UNIX_EPOCH);
    since_zero.map_or(0, |d| d.as_micros() as u64)
}

impl Core {
    /// Takes what one read of a node gave and returns the frames for the clones, each
    /// without its SYN_REPORT. `key_state` reads which keys the nodes hold down.
    ///
    /// SYN_DROPPED says that the kernel threw events away. Reading the key state then
    /// also removes the key events that the kernel still has queued, so the state is
    /// newer than every key event read before it and older than every one read after:
    /// the rest of this read is thrown away, as are the keys of the other node's frame
    /// in progress, the keys that changed unseen go through the bindings as the others
    /// do, and the key events that follow count again at once. The other events wait for
    /// the next SYN_REPORT when the read ended inside a frame, which then has lost its
    /// beginning.
    fn feed(
        &mut self,
        node: usize,
        live: &Live,
        events: impl IntoIterator<Item = InputEvent>,
        key_state: impl Fn() -> io::Result<AttributeSet<KeyCode>>,
    ) -> io::Result<Vec<Vec<InputEvent>>> {
        let mut out: Vec<Vec<InputEvent>> = Vec::new();
        let is_key = |ev: &InputEvent| ev.event_type() == EventType::KEY;
        let is_report = |ev: &InputEvent| {
            ev.event_type() == EventType::SYNCHRONIZATION
                && ev.code() == SynchronizationCode::SYN_REPORT.0
        };
        let mut events = events.into_iter();
        while let Some(ev) = events.next() {
            if ev.event_type() != EventType::SYNCHRONIZATION {
                // Of the keyboard's events, only the keys have a clone to go to.
                if is_key(&ev) || (node == POINTER && !self.partial[node].cut) {
                    self.partial[node].events.push(ev);
                }
            } else if ev.code() == SynchronizationCode::SYN_DROPPED.0 {
                for partial in &mut self.partial {
                    partial.events.retain(|waiting| !is_key(waiting));
                }
                self.partial[node].events.clear();
                self.acc.reset_timing();
                let whole = events.by_ref().last().is_some_and(|last| is_report(&last));
                self.partial[node].cut = !whole;
                let mut keys = Vec::new();
                self.keys.sync(&key_state()?, time_us(&ev), &mut keys);
                out.push(keys);
            } else if is_report(&ev) {
                out.extend(self.end_frame(node, live, time_us(&ev)));
                self.partial[node].cut = false;
            }
        }
        out.retain(|frame| !frame.is_empty());
        Ok(out)
    }

    /// The frame of a node as the clones get it, and after it a frame that releases the
    /// keys that it tapped. The keys go through the bindings first. The motion then goes
    /// to the mode that is in force after them, or through the curve when none is, and
    /// comes after the rest, which passes as it is. Every event is made anew, so that
    /// none carries a time and the kernel stamps them all as it does the motion.
    fn end_frame(&mut self, node: usize, live: &Live, t_us: u64) -> [Vec<InputEvent>; 2] {
        let (mut dx, mut dy) = (0i32, 0i32);
        let mut out = Vec::with_capacity(self.partial[node].events.len() + 2);
        for ev in self.partial[node].events.drain(..) {
            let (ty, code, value) = (ev.event_type(), ev.code(), ev.value());
            if ty == EventType::KEY {
                self.keys.key(KeyCode(code), value, t_us, &mut out);
            } else if ty == EventType::RELATIVE && code == RelativeAxisCode::REL_X.0 {
                dx = dx.saturating_add(value);
            } else if ty == EventType::RELATIVE && code == RelativeAxisCode::REL_Y.0 {
                dy = dy.saturating_add(value);
            } else {
                out.push(InputEvent::new(ty.0, code, value));
                // libinput makes up no high-resolution event for the wheel of a virtual
                // device that has the high-resolution axis, as the clone then has.
                let is_low = |(low, _): &&(u16, u16)| ty == EventType::RELATIVE && *low == code;
                if let Some((_, high)) = self.add_hi_res.iter().find(is_low) {
                    out.push(InputEvent::new(ty.0, *high, value.saturating_mul(NOTCH)));
                }
            }
        }
        // A mode starts with nothing left of the motion that another took.
        let mode = self.keys.mode();
        if mode != self.mode {
            self.scroll.reset();
            self.mode = mode;
        }
        match mode {
            _ if (dx, dy) == (0, 0) => {}
            None => {
                let (ox, oy) = self.acc.frame(&live.pointer, t_us, dx, dy);
                for (code, value) in [(RelativeAxisCode::REL_X, ox), (RelativeAxisCode::REL_Y, oy)]
                {
                    if value != 0 {
                        out.push(InputEvent::new(EventType::RELATIVE.0, code.0, value));
                    }
                }
            }
            Some(mode) => {
                let (ux, uy) = live.pointer.calibrated(dx as f64, dy as f64);
                self.keys.moved(live.scroll.notches(ux.hypot(uy)));
                self.scroll
                    .frame(&live.scroll, mode, t_us, (ux, uy), &mut out);
            }
        }
        let mut after = Vec::new();
        self.keys.release_taps(&mut after);
        [out, after]
    }
}

fn errno() -> io::Error {
    io::Error::last_os_error()
}

fn is_relative_pointer(dev: &RawDevice) -> bool {
    let rel_xy = dev.supported_relative_axes().is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    rel_xy && !dev.supported_events().contains(EventType::ABSOLUTE)
}

/// What tells the nodes of one physical device from those of another of the same model.
struct Origin<'a> {
    /// Bus, vendor and product.
    ids: [u16; 3],
    phys: &'a str,
    uniq: &'a str,
}

fn origin(dev: &RawDevice) -> Origin<'_> {
    let id = dev.input_id();
    Origin {
        ids: [id.bus_type().0, id.vendor(), id.product()],
        phys: dev.physical_path().unwrap_or(""),
        uniq: dev.unique_name().unwrap_or(""),
    }
}

/// Whether two nodes are of one physical device: of the same model, with the same serial
/// number or Bluetooth address, and at the same port, which `phys` names before the
/// number of the interface. A node without `phys`, as a uinput device is, is of none.
fn same_device(a: &Origin, b: &Origin) -> bool {
    fn port(phys: &str) -> &str {
        let stem = phys.trim_end_matches(|c: char| c.is_ascii_digit());
        stem.strip_suffix("/input").unwrap_or(phys)
    }
    let placed = !a.phys.is_empty() && !b.phys.is_empty();
    a.ids == b.ids && a.uniq == b.uniq && placed && port(a.phys) == port(b.phys)
}

/// The node at `path` when it is of the same device as the pointer: the path is that of
/// a keyboard of this model, of which more than one may be plugged.
fn keyboard_of(pointer: &RawDevice, path: &str) -> Result<RawDevice, String> {
    let dev = RawDevice::open(path).map_err(|e| format!("{path}: {e}"))?;
    if !same_device(&origin(pointer), &origin(&dev)) {
        return Err(format!("{path} is not the keyboard side of this device"));
    }
    Ok(dev)
}

/// Makes the reads of a node return at once, and its events carry the monotonic clock:
/// the times are only used for intervals, which it measures even when the wall clock is
/// set, and those of two nodes are compared.
fn set_up(dev: &RawDevice) -> Result<(), String> {
    let fd = dev.as_raw_fd();
    let clock: libc::c_int = libc::CLOCK_MONOTONIC;
    if unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &clock as *const libc::c_int) } < 0 {
        return Err(format!("EVIOCSCLOCKID: {}", errno()));
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(format!("O_NONBLOCK: {}", errno()));
    }
    Ok(())
}

/// The clone of the pointer has what the device has, and what the bindings add to it:
/// `keys` are those of the device and those that the bindings send, and with `wheels`
/// come the wheel axes that a scroll mode sends. A device node cannot take a key or an
/// axis later.
fn clone_of(
    dev: &RawDevice,
    name: &str,
    keys: &AttributeSetRef<KeyCode>,
    wheels: bool,
) -> io::Result<VirtualDevice> {
    let mut b = VirtualDevice::builder()?
        .name(name)
        .input_id(dev.input_id());
    if keys.iter().next().is_some() {
        b = b.with_keys(keys)?;
    }
    let axes = dev.supported_relative_axes().into_iter().flatten();
    let mut axes: AttributeSet<RelativeAxisCode> = axes.collect();
    for (low, high) in WHEELS.into_iter().filter(|_| wheels) {
        axes.insert(low);
        axes.insert(high);
    }
    b = b.with_relative_axes(&axes)?;
    if let Some(m) = dev.misc_properties() {
        b = b.with_msc(m)?;
    }
    let props: AttributeSet<PropType> = dev.properties().iter().collect();
    b.with_properties(&props)?.build()
}

/// The clone of the keyboard has its keys and nothing else: a lock key lights no LED.
fn keyboard_clone_of(dev: &RawDevice, name: &str) -> io::Result<VirtualDevice> {
    let keys = dev.supported_keys().unwrap_or_default();
    let b = VirtualDevice::builder()?.name(name);
    b.input_id(dev.input_id()).with_keys(keys)?.build()
}

/// Splits a frame between the clone of the pointer and that of the keyboard. A key goes
/// to the pointer's when that has it, as it has the keys of its node and those that the
/// bindings send, and to the keyboard's otherwise.
fn route(frame: Vec<InputEvent>, pointer_keys: &AttributeSetRef<KeyCode>) -> [Vec<InputEvent>; 2] {
    let of_pointer = |ev: &InputEvent| {
        ev.event_type() != EventType::KEY || pointer_keys.contains(KeyCode(ev.code()))
    };
    let (pointer, keyboard) = frame.into_iter().partition(of_pointer);
    [pointer, keyboard]
}

/// The keys that the nodes hold down.
fn key_state(devs: &[RawDevice]) -> io::Result<AttributeSet<KeyCode>> {
    let mut held = AttributeSet::new();
    for dev in devs {
        for key in dev.get_key_state()?.iter() {
            held.insert(key);
        }
    }
    Ok(held)
}

/// Grabs the nodes unless one of their keys is down: whoever read the press from the
/// node would never read the release. The second look is for a press just before the
/// grab; it also drops the key events queued until then, which the others have read.
fn grab_if_idle(devs: &mut [RawDevice]) -> io::Result<bool> {
    fn idle(devs: &[RawDevice]) -> io::Result<bool> {
        Ok(key_state(devs)?.iter().next().is_none())
    }
    if !idle(devs)? {
        return Ok(false);
    }
    for dev in devs.iter_mut() {
        dev.grab()?;
    }
    if !idle(devs)? {
        for dev in devs.iter_mut() {
            dev.ungrab()?;
        }
        return Ok(false);
    }
    Ok(true)
}

fn pollin(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

/// Watches for /run/agogica to appear, as it does again after it was removed, and then
/// for overrides in it. Says whether the directory is there to be watched.
fn watch(inotify: &OwnedFd) -> bool {
    let add = |path: &str, mask: u32| {
        let path = CString::new(path).unwrap();
        unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), mask) >= 0 }
    };
    add("/run", libc::IN_CREATE | libc::IN_MOVED_TO);
    let changed = libc::IN_CLOSE_WRITE
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_ATTRIB;
    add(config::RUN_DIR, changed)
}

fn drain(fd: &OwnedFd) {
    let mut buf = [0u8; 4096];
    while unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

pub fn run(name: &str, path: &str, keyboard: Option<&str>) -> Result<(), String> {
    // The watch comes before the first load, so that no override is written unseen.
    let inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if inotify < 0 {
        return Err(format!("inotify_init1: {}", errno()));
    }
    let inotify = unsafe { OwnedFd::from_raw_fd(inotify) };
    if !watch(&inotify) {
        eprintln!("cannot watch {} yet: {}", config::RUN_DIR, errno());
    }
    let mut current = config::resolve(name)?;
    if let Some(why) = &current.ignored {
        eprintln!("temporary changes ignored: {why}");
    }
    let mut live = Live::from(&current.settings);
    // As they are at the start, also after a reload: the clone's keys are made for them.
    let bindings = current.base.keys.clone();
    let wheels = bindings.values().any(|binding| binding.mode().is_some());

    // RawDevice and not Device, which resyncs after SYN_DROPPED by itself and hides it:
    // the clone's keys could not be set right then.
    let dev = RawDevice::open(path).map_err(|e| format!("{path}: {e}"))?;
    if !is_relative_pointer(&dev) {
        eprintln!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
    }
    // By node. A keyboard that is not there, or is not this device's, is no error: it
    // may be plugged later, or belong to another device of the model.
    let mut devs = vec![dev];
    if let Some(path) = keyboard {
        match keyboard_of(&devs[POINTER], path) {
            Ok(dev) => devs.push(dev),
            Err(why) => eprintln!("{why}, serving the pointer alone"),
        }
    }
    for dev in &devs {
        set_up(dev)?;
    }
    // The nodes, and after them the watch.
    let mut fds: Vec<libc::pollfd> = devs.iter().map(|dev| pollin(dev.as_raw_fd())).collect();
    fds.push(pollin(inotify.as_raw_fd()));
    // An error of a node: ENODEV is how the unplugging of the device shows.
    let gone = |what: &str, e: io::Error| match e.raw_os_error() {
        Some(libc::ENODEV) => {
            eprintln!("device is gone, exiting");
            Ok(())
        }
        _ => Err(format!("{what}: {e}")),
    };
    // The keyboard may go while the pointer stays, and that is an error: the instance is
    // then started again, and serves the pointer alone. When the whole device is
    // unplugged, the unit ends with the pointer's node, whatever this returns.
    let lost = |node: usize, what: &str, e: io::Error| match e.raw_os_error() {
        Some(libc::ENODEV) if node == KEYBOARD => Err("the keyboard is gone".to_string()),
        _ => gone(what, e),
    };
    // Until the grab, others read the events from the nodes themselves. The clones come
    // after it, so that a start that cannot grab shows no device.
    let mut waiting = false;
    loop {
        match grab_if_idle(&mut devs) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                // The nodes are grabbed in their order, so the first that is not grabbed is
                // the one that could not be.
                let failed = devs.iter().position(|dev| !dev.is_grabbed());
                let paths = [path, keyboard.unwrap_or_default()];
                return gone(&format!("grab {}", paths[failed.unwrap_or(POINTER)]), e);
            }
        }
        if !waiting {
            eprintln!("a key of the device is down, waiting for its release before grabbing");
        }
        waiting = true;
        unsafe { libc::poll(fds.as_mut_ptr(), devs.len() as libc::nfds_t, -1) };
        for dev in &mut devs {
            if let Err(e) = dev.fetch_events().map(|events| events.count())
                && e.kind() != io::ErrorKind::WouldBlock
            {
                return gone("read", e);
            }
        }
    }
    let own = devs[POINTER].supported_keys().into_iter().flatten();
    let mut pointer_keys: AttributeSet<KeyCode> = own.collect();
    for key in bindings.values().filter_map(Binding::output) {
        pointer_keys.insert(key);
    }
    let clone = clone_of(
        &devs[POINTER],
        &format!("agogica {name}"),
        &pointer_keys,
        wheels,
    );
    let mut clones = vec![clone.map_err(|e| format!("uinput: {e}"))?];
    if let (Some(dev), Some(path)) = (devs.get(KEYBOARD), keyboard) {
        let clone = keyboard_clone_of(dev, &format!("agogica {name} keyboard"));
        clones.push(clone.map_err(|e| format!("uinput: {e}"))?);
        eprintln!("grabbed {path}, serving as \"agogica {name} keyboard\"");
    }
    let has = |axis| {
        let axes = devs[POINTER].supported_relative_axes();
        axes.is_some_and(|axes| axes.contains(axis))
    };
    let lacking = WHEELS.iter().filter(|(_, high)| wheels && !has(*high));
    let add_hi_res = lacking.map(|(low, high)| (low.0, high.0)).collect();
    eprintln!(
        "grabbed {path}, serving as \"agogica {name}\" with the {}",
        current.state()
    );

    let mut core = Core {
        keys: Keys::new(bindings),
        add_hi_res,
        ..Core::default()
    };
    loop {
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            let e = errno();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {e}"));
        }
        if fds[devs.len()].revents != 0 {
            drain(&inotify);
            watch(&inotify);
            match config::resolve(name) {
                Ok(next) => {
                    if next.ignored != current.ignored
                        && let Some(why) = &next.ignored
                    {
                        eprintln!("temporary changes ignored: {why}");
                    }
                    if (&next.settings, next.state()) != (&current.settings, current.state()) {
                        eprintln!("settings reloaded: {}", next.state());
                    }
                    live = Live::from(&next.settings);
                    current = next;
                }
                Err(e) => eprintln!("keeping current settings: {e}"),
            }
        }
        // The keyboard first: a key counts before the motion that was read with it, as it
        // does before the motion of its own frame.
        for node in (0..devs.len()).rev() {
            let revents = fds[node].revents;
            if revents & libc::POLLIN != 0 {
                let events: Vec<InputEvent> = match devs[node].fetch_events() {
                    Ok(events) => events.collect(),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(e) => return lost(node, "read", e),
                };
                let frames = match core.feed(node, &live, events, || key_state(&devs)) {
                    Ok(frames) => frames,
                    // Of either node: with a keyboard, it is taken as the keyboard's.
                    Err(e) => return lost(devs.len() - 1, "key state", e),
                };
                for frame in frames {
                    // A clone gets its SYN_REPORT only with something before it.
                    for (clone, events) in clones.iter_mut().zip(route(frame, &pointer_keys)) {
                        if !events.is_empty() {
                            clone
                                .emit(&events)
                                .map_err(|e| format!("uinput write: {e}"))?;
                        }
                    }
                }
            } else if revents != 0 {
                return lost(node, "poll", io::Error::from_raw_os_error(libc::ENODEV));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // written without being run, 2026-12-28; remove this line once it has passed
    use super::*;
    use crate::curve::PointerConfig;
    use crate::keys::Bindings;
    use evdev::MiscCode;

    const SYN: (EventType, u16) = (
        EventType::SYNCHRONIZATION,
        SynchronizationCode::SYN_REPORT.0,
    );
    const DROPPED: (EventType, u16) = (
        EventType::SYNCHRONIZATION,
        SynchronizationCode::SYN_DROPPED.0,
    );
    const LEFT: (EventType, u16) = (EventType::KEY, KeyCode::BTN_LEFT.0);
    const RIGHT: (EventType, u16) = (EventType::KEY, KeyCode::BTN_RIGHT.0);
    const MIDDLE: (EventType, u16) = (EventType::KEY, KeyCode::BTN_MIDDLE.0);
    const HOME: (EventType, u16) = (EventType::KEY, KeyCode::KEY_HOME.0);
    const A: (EventType, u16) = (EventType::KEY, KeyCode::KEY_A.0);
    const F1: (EventType, u16) = (EventType::KEY, KeyCode::KEY_F1.0);
    const SCAN: (EventType, u16) = (EventType::MISC, MiscCode::MSC_SCAN.0);
    const X: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_X.0);
    const Y: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_Y.0);
    const WHEEL: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_WHEEL.0);
    const WHEEL_HI: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_WHEEL_HI_RES.0);

    type Event = ((EventType, u16), i32);

    fn plain(ev: &InputEvent) -> Event {
        ((ev.event_type(), ev.code()), ev.value())
    }

    /// Feeds one read of the pointer's node, as `feed_node` does.
    fn feed(core: &mut Core, read: &[Event], held: &[KeyCode]) -> Vec<Vec<Event>> {
        feed_node(core, POINTER, read, held)
    }

    /// Feeds one read of a node to a core that doubles the motion of the pointer, with
    /// `held` as the keys of the nodes, and gives the frames it returns.
    fn feed_node(
        core: &mut Core,
        node: usize,
        read: &[Event],
        held: &[KeyCode],
    ) -> Vec<Vec<Event>> {
        let double = Live::from(&DeviceConfig {
            pointer: PointerConfig {
                sens: 2.0,
                ..PointerConfig::FLAT
            },
            ..DeviceConfig::DEFAULT
        });
        // With a time, as the kernel's events have.
        let events = read
            .iter()
            .map(|&((ty, code), value)| InputEvent::new_now(ty.0, code, value));
        let frames = core
            .feed(node, &double, events, || Ok(held.iter().collect()))
            .unwrap();
        let timeless = |ev: &InputEvent| {
            assert_eq!(
                *ev,
                InputEvent::new(ev.event_type().0, ev.code(), ev.value()),
                "carries a time"
            );
            plain(ev)
        };
        frames
            .iter()
            .map(|frame| frame.iter().map(&timeless).collect())
            .collect()
    }

    #[test]
    fn a_frame_passes_with_its_motion_curved_and_no_times() {
        let mut core = Core::default();
        let frames = feed(
            &mut core,
            &[(X, 3), (LEFT, 1), (WHEEL, -1), (SYN, 0), (SYN, 0), (X, -1)],
            &[],
        );
        assert_eq!(frames, [[(LEFT, 1), (WHEEL, -1), (X, 6)]]);
        // What a read ends in the middle of goes on in the next.
        assert_eq!(feed(&mut core, &[(X, -1), (SYN, 0)], &[]), [[(X, -4)]]);
    }

    #[test]
    fn after_a_drop_the_clone_holds_the_keys_the_device_holds() {
        // Released while events were lost, and what was already read is older than that.
        let mut core = Core::default();
        let read = [
            (LEFT, 1),
            (SYN, 0),
            (X, 1),
            (DROPPED, 0),
            (LEFT, 0),
            (SYN, 0),
            (LEFT, 1),
            (SYN, 0),
        ];
        assert_eq!(feed(&mut core, &read, &[]), [[(LEFT, 1)], [(LEFT, 0)]]);
        // The other way round, with a second key that did not change.
        let mut core = Core::default();
        feed(&mut core, &[(RIGHT, 1), (SYN, 0)], &[]);
        let read = [(DROPPED, 0), (LEFT, 1), (SYN, 0), (LEFT, 0), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT]),
            [[(LEFT, 1)]]
        );
        assert!(
            feed(
                &mut core,
                &[(DROPPED, 0)],
                &[KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT]
            )
            .is_empty()
        );
        assert_eq!(
            feed(&mut core, &[(DROPPED, 0)], &[]),
            [[(LEFT, 0), (RIGHT, 0)]]
        );
    }

    #[test]
    fn after_a_drop_the_next_keys_count_and_the_cut_frame_does_not() {
        let mut core = Core::default();
        feed(&mut core, &[(DROPPED, 0)], &[]);
        assert_eq!(
            feed(
                &mut core,
                &[(X, 5), (LEFT, 1), (SYN, 0), (X, 5), (SYN, 0)],
                &[]
            ),
            [[(LEFT, 1)], [(X, 10)]]
        );
        assert_eq!(feed(&mut core, &[(DROPPED, 0)], &[]), [[(LEFT, 0)]]);
        // A read that ends with its frame leaves the next frame whole.
        assert!(feed(&mut core, &[(DROPPED, 0), (X, 9), (SYN, 0)], &[]).is_empty());
        assert_eq!(feed(&mut core, &[(X, 5), (SYN, 0)], &[]), [[(X, 10)]]);
    }

    /// RIGHT sends HOME, and MIDDLE scrolls while it is held and taps itself.
    fn bound() -> Core {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: Some(KeyCode::BTN_MIDDLE),
            tap_ms: Binding::TAP_MS,
        };
        Core {
            keys: Keys::new(Bindings::from([
                (KeyCode::BTN_RIGHT, Binding::Key(KeyCode::KEY_HOME)),
                (KeyCode::BTN_MIDDLE, hold),
            ])),
            ..Core::default()
        }
    }

    #[test]
    fn a_bound_key_comes_out_as_the_key_it_is_bound_to() {
        let mut core = bound();
        let read = [
            (RIGHT, 1),
            (LEFT, 1),
            (X, 2),
            (SYN, 0),
            (RIGHT, 0),
            (SYN, 0),
        ];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [vec![(HOME, 1), (LEFT, 1), (X, 4)], vec![(HOME, 0)]]
        );
    }

    #[test]
    fn a_held_mode_takes_the_calibrated_motion_from_the_pointer() {
        let mut core = bound();
        // The key counts before the motion of its frame. 30 counts are two notches.
        let read = [
            (X, 3),
            (Y, 30),
            (MIDDLE, 1),
            (SYN, 0),
            (MIDDLE, 0),
            (SYN, 0),
        ];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [[(WHEEL_HI, -240), (WHEEL, -2)]]
        );
        assert_eq!(feed(&mut core, &[(Y, 30), (SYN, 0)], &[]), [[(Y, 60)]]);
        // What was left of the motion is gone when the mode is entered again.
        let read = [(MIDDLE, 1), (Y, 1), (SYN, 0), (MIDDLE, 0), (Y, 1), (SYN, 0)];
        feed(&mut core, &read, &[]);
        let read = [(MIDDLE, 1), (Y, 14), (SYN, 0), (Y, 1), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [vec![(WHEEL_HI, -112)], vec![(WHEEL_HI, -8), (WHEEL, -1)]]
        );
    }

    #[test]
    fn a_tap_is_pressed_in_one_frame_and_released_in_the_next() {
        let mut core = bound();
        let read = [(MIDDLE, 1), (SYN, 0), (MIDDLE, 0), (LEFT, 1), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [vec![(MIDDLE, 1), (LEFT, 1)], vec![(MIDDLE, 0)]]
        );
        // Less than a notch of motion still taps, and scrolls.
        let read = [(MIDDLE, 1), (Y, 7), (SYN, 0), (MIDDLE, 0), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [[(WHEEL_HI, -56)], [(MIDDLE, 1)], [(MIDDLE, 0)]]
        );
    }

    #[test]
    fn a_wheel_whose_high_resolution_only_the_clone_has_gets_it_added() {
        let mut core = Core {
            add_hi_res: vec![(WHEEL.1, WHEEL_HI.1)],
            ..Core::default()
        };
        let read = [(WHEEL, -2), (X, 1), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [[(WHEEL, -2), (WHEEL_HI, -240), (X, 2)]]
        );
        // A device that has the axis sends the event itself.
        let read = [(WHEEL, 1), (WHEEL_HI, 120), (SYN, 0)];
        assert_eq!(
            feed(&mut Core::default(), &read, &[]),
            [[(WHEEL, 1), (WHEEL_HI, 120)]]
        );
    }

    #[test]
    fn what_is_left_of_the_motion_stays_while_the_mode_in_force_does() {
        let hold = |mode| Binding::Hold {
            mode,
            tap: None,
            tap_ms: Binding::TAP_MS,
        };
        let mut core = Core {
            keys: Keys::new(Bindings::from([
                (KeyCode::BTN_LEFT, hold(Mode::ScrollX)),
                (KeyCode::BTN_RIGHT, hold(Mode::ScrollY)),
                (KeyCode::BTN_MIDDLE, Binding::Toggle(Mode::ScrollY)),
            ])),
            ..Core::default()
        };
        // 14 counts and 1 make a notch.
        let a_notch = [vec![(WHEEL_HI, -112)], vec![(WHEEL_HI, -8), (WHEEL, -1)]];
        // LEFT is let go under RIGHT, which was pressed after it and stays in force.
        let read = [
            (LEFT, 1),
            (SYN, 0),
            (RIGHT, 1),
            (Y, 14),
            (SYN, 0),
            (LEFT, 0),
            (Y, 1),
            (SYN, 0),
        ];
        assert_eq!(feed(&mut core, &read, &[]), a_notch);
        // RIGHT is let go over a toggled mode that is the same as its own.
        let read = [(MIDDLE, 1), (Y, 14), (SYN, 0), (RIGHT, 0), (Y, 1), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]), a_notch);
    }

    #[test]
    fn after_a_drop_the_keys_that_changed_go_through_the_bindings() {
        let mut core = bound();
        // The read ends with its frame, so that the next frame is whole.
        let held = [KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE];
        assert_eq!(
            feed(&mut core, &[(DROPPED, 0), (SYN, 0)], &held),
            [[(HOME, 1)]]
        );
        // The press of MIDDLE was lost, and it holds the mode from there.
        assert_eq!(
            feed(&mut core, &[(Y, 15), (SYN, 0)], &held),
            [[(WHEEL_HI, -120), (WHEEL, -1)]]
        );
    }

    #[test]
    fn a_frame_of_the_keyboard_leaves_that_of_the_pointer_in_progress() {
        let mut core = Core::default();
        assert!(feed(&mut core, &[(X, 3)], &[]).is_empty());
        // Of the keyboard's events, only the keys go on.
        let read = [(SCAN, 4), (A, 1), (SYN, 0)];
        assert_eq!(feed_node(&mut core, KEYBOARD, &read, &[]), [[(A, 1)]]);
        assert_eq!(feed(&mut core, &[(SYN, 0)], &[]), [[(X, 6)]]);
    }

    #[test]
    fn a_key_of_the_keyboard_holds_a_mode_for_the_motion_of_the_pointer() {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: None,
            tap_ms: Binding::TAP_MS,
        };
        let mut core = Core {
            keys: Keys::new(Bindings::from([(KeyCode::KEY_F1, hold)])),
            ..Core::default()
        };
        assert!(feed_node(&mut core, KEYBOARD, &[(F1, 1), (SYN, 0)], &[]).is_empty());
        assert_eq!(
            feed(&mut core, &[(Y, 15), (SYN, 0)], &[]),
            [[(WHEEL_HI, -120), (WHEEL, -1)]]
        );
        // The keyboard repeats the key while it is held, which sends nothing either.
        let read = [(F1, 2), (SYN, 0), (F1, 0), (SYN, 0)];
        assert!(feed_node(&mut core, KEYBOARD, &read, &[]).is_empty());
        assert_eq!(feed(&mut core, &[(Y, 15), (SYN, 0)], &[]), [[(Y, 30)]]);
    }

    #[test]
    fn after_a_drop_on_one_node_the_keys_of_the_other_are_as_it_holds_them() {
        let mut core = Core::default();
        feed_node(&mut core, KEYBOARD, &[(A, 1), (SYN, 0)], &[]);
        feed(&mut core, &[(LEFT, 1), (SYN, 0)], &[]);
        // The state is that of both nodes: A is down on the keyboard, and stays.
        assert_eq!(
            feed(&mut core, &[(DROPPED, 0), (SYN, 0)], &[KeyCode::KEY_A]),
            [[(LEFT, 0)]]
        );
        // A key in the keyboard's frame in progress is older than the state.
        feed_node(&mut core, KEYBOARD, &[(F1, 1)], &[]);
        assert!(feed(&mut core, &[(DROPPED, 0), (SYN, 0)], &[KeyCode::KEY_A]).is_empty());
        assert!(feed_node(&mut core, KEYBOARD, &[(SYN, 0)], &[]).is_empty());
        // A drop on the keyboard takes the state of both as well.
        assert_eq!(
            feed_node(&mut core, KEYBOARD, &[(DROPPED, 0)], &[KeyCode::BTN_LEFT]),
            [[(A, 0), (LEFT, 1)]]
        );
    }

    #[test]
    fn a_key_goes_to_the_clone_of_the_pointer_when_that_has_it() {
        let pointer_keys: AttributeSet<KeyCode> =
            [KeyCode::BTN_LEFT, KeyCode::KEY_HOME].iter().collect();
        let frame = [(A, 1), (X, 2), (HOME, 1), (LEFT, 0), (F1, 2)]
            .map(|((ty, code), value)| InputEvent::new(ty.0, code, value));
        let [pointer, keyboard] = route(frame.to_vec(), &pointer_keys);
        assert_eq!(
            pointer.iter().map(plain).collect::<Vec<_>>(),
            [(X, 2), (HOME, 1), (LEFT, 0)]
        );
        assert_eq!(
            keyboard.iter().map(plain).collect::<Vec<_>>(),
            [(A, 1), (F1, 2)]
        );
        // A clone that gets nothing of a frame is given nothing to write.
        let [pointer, keyboard] = route(frame[..1].to_vec(), &pointer_keys);
        assert!(pointer.is_empty() && keyboard.len() == 1);
    }

    #[test]
    fn nodes_are_of_one_device_by_their_ids_their_serial_and_their_port() {
        let usb = |product, phys| Origin {
            ids: [0x03, 0x1234, product],
            phys,
            uniq: "",
        };
        let mouse = usb(0x5678, "usb-0000:c0:00.0-1.2/input0");
        assert!(same_device(
            &mouse,
            &usb(0x5678, "usb-0000:c0:00.0-1.2/input1")
        ));
        // The same model at another port, and another model at this one.
        assert!(!same_device(
            &mouse,
            &usb(0x5678, "usb-0000:c0:00.0-1.3/input1")
        ));
        assert!(!same_device(
            &mouse,
            &usb(0x5679, "usb-0000:c0:00.0-1.2/input1")
        ));
        // The clones have the ids of their devices, and no phys.
        assert!(!same_device(&mouse, &usb(0x5678, "")));
        assert!(!same_device(&usb(0x5678, ""), &usb(0x5678, "")));
        // Over Bluetooth, phys is the address of the host and uniq that of the device.
        let bluetooth = |uniq| Origin {
            ids: [0x05, 0x1234, 0x5678],
            phys: "aa:bb:cc:dd:ee:ff",
            uniq,
        };
        let trackball = bluetooth("11:22:33:44:55:66");
        assert!(same_device(&trackball, &bluetooth("11:22:33:44:55:66")));
        assert!(!same_device(&trackball, &bluetooth("11:22:33:44:55:67")));
        assert!(!same_device(&trackball, &usb(0x5678, "aa:bb:cc:dd:ee:ff")));
    }
}
