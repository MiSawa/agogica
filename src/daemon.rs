//! The daemon of one device: it opens and grabs the nodes, makes the clones, reads the
//! events and the settings as they change, and writes what `core` makes of them.

use crate::core::{Caps, Core, pointer_clone, route};
use crate::overrides::{self, Resolved};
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
/// A node gives no more events than this in one round, so that one that refills as fast
/// as it is read cannot keep the round from ending and its events from being fed. It is
/// more than a node's kernel queue holds: the rest is read next round, and an unfinished
/// frame waits in `Core`.
const MAX_ROUND_EVENTS: usize = 1024;

/// A line for the journal. Not `eprintln!`, which panics when stderr cannot be written:
/// the device would be gone for a line that nobody reads.
macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stderr(), $($arg)*);
    }};
}

enum Stop {
    /// The device was unplugged, which is no failure.
    Gone,
    Failed(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Stop {
        Stop::Failed(why)
    }
}

/// Opens a node so that its reads return at once and its events carry the monotonic
/// clock: the times are only used for intervals, which it measures even when the wall
/// clock is set, and those of two nodes are compared. For reading only: the grab and the
/// other requests of evdev ask for no write access, and nothing is written to a node.
fn open(path: &str) -> io::Result<RawDevice> {
    let node = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let clock: libc::c_int = libc::CLOCK_MONOTONIC;
    // SAFETY: the kernel reads one int through the pointer and keeps nothing of it. evdev
    // has this request and does not export it.
    let set = unsafe { libc::ioctl(node.as_raw_fd(), EVIOCSCLOCKID, &raw const clock) };
    if set < 0 {
        return Err(io::Error::last_os_error());
    }
    RawDevice::from_fd(node.into())
}

/// What `fetch` adds until it has no more, which it says by an error that it would
/// block, or until there are `MAX_ROUND_EVENTS`. It knows no node, so that the bound is
/// tested without one.
fn read_round<T>(mut fetch: impl FnMut(&mut Vec<T>) -> io::Result<()>) -> io::Result<Vec<T>> {
    let mut events = Vec::new();
    while events.len() < MAX_ROUND_EVENTS {
        match fetch(&mut events) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    Ok(events)
}

struct Node<'a> {
    path: &'a str,
    /// RawDevice and not Device, which resyncs after SYN_DROPPED by itself and hides it:
    /// the clone's keys could not be set right then.
    dev: RawDevice,
    caps: Caps,
}

impl<'a> Node<'a> {
    fn open(path: &'a str) -> Result<Node<'a>, String> {
        let dev = open(path).map_err(|e| format!("{path}: {e}"))?;
        let caps = Caps {
            keys: dev.supported_keys().into_iter().flatten().collect(),
            axes: dev
                .supported_relative_axes()
                .into_iter()
                .flatten()
                .collect(),
        };
        Ok(Node { path, dev, caps })
    }

    /// An error of the node, named with what was being done. ENODEV is how the unplugging
    /// of the device shows, and EBUSY is another program's grab: the daemon fails on it,
    /// and its service starts it again until the device is free.
    fn stop(&self, what: &str, e: io::Error) -> Stop {
        let path = self.path;
        match e.raw_os_error() {
            Some(libc::ENODEV) => Stop::Gone,
            Some(libc::EBUSY) => Stop::Failed(format!(
                "{path}: another program has grabbed the device; the service tries again until it is free"
            )),
            _ => Stop::Failed(format!("{path}: {what}: {e}")),
        }
    }

    /// Reads without waiting, and no more than `MAX_ROUND_EVENTS`.
    fn read(&mut self) -> Result<Vec<InputEvent>, Stop> {
        let dev = &mut self.dev;
        let read = read_round(|events: &mut Vec<InputEvent>| {
            // One read gives 32 events at most.
            dev.fetch_events().map(|read| events.extend(read))
        });
        read.map_err(|e| self.stop("read", e))
    }
}

fn key_state(nodes: &[Node<'_>]) -> Result<AttributeSet<KeyCode>, Stop> {
    let mut held = AttributeSet::new();
    for node in nodes {
        let keys = node.dev.get_key_state();
        for key in keys.map_err(|e| node.stop("key state", e))?.iter() {
            held.insert(key);
        }
    }
    Ok(held)
}

fn idle(nodes: &[Node<'_>]) -> Result<bool, Stop> {
    Ok(key_state(nodes)?.iter().next().is_none())
}

/// Grabs the nodes once none of their keys is down: whoever read the press from the node
/// would never read the release. The second look is for a press just before the grab; it
/// also drops the key events queued until then, which the others have read. While a key
/// is down, others read the events from the nodes themselves, and those read here are
/// dropped.
fn grab(nodes: &mut [Node<'_>]) -> Result<(), Stop> {
    let mut waiting = false;
    loop {
        if idle(nodes)? {
            for node in nodes.iter_mut() {
                node.dev.grab().map_err(|e| node.stop("grab", e))?;
            }
            if idle(nodes)? {
                return Ok(());
            }
            for node in nodes.iter_mut() {
                node.dev.ungrab().map_err(|e| node.stop("ungrab", e))?;
            }
        }
        if !waiting {
            log!("a key is held down; waiting for its release before grabbing the device");
        }
        waiting = true;
        let _ = wait(nodes.iter().map(|node| node.dev.as_fd()), None);
        for node in nodes.iter_mut() {
            node.read()?;
        }
    }
}

fn is_relative_pointer(dev: &RawDevice) -> bool {
    let rel_xy = dev.supported_relative_axes().is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    rel_xy && !dev.supported_events().contains(EventType::ABSOLUTE)
}

/// The clone of the pointer: it has the keys and the relative axes of `has`, and of the
/// device its ids, its MSC codes and its properties. Nothing else of the device is copied.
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
fn keyboard_clone_of(node: &Node<'_>, name: &str) -> io::Result<VirtualDevice> {
    VirtualDevice::builder()?
        .name(name)
        .input_id(node.dev.input_id())
        .with_keys(&node.caps.keys)?
        .build()
}

/// Waits until one of `fds` has something to read or has failed, or for `timeout_ms`.
/// Which of them it was is not asked: every read returns at once and tells.
fn wait<'fd>(
    fds: impl Iterator<Item = BorrowedFd<'fd>>,
    timeout_ms: Option<u16>,
) -> io::Result<()> {
    let mut fds: Vec<PollFd> = fds.map(|fd| PollFd::new(fd, PollFlags::POLLIN)).collect();
    poll(&mut fds, timeout_ms)?;
    Ok(())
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

/// Settings that cannot be read leave the current ones active.
fn reload(name: &str, current: &mut Resolved, core: &mut Core) {
    match overrides::resolve(name) {
        Ok(next) => {
            if next.ignored != current.ignored
                && let Some(warning) = next.warning(name)
            {
                log!("{warning}");
            }
            if (&next.settings, next.state()) != (&current.settings, current.state()) {
                log!("settings reloaded: {}", next.state());
            }
            core.reload(&next.settings);
            *current = next;
        }
        Err(e) => log!("keeping the current settings: {e}"),
    }
}

fn serve(name: &str, path: &str, keyboard: Option<&str>) -> Result<(), Stop> {
    // The watch comes before the first load, so that no override is written unseen.
    let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
        .map_err(|e| format!("inotify_init1: {}", io::Error::from(e)))?;
    if let Err(e) = watch(&inotify) {
        log!("cannot watch {} yet: {e}", overrides::RUN_DIR);
    }
    let mut current = overrides::resolve(name)?;
    if let Some(warning) = current.warning(name) {
        log!("{warning}");
    }

    // In the order that `Core::feed` and `route` have: the pointer's, then the keyboard's.
    let mut nodes = vec![Node::open(path)?];
    if let Some(path) = keyboard {
        nodes.push(Node::open(path)?);
    }
    if !is_relative_pointer(&nodes[0].dev) {
        log!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
    }
    // The clones come after the grab, so that a start that cannot grab shows no device.
    grab(&mut nodes)?;
    let bindings = &current.settings.keys;
    let grabbed = |key: KeyCode| nodes.iter().any(|node| node.caps.keys.contains(key));
    let dead = bindings.keys().filter(|key| !grabbed(**key));
    let dead: Vec<String> = dead.map(|key| format!("{key:?}")).collect();
    if !dead.is_empty() {
        log!(
            "no grabbed node has {}, so what is bound to it can never fire; a key on the device's keyboard node needs that node grabbed too (--keyboard; grabKeyboard in NixOS)",
            dead.join(", ")
        );
    }
    let pointer = &nodes[0];
    let has = pointer_clone(bindings, &pointer.caps);
    let mut core = Core::new(&current.settings, &pointer.caps, &has);
    let uinput = |e: io::Error| format!("uinput: {e}");
    let clone = clone_of(&pointer.dev, &format!("agogica {name}"), &has);
    let mut clones = vec![clone.map_err(uinput)?];
    if let Some(node) = nodes.get(1) {
        let name = format!("agogica {name} keyboard");
        clones.push(keyboard_clone_of(node, &name).map_err(uinput)?);
        log!("grabbed {}, serving as \"{name}\"", node.path);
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
        let fds = nodes.iter().map(|node| node.dev.as_fd());
        if let Err(e) = wait(fds.chain([inotify.as_fd()]), timeout_ms)
            && e.kind() != io::ErrorKind::Interrupted
        {
            return Err(format!("poll: {e}").into());
        }
        if inotify.read_events().is_ok() {
            let _ = watch(&inotify);
            reload_at.get_or_insert(Instant::now() + RELOAD_INTERVAL);
        }
        if reload_at.is_some_and(|at| at <= Instant::now()) {
            reload_at = None;
            reload(name, &mut current, &mut core);
        }
        // Every node is read before an event of any counts, as the events count in the
        // order of their times, and what one read left behind may be older than what the
        // other node gave.
        let mut reads: [Vec<InputEvent>; 2] = Default::default();
        for (read, node) in reads.iter_mut().zip(&mut nodes) {
            *read = node.read()?;
        }
        let frames = core.feed(reads, || key_state(&nodes))?;
        if let Some(what) = core.take_healed()
            && !healed
        {
            healed = true;
            log!(
                "{what} became NaN or infinite and was reset: this is a bug in agogica, please report it (said once)"
            );
        }
        for frame in frames {
            // A clone for each node, in the order of `route`. Without the keyboard's, the
            // zip ends before its part, which is then empty: every key that is read or
            // sent is one of the pointer's clone.
            for (clone, events) in clones.iter_mut().zip(route(frame, &has.keys)) {
                // A clone gets its SYN_REPORT only with something before it.
                if !events.is_empty() {
                    clone
                        .emit(&events)
                        .map_err(|e| format!("uinput write: {e}"))?;
                }
            }
        }
    }
}

pub fn run(name: &str, path: &str, keyboard: Option<&str>) -> Result<(), String> {
    match serve(name, path, keyboard) {
        Err(Stop::Failed(why)) => Err(why),
        Err(Stop::Gone) => {
            log!("device is gone, exiting");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_of_reads_ends_at_its_bound_or_when_there_is_no_more_to_read() {
        // written without being run, 2026-12-28; remove this line once it has passed
        // A node that refills as fast as it is read, with 32 events for each read.
        let endless = read_round(|events: &mut Vec<u8>| {
            events.extend([0; 32]);
            Ok(())
        });
        assert_eq!(endless.unwrap().len(), MAX_ROUND_EVENTS);
        // A node that has 70 events gives them all, in their order.
        let mut left = 0..70;
        let all = read_round(|events: &mut Vec<i32>| {
            if left.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            events.extend(left.by_ref().take(32));
            Ok(())
        });
        assert_eq!(all.unwrap(), (0..70).collect::<Vec<_>>());
        // Another error ends the round as that error, as when the device is unplugged.
        let gone = read_round(|_: &mut Vec<u8>| Err(io::Error::from_raw_os_error(libc::ENODEV)));
        assert_eq!(gone.unwrap_err().raw_os_error(), Some(libc::ENODEV));
    }
}
