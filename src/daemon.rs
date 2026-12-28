//! The daemon of one device: it opens and grabs the nodes, makes the clones, reads the
//! events and the settings as they change, and writes what `core` makes of them.

use crate::core::{Caps, Core, KEYBOARD, Live, POINTER, pointer_clone, route};
use crate::overrides;
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode, PropType, RelativeAxisCode};
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

const EVIOCSCLOCKID: libc::Ioctl = 0x4004_45a0;
/// The settings are read again this long after a change of them was seen, so that the
/// changes that come in that time are read as one, also those of a program that writes
/// them without end.
const RELOAD_INTERVAL: Duration = Duration::from_millis(100);

/// A line for the journal. Not `eprintln!`, which panics when stderr cannot be written:
/// the device would be gone for a line that nobody reads.
macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stderr(), $($arg)*);
    }};
}

fn is_relative_pointer(dev: &RawDevice) -> bool {
    let rel_xy = dev.supported_relative_axes().is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    rel_xy && !dev.supported_events().contains(EventType::ABSOLUTE)
}

/// Opens a node so that its reads return at once, and for reading only: the grab and the
/// other requests of evdev ask for no write access, and nothing is written to a node.
fn open(path: &str) -> io::Result<RawDevice> {
    let node = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    RawDevice::from_fd(node.into())
}

