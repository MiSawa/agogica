use crate::accel::Accelerator;
use crate::config::{self, Source};
use crate::curve::Settings;
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{
    AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode, PropType, RelativeAxisCode,
    SynchronizationCode,
};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::UNIX_EPOCH;

const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;

fn errno() -> io::Error {
    io::Error::last_os_error()
}

fn set_monotonic_clock(fd: i32) -> io::Result<()> {
    let clk: libc::c_int = libc::CLOCK_MONOTONIC;
    if unsafe { libc::ioctl(fd, EVIOCSCLOCKID, &clk as *const libc::c_int) } < 0 {
        return Err(errno());
    }
    Ok(())
}

fn set_nonblocking(fd: i32) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(errno());
        }
    }
    Ok(())
}

fn watch_run_dir() -> Option<OwnedFd> {
    unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        if fd < 0 {
            eprintln!("inotify_init1: {}", errno());
            return None;
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let dir = CString::new(config::RUN_DIR).unwrap();
        let mask = libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM
            | libc::IN_DELETE
            | libc::IN_CREATE;
        if libc::inotify_add_watch(fd, dir.as_ptr(), mask) < 0 {
            eprintln!(
                "cannot watch {}: {}; overrides will not be picked up",
                config::RUN_DIR,
                errno()
            );
            return None;
        }
        Some(owned)
    }
}

fn drain(fd: &OwnedFd) {
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn load(name: &str) -> (Settings, Source) {
    match config::effective(name) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("override ignored: {e}");
            let s = config::read_settings(&config::base_path(name)).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(1);
            });
            (s, Source::Base)
        }
    }
}

fn is_relative_pointer(dev: &RawDevice) -> bool {
    let rel_xy = dev.supported_relative_axes().is_some_and(|r| {
        r.contains(RelativeAxisCode::REL_X) && r.contains(RelativeAxisCode::REL_Y)
    });
    rel_xy && !dev.supported_events().contains(EventType::ABSOLUTE)
}

