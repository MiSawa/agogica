//! The daemon of one device: it opens and grabs the nodes, makes the clones, reads the
//! events and the settings as they change, and writes what `core` makes of them.

use crate::core::{Caps, Core, KEYBOARD, Live, POINTER, pointer_clone, route};
use crate::overrides;
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode, PropType, RelativeAxisCode};
use std::ffi::CString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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

fn errno() -> io::Error {
    io::Error::last_os_error()
}

fn is_relative_pointer(dev: &RawDevice) -> bool {
    let rel_xy = dev.supported_relative_axes().is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    rel_xy && !dev.supported_events().contains(EventType::ABSOLUTE)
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
    add(overrides::RUN_DIR, changed)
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
        log!("cannot watch {} yet: {}", overrides::RUN_DIR, errno());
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
        devs.push(RawDevice::open(path).map_err(|e| format!("{path}: {e}"))?);
    }
    if !is_relative_pointer(&devs[POINTER]) {
        log!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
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
        unsafe { libc::poll(fds.as_mut_ptr(), devs.len() as libc::nfds_t, -1) };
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
        let timeout = reload_at.map_or(-1, |at| {
            at.saturating_duration_since(Instant::now()).as_millis() as libc::c_int + 1
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
            let e = errno();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {e}"));
        }
        if fds[devs.len()].revents != 0 {
            drain(&inotify);
            watch(&inotify);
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
            let revents = fds[node].revents;
            if revents & libc::POLLIN != 0 {
                loop {
                    match dev.fetch_events() {
                        Ok(events) => reads[node].extend(events),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return gone("read", e),
                    }
                }
            } else if revents != 0 {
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