/// Makes the events of a node carry the monotonic clock: the times are only used for
/// intervals, which it measures even when the wall clock is set, and those of two nodes
/// are compared.
fn set_clock(dev: &RawDevice) -> io::Result<()> {
    let clock: libc::c_int = libc::CLOCK_MONOTONIC;
    // evdev keeps its own wrapper of this request to itself.
    if unsafe { libc::ioctl(dev.as_raw_fd(), EVIOCSCLOCKID, &clock as *const libc::c_int) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The keys and the relative axes of a node.
fn caps_of(dev: &RawDevice) -> Caps {
    Caps {
        keys: dev.supported_keys().into_iter().flatten().collect(),
        axes: dev
            .supported_relative_axes()
            .into_iter()
            .flatten()
            .collect(),
    }
}

/// The clone of the pointer: the keys and the axes are those of `has`, and the rest is as
/// the device has it.
fn clone_of(dev: &RawDevice, name: &str, has: &Caps) -> io::Result<VirtualDevice> {
    let mut b = VirtualDevice::builder()?
        .name(name)
        .input_id(dev.input_id());
    if has.keys.iter().next().is_some() {
        b = b.with_keys(&has.keys)?;
    }
    b = b.with_relative_axes(&has.axes)?;
    if let Some(m) = dev.misc_properties() {
        b = b.with_msc(m)?;
    }
    let props: AttributeSet<PropType> = dev.properties().iter().collect();
    b.with_properties(&props)?.build()
}

/// The clone of the keyboard has the keys of its node and nothing else: a lock key lights
/// no LED.
fn keyboard_clone_of(dev: &RawDevice, name: &str, node: &Caps) -> io::Result<VirtualDevice> {
    let b = VirtualDevice::builder()?.name(name);
    b.input_id(dev.input_id()).with_keys(&node.keys)?.build()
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

/// Waits until one of `fds` has something to read or has failed, or for `timeout_ms`, and
/// gives what each of them has. What `PollFlags` cannot name counts as a failure.
fn wait<'fd>(
    fds: impl Iterator<Item = BorrowedFd<'fd>>,
    timeout_ms: Option<u16>,
) -> io::Result<Vec<PollFlags>> {
    let mut fds: Vec<PollFd> = fds.map(|fd| PollFd::new(fd, PollFlags::POLLIN)).collect();
    poll(&mut fds, timeout_ms)?;
    let has = |fd: &PollFd| fd.revents().unwrap_or(PollFlags::POLLERR);
    Ok(fds.iter().map(has).collect())
}

/// Watches for /run/agogica to appear, as it does again after it was removed, and then
/// for overrides in it, which fails while the directory is not there.
fn watch(inotify: &Inotify) -> io::Result<()> {
    let appeared = AddWatchFlags::IN_CREATE | AddWatchFlags::IN_MOVED_TO;
    let _ = inotify.add_watch("/run", appeared);
    let changed = AddWatchFlags::IN_CLOSE_WRITE
        | AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_MOVED_FROM
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_ATTRIB;
    inotify.add_watch(overrides::RUN_DIR, changed)?;
    Ok(())
}

pub fn run(name: &str, path: &str, keyboard: Option<&str>) -> Result<(), String> {
    // The watch comes before the first load, so that no override is written unseen.
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
        .map_err(|e| format!("inotify_init1: {}", io::Error::from(e)))?;
    if let Err(e) = watch(&inotify) {
        log!("cannot watch {} yet: {e}", overrides::RUN_DIR);
    }
    let mut current = overrides::resolve(name)?;
    if let Some(why) = &current.ignored {
        log!("temporary changes ignored: {why}");
    }
    let mut live = Live::from(&current.settings);
    // As they are at the start, also after a reload: the clone's keys are made for them.
    let bindings = current.base.keys.clone();

    // By node. RawDevice and not Device, which resyncs after SYN_DROPPED by itself and
    // hides it: the clone's keys could not be set right then.
    let paths: Vec<&str> = std::iter::once(path).chain(keyboard).collect();
    let mut devs = Vec::new();
    for path in &paths {
        devs.push(open(path).map_err(|e| format!("{path}: {e}"))?);
    }
    if !is_relative_pointer(&devs[POINTER]) {
        log!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
    }
    for dev in &devs {
        set_clock(dev).map_err(|e| format!("EVIOCSCLOCKID: {e}"))?;
    }
    // An error of a node: ENODEV is how the unplugging of the device shows.
    let gone = |what: &str, e: io::Error| match e.raw_os_error() {
        Some(libc::ENODEV) => {
            log!("device is gone, exiting");
            Ok(())
        }
        _ => Err(format!("{what}: {e}")),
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
                return gone(&format!("grab {}", paths[failed.unwrap_or(POINTER)]), e);
            }
        }
        if !waiting {
            log!("a key is held down; waiting for its release before grabbing the device");
        }
        waiting = true;
        let _ = wait(devs.iter().map(|dev| dev.as_fd()), None);
        for dev in &mut devs {
            if let Err(e) = dev.fetch_events().map(|events| events.count())
                && e.kind() != io::ErrorKind::WouldBlock
            {
                return gone("read", e);
            }
        }
    }
    let nodes: Vec<Caps> = devs.iter().map(caps_of).collect();
    let grabbed = |key: KeyCode| nodes.iter().any(|node| node.keys.contains(key));
    let dead = bindings.keys().filter(|key| !grabbed(**key));
    let dead: Vec<String> = dead.map(|key| format!("{key:?}")).collect();
    if !dead.is_empty() {
        log!(
            "no grabbed node has {}, so what is bound to it can never fire; a key on the device's keyboard node needs that node grabbed too (--keyboard; grabKeyboard in NixOS)",
            dead.join(", ")
        );
    }
    let has = pointer_clone(&bindings, &nodes[POINTER]);
    let mut core = Core::new(bindings, &nodes[POINTER], &has);
    let clone = clone_of(&devs[POINTER], &format!("agogica {name}"), &has);
    let mut clones = vec![clone.map_err(|e| format!("uinput: {e}"))?];
    if let (Some(dev), Some(path)) = (devs.get(KEYBOARD), keyboard) {
        let clone = keyboard_clone_of(dev, &format!("agogica {name} keyboard"), &nodes[KEYBOARD]);
        clones.push(clone.map_err(|e| format!("uinput: {e}"))?);
        log!("grabbed {path}, serving as \"agogica {name} keyboard\"");
    }
    log!(
        "grabbed {path}, serving as \"agogica {name}\" with the {}",
        current.state()
    );

    // When the settings are read again, once a change of them was seen.
    let mut reload_at: Option<Instant> = None;
    // Said once: a fault that every frame meets would fill the journal.
    let mut healed = false;
    loop {
        // Rounded up, so that the time has come when the poll returns for it.
        let until = |at: Instant| at.saturating_duration_since(Instant::now());
        let timeout_ms = reload_at.map(|at| until(at).as_millis() as u16 + 1);
        // The nodes, and after them the watch. They are named anew for every wait, as the
        // nodes cannot be read while they are lent to it.
        let fds = devs.iter().map(|dev| dev.as_fd()).chain([inotify.as_fd()]);
        let ready = match wait(fds, timeout_ms) {
            Ok(ready) => ready,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("poll: {e}")),
        };
        if !ready[devs.len()].is_empty() {
            while inotify.read_events().is_ok_and(|events| !events.is_empty()) {}
            let _ = watch(&inotify);
            reload_at.get_or_insert(Instant::now() + RELOAD_INTERVAL);
        }
        if reload_at.is_some_and(|at| at <= Instant::now()) {
            reload_at = None;
            match overrides::resolve(name) {
                Ok(next) => {
                    if next.ignored != current.ignored
                        && let Some(why) = &next.ignored
                    {
                        log!("temporary changes ignored: {why}");
                    }
                    if (&next.settings, next.state()) != (&current.settings, current.state()) {
                        log!("settings reloaded: {}", next.state());
                    }
                    core.reload(&mut live, &next.settings);
                    current = next;
                }
                Err(e) => log!("keeping the current settings: {e}"),
            }
        }
        // Both nodes are read before an event of either counts, as the events count in the
        // order of their times, and each until it has no more: a read gives 32 events at
        // most, and what it left behind may be older than what the other node gave. The
        // kernel has no more at the end of a frame, and `Core::feed` takes whole frames.
        let mut reads: [Vec<InputEvent>; 2] = Default::default();
        for (node, dev) in devs.iter_mut().enumerate() {
            if ready[node].contains(PollFlags::POLLIN) {
                loop {
                    match dev.fetch_events() {
                        Ok(events) => reads[node].extend(events),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return gone("read", e),
                    }
                }
            } else if !ready[node].is_empty() {
                return gone("poll", io::Error::from_raw_os_error(libc::ENODEV));
            }
        }
        let frames = match core.feed(&live, reads, || key_state(&devs)) {
            Ok(frames) => frames,
            Err(e) => return gone("key state", e),
        };
        if let Some(what) = core.take_healed()
            && !healed
        {
            healed = true;
            log!(
                "{what} was not a number and starts afresh: this is a bug in agogica, please report it (said once)"
            );
        }
        for frame in frames {
            // A clone gets its SYN_REPORT only with something before it.
            for (clone, events) in clones.iter_mut().zip(route(frame, &has.keys)) {
                if !events.is_empty() {
                    clone
                        .emit(&events)
                        .map_err(|e| format!("uinput write: {e}"))?;
                }
            }
        }
    }
}