pub fn run(name: &str, devnode: &str, virtual_id: Option<(u16, u16)>) -> Result<(), String> {
    let path = devnode;
    let (mut settings, mut source) = load(name);
    let mut dev = RawDevice::open(&path).map_err(|e| format!("{path}: {e}"))?;
    if !is_relative_pointer(&dev) {
        eprintln!("{path} is not a relative pointer, leaving it alone");
        return Ok(());
    }
    let fd = dev.as_raw_fd();
    set_monotonic_clock(fd).map_err(|e| format!("EVIOCSCLOCKID: {e}"))?;
    set_nonblocking(fd).map_err(|e| format!("O_NONBLOCK: {e}"))?;

    let vname = format!("rubato {name}");
    let mut b = VirtualDevice::builder()
        .map_err(|e| format!("/dev/uinput: {e}"))?
        .name(&vname)
        .input_id(match virtual_id {
            Some((vendor, product)) => InputId::new(BusType::BUS_VIRTUAL, vendor, product, 0),
            None => dev.input_id(),
        });
    let err = |e: io::Error| format!("uinput setup: {e}");
    if let Some(k) = dev.supported_keys() {
        b = b.with_keys(k).map_err(err)?;
    }
    if let Some(r) = dev.supported_relative_axes() {
        b = b.with_relative_axes(r).map_err(err)?;
    }
    if let Some(m) = dev.misc_properties() {
        b = b.with_msc(m).map_err(err)?;
    }
    let props: AttributeSet<PropType> = dev.properties().iter().collect();
    b = b.with_properties(&props).map_err(err)?;
    let mut vd = b.build().map_err(|e| format!("uinput create: {e}"))?;

    dev.grab().map_err(|e| format!("grab {path}: {e}"))?;
    eprintln!("grabbed {path}, serving as \"rubato {name}\" ({source:?} settings)");

    let inotify = watch_run_dir();
    let mut acc = Accelerator::new();
    let mut frame: Vec<InputEvent> = Vec::new();
    let mut dropping = false;
    let mut clone_keys_down: AttributeSet<KeyCode> = AttributeSet::new();

    loop {
        let mut fds = [
            libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd {
                fd: inotify.as_ref().map_or(-1, |f| f.as_raw_fd()),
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
        if fds[1].revents & libc::POLLIN != 0 {
            if let Some(f) = &inotify {
                drain(f);
            }
            match config::effective(name) {
                Ok((s, src)) => {
                    if s != settings || src != source {
                        eprintln!("settings reloaded ({src:?})");
                    }
                    settings = s;
                    source = src;
                }
                Err(e) => eprintln!("keeping current settings: {e}"),
            }
        }
        if fds[0].revents & libc::POLLIN != 0 {
            let events: Vec<InputEvent> = match dev.fetch_events() {
                Ok(it) => it.collect(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return gone(),
                Err(e) => return Err(format!("read: {e}")),
            };
            for ev in events {
                if ev.event_type() == EventType::SYNCHRONIZATION {
                    if ev.code() == SynchronizationCode::SYN_DROPPED.0 {
                        frame.clear();
                        acc.reset_timing();
                        dropping = true;
                    } else if ev.code() == SynchronizationCode::SYN_REPORT.0 {
                        if dropping {
                            dropping = false;
                            resync_keys(&dev, &mut vd, &mut clone_keys_down)
                                .map_err(|e| format!("key resync: {e}"))?;
                        } else {
                            for k in frame.iter().filter(|e| e.event_type() == EventType::KEY) {
                                if k.value() == 0 {
                                    clone_keys_down.remove(KeyCode(k.code()));
                                } else {
                                    clone_keys_down.insert(KeyCode(k.code()));
                                }
                            }
                            let t = ev
                                .timestamp()
                                .duration_since(UNIX_EPOCH)
                                .map_or(0, |d| d.as_micros() as u64);
                            flush(&mut vd, &mut acc, &settings, t, &frame)
                                .map_err(|e| format!("uinput write: {e}"))?;
                        }
                        frame.clear();
                    }
                } else if !dropping {
                    frame.push(ev);
                }
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return gone();
        }
    }
}

/// Events lost in a drop may include key changes: send the clone what differs from the
/// device's key state now.
fn resync_keys(
    dev: &RawDevice,
    vd: &mut VirtualDevice,
    clone_keys_down: &mut AttributeSet<KeyCode>,
) -> io::Result<()> {
    let now = dev.get_key_state()?;
    let out: Vec<InputEvent> = dev
        .supported_keys()
        .into_iter()
        .flat_map(|keys| keys.iter())
        .filter(|&k| now.contains(k) != clone_keys_down.contains(k))
        .map(|k| InputEvent::new(EventType::KEY.0, k.0, now.contains(k) as i32))
        .collect();
    *clone_keys_down = now;
    if out.is_empty() {
        return Ok(());
    }
    vd.emit(&out)
}

fn gone() -> Result<(), String> {
    eprintln!("device is gone, exiting");
    Ok(())
}

fn flush(
    vd: &mut VirtualDevice,
    acc: &mut Accelerator,
    s: &Settings,
    t_us: u64,
    frame: &[InputEvent],
) -> io::Result<()> {
    let (mut dx, mut dy) = (0i32, 0i32);
    let mut out: Vec<InputEvent> = Vec::with_capacity(frame.len() + 2);
    for ev in frame {
        if ev.event_type() == EventType::RELATIVE && ev.code() == RelativeAxisCode::REL_X.0 {
            dx = dx.saturating_add(ev.value());
        } else if ev.event_type() == EventType::RELATIVE && ev.code() == RelativeAxisCode::REL_Y.0 {
            dy = dy.saturating_add(ev.value());
        } else {
            out.push(*ev);
        }
    }
    let (ox, oy) = acc.frame(s, t_us, dx, dy);
    if ox != 0 {
        out.push(InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, ox));
    }
    if oy != 0 {
        out.push(InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, oy));
    }
    if out.is_empty() {
        return Ok(());
    }
    vd.emit(&out)
}

