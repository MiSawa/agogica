use crate::accel::{Accelerator, PointerTransform};
use crate::config;
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{
    AttributeSet, EventType, InputEvent, KeyCode, PropType, RelativeAxisCode, SynchronizationCode,
};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::UNIX_EPOCH;

const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;

/// What becomes of one device's events on their way to the clone. It holds no file, so
/// that it can be tested: `run` reads and writes for it.
#[derive(Default)]
struct Core {
    acc: Accelerator,
    /// The frame in progress, up to its SYN_REPORT.
    frame: Vec<InputEvent>,
    /// After a drop: what is left of the frame that was cut is not whole.
    cut: bool,
    clone_keys_down: AttributeSet<KeyCode>,
}

impl Core {
    /// Takes what one read gave and returns the frames for the clone, each without its
    /// SYN_REPORT. `key_state` reads which keys the device holds down.
    ///
    /// SYN_DROPPED says that the kernel threw events away. Reading the key state then
    /// also removes the key events that the kernel still has queued, so the state is
    /// newer than every key event read before it and older than every one read after:
    /// the rest of this read is thrown away, the clone gets what differs, and the key
    /// events that follow count again at once. The other events wait for the next
    /// SYN_REPORT when the read ended inside a frame, which then has lost its beginning.
    fn feed(
        &mut self,
        transform: &PointerTransform,
        events: impl IntoIterator<Item = InputEvent>,
        key_state: impl Fn() -> io::Result<AttributeSet<KeyCode>>,
    ) -> io::Result<Vec<Vec<InputEvent>>> {
        let mut out: Vec<Vec<InputEvent>> = Vec::new();
        let is_report = |ev: &InputEvent| {
            ev.event_type() == EventType::SYNCHRONIZATION
                && ev.code() == SynchronizationCode::SYN_REPORT.0
        };
        let mut events = events.into_iter();
        while let Some(ev) = events.next() {
            if ev.event_type() != EventType::SYNCHRONIZATION {
                if !self.cut || ev.event_type() == EventType::KEY {
                    self.frame.push(ev);
                }
            } else if ev.code() == SynchronizationCode::SYN_DROPPED.0 {
                self.frame.clear();
                self.acc.reset_timing();
                self.cut = !events.by_ref().last().is_some_and(|last| is_report(&last));
                let now = key_state()?;
                let changed = |k: &KeyCode| now.contains(*k) != self.clone_keys_down.contains(*k);
                let keys = self
                    .clone_keys_down
                    .iter()
                    .chain(now.iter())
                    .filter(changed);
                out.push(
                    keys.map(|k| InputEvent::new(EventType::KEY.0, k.0, now.contains(k) as i32))
                        .collect(),
                );
                self.clone_keys_down = now;
            } else if is_report(&ev) {
                let t_us = ev
                    .timestamp()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as u64);
                out.push(self.end_frame(transform, t_us));
                self.cut = false;
            }
        }
        out.retain(|frame| !frame.is_empty());
        Ok(out)
    }

    /// The frame as the clone gets it: the motion through the curve and after the rest,
    /// which passes as it is. Every event is made anew, so that none carries a time and
    /// the kernel stamps them all as it does the motion.
    fn end_frame(&mut self, transform: &PointerTransform, t_us: u64) -> Vec<InputEvent> {
        let (mut dx, mut dy) = (0i32, 0i32);
        let mut out = Vec::with_capacity(self.frame.len() + 2);
        for ev in self.frame.drain(..) {
            if ev.event_type() == EventType::RELATIVE && ev.code() == RelativeAxisCode::REL_X.0 {
                dx = dx.saturating_add(ev.value());
            } else if ev.event_type() == EventType::RELATIVE
                && ev.code() == RelativeAxisCode::REL_Y.0
            {
                dy = dy.saturating_add(ev.value());
            } else {
                if ev.event_type() == EventType::KEY && ev.value() == 0 {
                    self.clone_keys_down.remove(KeyCode(ev.code()));
                } else if ev.event_type() == EventType::KEY {
                    self.clone_keys_down.insert(KeyCode(ev.code()));
                }
                out.push(InputEvent::new(ev.event_type().0, ev.code(), ev.value()));
            }
        }
        let (ox, oy) = self.acc.frame(transform, t_us, dx, dy);
        for (code, value) in [(RelativeAxisCode::REL_X, ox), (RelativeAxisCode::REL_Y, oy)] {
            if value != 0 {
                out.push(InputEvent::new(EventType::RELATIVE.0, code.0, value));
            }
        }
        out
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

fn clone_of(dev: &RawDevice, name: &str) -> io::Result<VirtualDevice> {
    let mut b = VirtualDevice::builder()?
        .name(name)
        .input_id(dev.input_id());
    if let Some(k) = dev.supported_keys() {
        b = b.with_keys(k)?;
    }
    if let Some(r) = dev.supported_relative_axes() {
        b = b.with_relative_axes(r)?;
    }
    if let Some(m) = dev.misc_properties() {
        b = b.with_msc(m)?;
    }
    let props: AttributeSet<PropType> = dev.properties().iter().collect();
    b.with_properties(&props)?.build()
}

/// Grabs the device unless one of its keys is down: whoever read the press from the
/// device would never read the release. The second look is for a press just before the
/// grab; it also drops the key events queued until then, which the others have read.
fn grab_if_idle(dev: &mut RawDevice) -> io::Result<bool> {
    fn idle(dev: &RawDevice) -> io::Result<bool> {
        Ok(dev.get_key_state()?.iter().next().is_none())
    }
    if !idle(dev)? {
        return Ok(false);
    }
    dev.grab()?;
    if !idle(dev)? {
        dev.ungrab()?;
        return Ok(false);
    }
    Ok(true)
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

pub fn run(name: &str, path: &str) -> Result<(), String> {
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
    let mut transform = PointerTransform::from(&current.settings.pointer);

    // RawDevice and not Device, which resyncs after SYN_DROPPED by itself and hides it:
    // the clone's keys could not be set right then.
    let mut dev = RawDevice::open(path).map_err(|e| format!("{path}: {e}"))?;
    if !is_relative_pointer(&dev) {
        eprintln!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
    }
    let fd = dev.as_raw_fd();
    // The times are only used for the interval between two frames, which the monotonic
    // clock measures even when the wall clock is set.
    let clock: libc::c_int = libc::CLOCK_MONOTONIC;
    if unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &clock as *const libc::c_int) } < 0 {
        return Err(format!("EVIOCSCLOCKID: {}", errno()));
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(format!("O_NONBLOCK: {}", errno()));
    }
    // An error of the device: ENODEV is how its unplugging shows.
    let gone = |what: &str, e: io::Error| match e.raw_os_error() {
        Some(libc::ENODEV) => {
            eprintln!("device is gone, exiting");
            Ok(())
        }
        _ => Err(format!("{what}: {e}")),
    };
    // Until the grab, others read the events from the device itself. The clone comes
    // after it, so that a start that cannot grab shows no device.
    let mut waiting = false;
    loop {
        match grab_if_idle(&mut dev) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => return gone(&format!("grab {path}"), e),
        }
        if !waiting {
            eprintln!("{path} has a key down, waiting for its release before grabbing");
        }
        waiting = true;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pollfd, 1, -1) };
        if let Err(e) = dev.fetch_events().map(|events| events.count())
            && e.kind() != io::ErrorKind::WouldBlock
        {
            return gone("read", e);
        }
    }
    let mut clone =
        clone_of(&dev, &format!("agogica {name}")).map_err(|e| format!("uinput: {e}"))?;
    eprintln!(
        "grabbed {path}, serving as \"agogica {name}\" with the {}",
        current.state()
    );

    let mut core = Core::default();
    loop {
        let mut fds = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: inotify.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = errno();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll: {e}"));
        }
        if fds[1].revents != 0 {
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
                    transform = PointerTransform::from(&next.settings.pointer);
                    current = next;
                }
                Err(e) => eprintln!("keeping current settings: {e}"),
            }
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let events: Vec<InputEvent> = match dev.fetch_events() {
                Ok(events) => events.collect(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return gone("read", e),
            };
            let frames = match core.feed(&transform, events, || dev.get_key_state()) {
                Ok(frames) => frames,
                Err(e) => return gone("key state", e),
            };
            for frame in frames {
                clone
                    .emit(&frame)
                    .map_err(|e| format!("uinput write: {e}"))?;
            }
        } else if fds[0].revents != 0 {
            return gone("poll", io::Error::from_raw_os_error(libc::ENODEV));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::PointerConfig;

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
    const X: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_X.0);
    const WHEEL: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_WHEEL.0);

    type Event = ((EventType, u16), i32);

    /// Feeds one read to a core that doubles the motion, with `held` as the device's
    /// keys, and gives the frames it returns.
    fn feed(core: &mut Core, read: &[Event], held: &[KeyCode]) -> Vec<Vec<Event>> {
        let double = PointerTransform::from(&PointerConfig {
            sens: 2.0,
            ..PointerConfig::FLAT
        });
        // With a time, as the kernel's events have.
        let events = read
            .iter()
            .map(|&((ty, code), value)| InputEvent::new_now(ty.0, code, value));
        let frames = core
            .feed(&double, events, || Ok(held.iter().collect()))
            .unwrap();
        let plain = |ev: &InputEvent| {
            assert_eq!(
                *ev,
                InputEvent::new(ev.event_type().0, ev.code(), ev.value()),
                "carries a time"
            );
            ((ev.event_type(), ev.code()), ev.value())
        };
        frames
            .iter()
            .map(|frame| frame.iter().map(&plain).collect())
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
}
