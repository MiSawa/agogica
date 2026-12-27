use crate::accel::{Accelerator, PointerTransform};
use crate::config::{self, DeviceConfig};
use crate::keys::{Binding, Bindings, Keys};
use crate::scroll::{Mode, NOTCH, Scroll, ScrollConfig, WHEELS};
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

/// What a frame needs of the settings that a reload may change.
struct Live {
    pointer: PointerTransform,
    scroll: ScrollConfig,
}

impl From<&DeviceConfig> for Live {
    fn from(c: &DeviceConfig) -> Self {
        Live {
            pointer: PointerTransform::from(&c.pointer),
            scroll: c.scroll.clone(),
        }
    }
}

/// What becomes of one device's events on their way to the clone. It holds no file and
/// reads no clock, so that it can be tested: `run` reads and writes for it, and the time
/// is that of the events.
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
    /// The frame in progress, up to its SYN_REPORT.
    frame: Vec<InputEvent>,
    /// After a drop: what is left of the frame that was cut is not whole.
    cut: bool,
}

fn time_us(ev: &InputEvent) -> u64 {
    let since_zero = ev.timestamp().duration_since(UNIX_EPOCH);
    since_zero.map_or(0, |d| d.as_micros() as u64)
}

impl Core {
    /// Takes what one read gave and returns the frames for the clone, each without its
    /// SYN_REPORT. `key_state` reads which keys the device holds down.
    ///
    /// SYN_DROPPED says that the kernel threw events away. Reading the key state then
    /// also removes the key events that the kernel still has queued, so the state is
    /// newer than every key event read before it and older than every one read after:
    /// the rest of this read is thrown away, the keys that changed unseen go through the
    /// bindings as the others do, and the key events that follow count again at once.
    /// The other events wait for the next SYN_REPORT when the read ended inside a frame,
    /// which then has lost its beginning.
    fn feed(
        &mut self,
        live: &Live,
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
                let mut keys = Vec::new();
                self.keys.sync(&key_state()?, time_us(&ev), &mut keys);
                out.push(keys);
            } else if is_report(&ev) {
                out.extend(self.end_frame(live, time_us(&ev)));
                self.cut = false;
            }
        }
        out.retain(|frame| !frame.is_empty());
        Ok(out)
    }

    /// The frame as the clone gets it, and after it a frame that releases the keys that
    /// it tapped. The keys go through the bindings first. The motion then goes to the
    /// mode that is in force after them, or through the curve when none is, and comes
    /// after the rest, which passes as it is. Every event is made anew, so that none
    /// carries a time and the kernel stamps them all as it does the motion.
    fn end_frame(&mut self, live: &Live, t_us: u64) -> [Vec<InputEvent>; 2] {
        let (mut dx, mut dy) = (0i32, 0i32);
        let mut out = Vec::with_capacity(self.frame.len() + 2);
        for ev in self.frame.drain(..) {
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
                self.keys.moved(ux.hypot(uy) / live.scroll.step);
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

/// The clone has what the device has, and what the bindings add to it: the keys that
/// they send and, with `wheels`, the wheel axes that a scroll mode sends. A device node
/// cannot take a key or an axis later.
fn clone_of(
    dev: &RawDevice,
    name: &str,
    bindings: &Bindings,
    wheels: bool,
) -> io::Result<VirtualDevice> {
    let mut b = VirtualDevice::builder()?
        .name(name)
        .input_id(dev.input_id());
    let mut keys: AttributeSet<KeyCode> = dev.supported_keys().into_iter().flatten().collect();
    for key in bindings.values().filter_map(Binding::output) {
        keys.insert(key);
    }
    if keys.iter().next().is_some() {
        b = b.with_keys(&keys)?;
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
    let mut live = Live::from(&current.settings);
    // As they are at the start, also after a reload: the clone's keys are made for them.
    let bindings = current.base.keys.clone();
    let wheels = bindings.values().any(|binding| binding.mode().is_some());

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
    let mut clone = clone_of(&dev, &format!("agogica {name}"), &bindings, wheels)
        .map_err(|e| format!("uinput: {e}"))?;
    let has = |axis| {
        let axes = dev.supported_relative_axes();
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
                    live = Live::from(&next.settings);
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
            let frames = match core.feed(&live, events, || dev.get_key_state()) {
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
    // written without being run, 2026-12-27; remove this line once it has passed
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
    const MIDDLE: (EventType, u16) = (EventType::KEY, KeyCode::BTN_MIDDLE.0);
    const HOME: (EventType, u16) = (EventType::KEY, KeyCode::KEY_HOME.0);
    const X: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_X.0);
    const Y: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_Y.0);
    const WHEEL: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_WHEEL.0);
    const WHEEL_HI: (EventType, u16) = (EventType::RELATIVE, RelativeAxisCode::REL_WHEEL_HI_RES.0);

    type Event = ((EventType, u16), i32);

    /// Feeds one read to a core that doubles the motion of the pointer, with `held` as
    /// the device's keys, and gives the frames it returns.
    fn feed(core: &mut Core, read: &[Event], held: &[KeyCode]) -> Vec<Vec<Event>> {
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
}
