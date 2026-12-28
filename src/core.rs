//! What becomes of the events of a device on their way to its clones, and what the clone
//! of the pointer is made with: no file and no clock, so that all of it can be tested.

use crate::config::DeviceConfig;
use crate::keys::{Binding, Bindings, Keys};
use crate::pointer::{Accelerator, PointerTransform};
use crate::scroll::{Mode, NOTCH, Scroll, ScrollTransform, WHEELS};
use evdev::{
    AttributeSet, AttributeSetRef, EventSummary, EventType, InputEvent, KeyCode, RelativeAxisCode,
    SynchronizationCode,
};
use std::time::UNIX_EPOCH;

/// The nodes of a device, in the order that `feed` takes what was read of them: the one
/// with the motion, which every device has, and that of its keyboard.
const POINTER: usize = 0;
const KEYBOARD: usize = 1;

/// The keys and the relative axes that a node has, or that a clone is made with: a device
/// node cannot take a key or an axis later.
#[derive(Clone)]
pub struct Caps {
    pub keys: AttributeSet<KeyCode>,
    pub axes: AttributeSet<RelativeAxisCode>,
}

/// What the clone of the pointer is made with: what its node has and what the bindings
/// add, which are the keys that they send, and the wheel axes when one of them enters a
/// mode, which scrolls.
pub fn pointer_clone(bindings: &Bindings, node: &Caps) -> Caps {
    let mut clone = node.clone();
    for key in bindings.values().filter_map(Binding::output) {
        clone.keys.insert(key);
    }
    if bindings.values().any(|binding| binding.mode().is_some()) {
        for (low, high) in WHEELS {
            clone.axes.insert(low);
            clone.axes.insert(high);
        }
    }
    clone
}

/// What a frame needs of the settings that a reload may change.
#[derive(PartialEq)]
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

/// What becomes of one device's events on their way to the clones: `daemon::serve` reads
/// and writes for it, and the time is that of the events. The keys of both nodes go
/// through the same bindings.
pub struct Core {
    live: Live,
    acc: Accelerator,
    keys: Keys,
    scroll: Scroll,
    /// The mode that was active at the end of the last frame.
    mode: Option<Mode>,
    /// The wheel axes of the device whose high-resolution axis only the clone has, each
    /// with that axis.
    add_hi_res: Vec<(RelativeAxisCode, RelativeAxisCode)>,
    /// By node: the events that have had no SYN_REPORT yet.
    pending: [Vec<InputEvent>; 2],
}

fn relative(axis: RelativeAxisCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::RELATIVE.0, axis.0, value)
}

fn time_us(ev: &InputEvent) -> u64 {
    let since_zero = ev.timestamp().duration_since(UNIX_EPOCH);
    since_zero.map_or(0, |d| d.as_micros() as u64)
}

impl Core {
    /// The core of a device whose pointer has `node` and whose pointer's clone has `clone`.
    /// The bindings stay those of these settings, also after a reload: the clone's keys
    /// are made for them.
    pub fn new(settings: &DeviceConfig, node: &Caps, clone: &Caps) -> Core {
        let only_clone = |axis| clone.axes.contains(axis) && !node.axes.contains(axis);
        let made_up = WHEELS.iter().filter(|(_, high)| only_clone(*high));
        Core {
            live: Live::from(settings),
            acc: Accelerator::default(),
            keys: Keys::new(settings.keys.clone()),
            scroll: Scroll::default(),
            mode: None,
            add_hi_res: made_up.copied().collect(),
            pending: Default::default(),
        }
    }

    /// Takes what one round of reads gave of each node and returns the frames for the
    /// clones, each without its SYN_REPORT. `key_state` reads which keys the nodes hold
    /// down.
    ///
    /// The frames of one round count in the order of their times, which both nodes take
    /// from one clock, and at one time those of the keyboard first: a key counts after the
    /// motion that came before it, whichever node was read first, and before the motion
    /// of its own time, as it does before the motion of its own frame. The order holds
    /// only among what one round read: a frame of a later round counts after them.
    ///
    /// A frame that a read ends in the middle of waits for its SYN_REPORT.
    ///
    /// SYN_DROPPED says that the kernel threw events away. The rest of that node's round
    /// is thrown away too, and the keys are set by the state that is read after every frame
    /// of this round has counted, which is newer than all of them: reading it also
    /// removes the key events that the kernel still has queued. The keys that changed
    /// unseen go through the bindings as the others do. The frames that wait are thrown
    /// away, of both nodes: a key event in one is older than the state.
    pub fn feed<E>(
        &mut self,
        reads: [Vec<InputEvent>; 2],
        key_state: impl Fn() -> Result<AttributeSet<KeyCode>, E>,
    ) -> Result<Vec<Vec<InputEvent>>, E> {
        let mut dropped: Option<u64> = None;
        let mut frames = Vec::new();
        let [pointer, keyboard] = reads;
        // The keyboard first, which the sort leaves first at one time.
        for (node, read) in [(KEYBOARD, keyboard), (POINTER, pointer)] {
            let waiting = &mut self.pending[node];
            // The latest time so far, so that the sort leaves the frames of a node in
            // their order when its times go back, as those of a uinput device may.
            let mut t_us = 0;
            for ev in read {
                match ev.destructure() {
                    EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                        t_us = t_us.max(time_us(&ev));
                        frames.push((t_us, std::mem::take(waiting)));
                    }
                    EventSummary::Synchronization(_, SynchronizationCode::SYN_DROPPED, _) => {
                        dropped = dropped.max(Some(time_us(&ev)));
                        break;
                    }
                    EventSummary::Synchronization(..) => {}
                    EventSummary::Key(..) => waiting.push(ev),
                    // Of the keyboard's events, only the keys have a clone to go to.
                    _ if node == POINTER => waiting.push(ev),
                    _ => {}
                }
            }
        }
        frames.sort_by_key(|frame| frame.0);
        let mut out: Vec<Vec<InputEvent>> = Vec::new();
        for (t_us, events) in frames {
            out.extend(self.frame(t_us, events));
        }
        if let Some(t_us) = dropped {
            self.pending = Default::default();
            self.acc.reset_timing();
            let mut keys = Vec::new();
            self.keys.sync(&key_state()?, t_us, &mut keys);
            out.push(keys);
        }
        out.retain(|frame| !frame.is_empty());
        Ok(out)
    }

    /// Takes the settings as they were read again, which they are for a change of any
    /// device's: nothing changes unless what a frame needs of them has. When it has,
    /// everything that was worked out under the old ones resets: the remainder of the
    /// motion, the time of the last frame, and what scrolling keeps, as when a mode is
    /// entered. What was sent of a notch stays: the clone has sent it, and its unit
    /// depends on no setting. The keys stay, and with them the active mode: the bindings
    /// are those of the start, and `Keys` follows which keys of the device are down.
    pub fn reload(&mut self, settings: &DeviceConfig) {
        let next = Live::from(settings);
        if next != self.live {
            self.live = next;
            self.acc = Accelerator::default();
            self.scroll.reset();
        }
    }

    /// What was found to be NaN or infinite and was reset since this was last asked, if
    /// anything was. No valid settings or motion lead there, so it is a bug to report.
    pub fn take_healed(&mut self) -> Option<&'static str> {
        let pointer = std::mem::take(&mut self.acc.healed);
        let scroll = std::mem::take(&mut self.scroll.healed);
        match (pointer, scroll) {
            (true, _) => Some("what rounding left of the pointer's motion"),
            (false, true) => Some("what scrolling keeps of the motion"),
            (false, false) => None,
        }
    }

    /// A frame as the clones get it, and after it a frame that releases the keys that it
    /// tapped. The keys go through the bindings first. The motion then goes to the mode
    /// that is active after them, or through the curve when none is, and comes after the
    /// rest, which passes as it is. Every event is made anew, so that none carries a time
    /// and the kernel stamps them all as it does the motion.
    fn frame(&mut self, t_us: u64, events: Vec<InputEvent>) -> [Vec<InputEvent>; 2] {
        let (mut dx, mut dy) = (0i32, 0i32);
        let mut out = Vec::with_capacity(events.len() + 2);
        for ev in events {
            match ev.destructure() {
                EventSummary::Key(_, key, value) => self.keys.key(key, value, t_us, &mut out),
                EventSummary::RelativeAxis(_, RelativeAxisCode::REL_X, value) => {
                    dx = dx.saturating_add(value);
                }
                EventSummary::RelativeAxis(_, RelativeAxisCode::REL_Y, value) => {
                    dy = dy.saturating_add(value);
                }
                EventSummary::RelativeAxis(_, axis, value) => {
                    out.push(relative(axis, value));
                    // libinput makes up the high-resolution event of a click only until
                    // the device has sent one, as the clone does when a mode scrolls:
                    // after that a click without it would scroll nothing.
                    let made_up = self.add_hi_res.iter().find(|(low, _)| *low == axis);
                    if let Some((_, high)) = made_up {
                        out.push(relative(*high, value.saturating_mul(NOTCH)));
                    }
                }
                _ => out.push(InputEvent::new(ev.event_type().0, ev.code(), ev.value())),
            }
        }
        // A mode starts without the remainder of the motion that another took.
        let mode = self.keys.mode();
        if mode != self.mode {
            self.scroll.reset();
            self.mode = mode;
        }
        match mode {
            // A frame without motion is none for the pointer or for scrolling: it would
            // start the time that the next speed is measured over, and that of being idle.
            _ if (dx, dy) == (0, 0) => {}
            None => {
                let (ox, oy) = self.acc.frame(&self.live.pointer, t_us, dx, dy);
                for (axis, value) in [(RelativeAxisCode::REL_X, ox), (RelativeAxisCode::REL_Y, oy)]
                {
                    if value != 0 {
                        out.push(relative(axis, value));
                    }
                }
            }
            Some(mode) => {
                let live = &self.live;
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

/// Splits a frame between the clone of the pointer and that of the keyboard. A key goes
/// to the pointer's when that has it, as it has the keys of its node and those that the
/// bindings send, and to the keyboard's otherwise.
pub fn route(
    frame: Vec<InputEvent>,
    pointer_keys: &AttributeSetRef<KeyCode>,
) -> [Vec<InputEvent>; 2] {
    let of_pointer = |ev: &InputEvent| {
        ev.event_type() != EventType::KEY || pointer_keys.contains(KeyCode(ev.code()))
    };
    let (pointer, keyboard) = frame.into_iter().partition(of_pointer);
    [pointer, keyboard]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::PointerConfig;
    use crate::scroll::ScrollConfig;
    use evdev::MiscCode;
    use std::collections::BTreeSet;
    use std::io;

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

    /// Feeds one read of a node, with `held` as the keys of the nodes, and gives the
    /// frames it returns.
    fn feed_node(
        core: &mut Core,
        node: usize,
        read: &[Event],
        held: &[KeyCode],
    ) -> Vec<Vec<Event>> {
        // With a time, as the kernel's events have.
        let events = read
            .iter()
            .map(|&((ty, code), value)| InputEvent::new_now(ty.0, code, value));
        let mut reads: [Vec<InputEvent>; 2] = Default::default();
        reads[node] = events.collect();
        feed_round(core, reads, held)
    }

    /// Settings that double the motion of the pointer.
    fn double() -> DeviceConfig {
        DeviceConfig {
            pointer: PointerConfig {
                sens: 2.0,
                ..PointerConfig::DEFAULT
            },
            ..DeviceConfig::DEFAULT
        }
    }

    fn caps(keys: &[KeyCode], axes: &[RelativeAxisCode]) -> Caps {
        Caps {
            keys: keys.iter().collect(),
            axes: axes.iter().collect(),
        }
    }

    /// A core with these bindings that doubles the motion of the pointer, whose clone has
    /// no axis that its node lacks.
    fn core_with(keys: Bindings) -> Core {
        let settings = DeviceConfig { keys, ..double() };
        Core::new(&settings, &caps(&[], &[]), &caps(&[], &[]))
    }

    fn feed_round(
        core: &mut Core,
        reads: [Vec<InputEvent>; 2],
        held: &[KeyCode],
    ) -> Vec<Vec<Event>> {
        let frames = core
            .feed(reads, || Ok::<_, io::Error>(held.iter().collect()))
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
        let mut core = core_with(Bindings::new());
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
    fn a_frame_split_over_two_reads_counts_once_whole() {
        let mut core = core_with(Bindings::new());
        feed(&mut core, &[(LEFT, 1), (SYN, 0)], &[]);
        assert!(feed(&mut core, &[(X, 3), (LEFT, 0)], &[]).is_empty());
        assert_eq!(
            feed(&mut core, &[(X, -1), (SYN, 0)], &[]),
            [[(LEFT, 0), (X, 4)]]
        );
        assert_eq!(feed(&mut core, &[(X, 1), (SYN, 0)], &[]), [[(X, 2)]]);
    }

    #[test]
    fn after_a_drop_the_clone_holds_the_keys_the_device_holds() {
        // Released while events were lost, and what was already read is older than that.
        let mut core = core_with(Bindings::new());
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
        let mut core = core_with(Bindings::new());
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
    fn after_a_drop_the_rest_of_the_read_is_lost_and_the_next_read_counts() {
        let mut core = core_with(Bindings::new());
        let read = [(DROPPED, 0), (X, 9), (LEFT, 1), (SYN, 0)];
        assert!(feed(&mut core, &read, &[]).is_empty());
        assert_eq!(
            feed(&mut core, &[(X, 5), (LEFT, 1), (SYN, 0)], &[]),
            [[(LEFT, 1), (X, 10)]]
        );
    }

    /// RIGHT sends HOME, and MIDDLE scrolls while it is held and taps itself.
    fn bound() -> Core {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: Some(KeyCode::BTN_MIDDLE),
            tap_ms: Binding::TAP_MS,
        };
        core_with(Bindings::from([
            (KeyCode::BTN_RIGHT, Binding::Key(KeyCode::KEY_HOME)),
            (KeyCode::BTN_MIDDLE, hold),
        ]))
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
        // written without being run, 2026-12-28; remove this line once it has passed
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
        // The 8 units of one hold count towards the notch in the next: who reads the
        // notches stays in step with who reads the units.
        let read = [(MIDDLE, 1), (Y, 1), (SYN, 0), (MIDDLE, 0), (Y, 1), (SYN, 0)];
        feed(&mut core, &read, &[]);
        let read = [(MIDDLE, 1), (Y, 14), (SYN, 0), (Y, 1), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [vec![(WHEEL_HI, -112), (WHEEL, -1)], vec![(WHEEL_HI, -8)]]
        );
    }

    #[test]
    fn a_mode_scrolls_by_the_motion_as_the_pointer_turns_and_calibrates_it() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let pointer = PointerConfig {
            calib: 2.0,
            angle_x: 90.0,
            angle_y: 90.0,
            ..PointerConfig::DEFAULT
        };
        let settings = DeviceConfig {
            pointer,
            keys: Bindings::from([(KeyCode::BTN_MIDDLE, Binding::Toggle(Mode::ScrollY))]),
            ..DeviceConfig::DEFAULT
        };
        let mut core = Core::new(&settings, &caps(&[], &[]), &caps(&[], &[]));
        // 15 counts to the right are turned downwards and count double: two notches.
        let read = [(MIDDLE, 1), (X, 15), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [[(WHEEL_HI, -240), (WHEEL, -2)]]
        );
        // Those downwards are turned to the left, which scroll_y drops.
        assert!(feed(&mut core, &[(Y, 15), (SYN, 0)], &[]).is_empty());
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
        let [wheel, wheel_hi] = [RelativeAxisCode(WHEEL.1), RelativeAxisCode(WHEEL_HI.1)];
        let (node, clone) = (caps(&[], &[wheel]), caps(&[], &[wheel, wheel_hi]));
        let mut core = Core::new(&double(), &node, &clone);
        let read = [(WHEEL, -2), (X, 1), (SYN, 0)];
        assert_eq!(
            feed(&mut core, &read, &[]),
            [[(WHEEL, -2), (WHEEL_HI, -240), (X, 2)]]
        );
        // A device that has the axis sends the event itself.
        let read = [(WHEEL, 1), (WHEEL_HI, 120), (SYN, 0)];
        assert_eq!(
            feed(&mut core_with(Bindings::new()), &read, &[]),
            [[(WHEEL, 1), (WHEEL_HI, 120)]]
        );
    }

    #[test]
    fn what_is_left_of_the_motion_stays_while_the_active_mode_does() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let hold = |mode| Binding::Hold {
            mode,
            tap: None,
            tap_ms: Binding::TAP_MS,
        };
        let keys = Bindings::from([
            (KeyCode::BTN_LEFT, hold(Mode::ScrollX)),
            (KeyCode::BTN_RIGHT, hold(Mode::ScrollY)),
            (KeyCode::BTN_MIDDLE, Binding::Toggle(Mode::ScrollY)),
        ]);
        // A count is 7.5 units.
        let scroll = ScrollConfig {
            step: 16.0,
            ..ScrollConfig::DEFAULT
        };
        let settings = DeviceConfig {
            keys,
            scroll,
            ..DeviceConfig::DEFAULT
        };
        let mut core = Core::new(&settings, &caps(&[], &[]), &caps(&[], &[]));
        // The half unit that the first count leaves comes with the second.
        let with_the_half = [[(WHEEL_HI, -7)], [(WHEEL_HI, -8)]];
        // LEFT is released under RIGHT, which was pressed after it and stays active.
        let read = [
            (LEFT, 1),
            (SYN, 0),
            (RIGHT, 1),
            (Y, 1),
            (SYN, 0),
            (LEFT, 0),
            (Y, 1),
            (SYN, 0),
        ];
        assert_eq!(feed(&mut core, &read, &[]), with_the_half);
        // RIGHT is released over a toggled mode that is the same as its own.
        let read = [(MIDDLE, 1), (Y, 1), (SYN, 0), (RIGHT, 0), (Y, 1), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]), with_the_half);
        // The half is gone once the mode was left: MIDDLE leaves it and enters it again.
        let read = [(Y, 1), (SYN, 0), (MIDDLE, 0), (MIDDLE, 1), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]), [[(WHEEL_HI, -7)]]);
        let read = [(MIDDLE, 0), (MIDDLE, 1), (Y, 1), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]), [[(WHEEL_HI, -7)]]);
    }

    #[test]
    fn after_a_drop_the_keys_that_changed_go_through_the_bindings() {
        let mut core = bound();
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
    fn of_the_events_of_the_keyboard_only_the_keys_go_on() {
        let mut core = core_with(Bindings::new());
        let read = [(SCAN, 4), (A, 1), (SYN, 0)];
        assert_eq!(feed_node(&mut core, KEYBOARD, &read, &[]), [[(A, 1)]]);
    }

    #[test]
    fn a_key_of_the_keyboard_holds_a_mode_for_the_motion_of_the_pointer() {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: None,
            tap_ms: Binding::TAP_MS,
        };
        let mut core = core_with(Bindings::from([(KeyCode::KEY_F1, hold)]));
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
        let mut core = core_with(Bindings::new());
        feed_node(&mut core, KEYBOARD, &[(A, 1), (SYN, 0)], &[]);
        feed(&mut core, &[(LEFT, 1), (SYN, 0)], &[]);
        // The state is that of both nodes: A is down on the keyboard, and stays.
        assert_eq!(
            feed(&mut core, &[(DROPPED, 0), (SYN, 0)], &[KeyCode::KEY_A]),
            [[(LEFT, 0)]]
        );
        // A key in the frame that waits on the keyboard is older than the state.
        feed_node(&mut core, KEYBOARD, &[(F1, 1)], &[]);
        assert!(feed(&mut core, &[(DROPPED, 0), (SYN, 0)], &[KeyCode::KEY_A]).is_empty());
        assert!(feed_node(&mut core, KEYBOARD, &[(SYN, 0)], &[]).is_empty());
        // A drop on the keyboard takes the state of both as well.
        assert_eq!(
            feed_node(&mut core, KEYBOARD, &[(DROPPED, 0)], &[KeyCode::BTN_LEFT]),
            [[(A, 0), (LEFT, 1)]]
        );
    }

    /// An event of the kernel, with its time.
    fn at_us(t_us: u64, ((ty, code), value): Event) -> InputEvent {
        InputEvent::from(libc::input_event {
            time: libc::timeval {
                tv_sec: (t_us / 1_000_000) as libc::time_t,
                tv_usec: (t_us % 1_000_000) as libc::suseconds_t,
            },
            type_: ty.0,
            code,
            value,
        })
    }

    fn at(t_ms: u64, ev: Event) -> InputEvent {
        at_us(t_ms * 1000, ev)
    }

    /// Random presses, repeats and releases of the keys of both nodes under random
    /// bindings, with motion, frames that a round ends in the middle of, lost events and
    /// times that go back. `shared` gives both nodes the same keys. It fails when the
    /// clones get a press of a key that is down or a release of one that is not, or hold
    /// a key down once the nodes hold none.
    fn random_keys(seed: u64, shared: bool) {
        let all = [
            KeyCode::BTN_LEFT,
            KeyCode::BTN_RIGHT,
            KeyCode::BTN_MIDDLE,
            KeyCode::KEY_A,
            KeyCode::KEY_F1,
            KeyCode::KEY_HOME,
        ];
        // The buttons are the pointer's and the rest the keyboard's, or all are of both.
        let of_node = match shared {
            true => [&all[..], &all[..]],
            false => [&all[..3], &all[3..]],
        };
        let r = &mut crate::random(seed);
        let mut below = |n: usize| (r() * n as f64) as usize;
        let mut bindings = Bindings::new();
        for &key in &all {
            let (mode, to) = (Mode::ALL[below(6)], all[below(all.len())]);
            let binding = match below(4) {
                0 => Binding::Key(to),
                1 => Binding::Hold {
                    mode,
                    tap: (below(4) > 0).then_some(to),
                    tap_ms: [0, 200, 10_000][below(3)],
                },
                2 => Binding::Toggle(mode),
                _ => continue,
            };
            bindings.insert(key, binding);
        }
        let mut core = core_with(bindings);
        // The keys that each node holds down, what is not read yet of each, and the keys
        // that the clones hold down.
        let mut held: [BTreeSet<KeyCode>; 2] = Default::default();
        let mut unread: [Vec<InputEvent>; 2] = Default::default();
        let mut sent = BTreeSet::new();
        // A round of reads, with the keys of the nodes as they are after all of it.
        let mut round = |unread: &mut [Vec<InputEvent>; 2], held: &[BTreeSet<KeyCode>; 2]| {
            let now: Vec<KeyCode> = held.iter().flatten().copied().collect();
            let frames = feed_round(&mut core, std::mem::take(unread), &now);
            for ((ty, code), value) in frames.concat() {
                match value {
                    _ if ty != EventType::KEY => {}
                    1 => assert!(sent.insert(code), "seed {seed}: {code} pressed twice"),
                    0 => assert!(sent.remove(&code), "seed {seed}: {code} released twice"),
                    _ => {}
                }
            }
        };
        let mut t_us: u64 = 1_000_000;
        for _ in 0..300 {
            t_us = match below(20) {
                0 => t_us.saturating_sub(below(500_000) as u64),
                _ => t_us + below(50_000) as u64,
            };
            let node = below(2);
            let key = of_node[node][below(of_node[node].len())];
            // A key that is down is repeated or released.
            let value = if held[node].insert(key) {
                1
            } else if below(3) == 0 {
                2
            } else {
                held[node].remove(&key);
                0
            };
            let event = |ev| at_us(t_us, ev);
            unread[node].push(event(((EventType::KEY, key.0), value)));
            if below(4) == 0 {
                unread[node].push(event((Y, below(40) as i32 - 20)));
            }
            // One event of three leaves its frame for a later one to end.
            if below(3) > 0 {
                unread[node].push(event((SYN, 0)));
            }
            if below(25) == 0 {
                let i = below(unread[node].len() + 1);
                unread[node].insert(i, event((DROPPED, 0)));
            }
            if below(3) == 0 {
                round(&mut unread, &held);
            }
        }
        for (unread, held) in unread.iter_mut().zip(&mut held) {
            let keys = std::mem::take(held).into_iter();
            let releases = keys.map(|key| ((EventType::KEY, key.0), 0));
            unread.extend(releases.chain([(SYN, 0)]).map(|ev| at_us(t_us, ev)));
        }
        round(&mut unread, &held);
        assert!(sent.is_empty(), "seed {seed}: {sent:?} are down");
    }

    #[test]
    fn random_keys_are_never_pressed_or_released_twice_and_none_stays_down() {
        // written without being run, 2026-12-28; remove this line once it has passed
        for seed in 0..20 {
            random_keys(seed, false);
            random_keys(seed, true);
        }
    }

    #[test]
    fn the_frames_of_two_nodes_count_in_the_order_of_their_times() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: Some(KeyCode::KEY_HOME),
            tap_ms: Binding::TAP_MS,
        };
        let mut core = core_with(Bindings::from([(KeyCode::KEY_F1, hold)]));
        // Five frames of 4 counts down, a millisecond apart.
        let motion = |from: u64| -> Vec<InputEvent> {
            let frame = |t_ms| [at(t_ms, (Y, 4)), at(t_ms, (SYN, 0))];
            (from..from + 5).flat_map(frame).collect()
        };
        let key = |t_ms, value| vec![at(t_ms, (F1, value)), at(t_ms, (SYN, 0))];
        assert!(feed_round(&mut core, [vec![], key(0, 1)], &[]).is_empty());
        // The key is released after the motion, all of which scrolls: more than a notch,
        // after which the key does not tap.
        let mut scrolled = vec![vec![(WHEEL_HI, -32)]; 5];
        scrolled[3].push((WHEEL, -1));
        assert_eq!(feed_round(&mut core, [motion(1), key(6, 0)], &[]), scrolled);
        // The key is pressed after the motion, which is the pointer's.
        assert_eq!(
            feed_round(&mut core, [motion(11), key(16, 1)], &[]),
            vec![vec![(Y, 8)]; 5]
        );
        // At one time, the key counts first: it is released without motion, and taps.
        let moved = vec![at(20, (Y, 4)), at(20, (SYN, 0))];
        assert_eq!(
            feed_round(&mut core, [moved, key(20, 0)], &[]),
            [[(HOME, 1)], [(HOME, 0)], [(Y, 8)]]
        );
    }

    #[test]
    fn the_frames_of_a_node_whose_times_go_back_count_in_their_order() {
        let mut core = core_with(Bindings::new());
        let keys = [(100, (A, 1)), (100, (SYN, 0)), (99, (A, 0)), (99, (SYN, 0))];
        let keys = keys.map(|(t_ms, ev)| at(t_ms, ev)).to_vec();
        let reads = [vec![], keys];
        assert_eq!(feed_round(&mut core, reads, &[]), [[(A, 1)], [(A, 0)]]);
    }

    #[test]
    fn after_a_drop_the_frames_already_read_of_the_other_node_count() {
        let mut core = core_with(Bindings::new());
        // The state that the drop reads is newer than the press and the release.
        let keys = [(50, (A, 1)), (50, (SYN, 0)), (55, (A, 0)), (55, (SYN, 0))];
        let keys = keys.map(|(t_ms, ev)| at(t_ms, ev)).to_vec();
        let reads = [vec![at(30, (DROPPED, 0))], keys];
        assert_eq!(feed_round(&mut core, reads, &[]), [[(A, 1)], [(A, 0)]]);
    }

    #[test]
    fn drops_on_both_nodes_in_one_round_set_the_keys_once() {
        let mut core = core_with(Bindings::new());
        let asked = std::cell::Cell::new(0);
        let key_state = || -> io::Result<AttributeSet<KeyCode>> {
            asked.set(asked.get() + 1);
            Ok([KeyCode::KEY_A].iter().collect())
        };
        let reads = [vec![at(1, (DROPPED, 0))], vec![at(2, (DROPPED, 0))]];
        let frames = core.feed(reads, key_state).unwrap();
        let frames: Vec<Event> = frames.concat().iter().map(plain).collect();
        assert_eq!(frames, [(A, 1)]);
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn a_reload_resets_the_motion_and_leaves_the_held_mode() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let hold = Binding::Hold {
            mode: Mode::ScrollSnapY,
            tap: None,
            tap_ms: Binding::TAP_MS,
        };
        let mut core = core_with(Bindings::from([(KeyCode::BTN_MIDDLE, hold)]));
        // Sideways, which releases the axis, and then 8 units into a notch downwards.
        let read = [(MIDDLE, 1), (X, 40), (SYN, 0), (Y, 1), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]).len(), 2);
        core.reload(&DeviceConfig::DEFAULT);
        // As when the mode is entered: the motion sideways is held back, and the 8 units
        // that were sent downwards still count towards the notch.
        assert!(feed(&mut core, &[(X, 7), (SYN, 0)], &[]).is_empty());
        assert_eq!(
            feed(&mut core, &[(Y, 14), (SYN, 0)], &[]),
            [[(WHEEL_HI, -112), (WHEEL, -1)]]
        );
        assert_eq!(core.take_healed(), None);
    }

    #[test]
    fn a_reload_of_the_same_settings_leaves_what_is_left_of_the_motion() {
        let mut core = bound();
        let read = [(MIDDLE, 1), (Y, 14), (SYN, 0)];
        assert_eq!(feed(&mut core, &read, &[]), [[(WHEEL_HI, -112)]]);
        core.reload(&double());
        // The 8 units that were left to the notch.
        assert_eq!(
            feed(&mut core, &[(Y, 1), (SYN, 0)], &[]),
            [[(WHEEL_HI, -8), (WHEEL, -1)]]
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
    }

    #[test]
    fn the_clone_of_the_pointer_has_the_keys_of_its_node_and_those_that_the_bindings_send() {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: Some(KeyCode::BTN_MIDDLE),
            tap_ms: Binding::TAP_MS,
        };
        let bindings = Bindings::from([
            (KeyCode::BTN_SIDE, Binding::Key(KeyCode::KEY_HOME)),
            (KeyCode::KEY_F1, hold),
            (KeyCode::KEY_A, Binding::Toggle(Mode::Scroll)),
        ]);
        let node = caps(&[KeyCode::BTN_LEFT, KeyCode::BTN_SIDE], &[]);
        let clone = pointer_clone(&bindings, &node);
        // In the order of their codes, in which KEY_HOME is before the buttons.
        let keys = [
            KeyCode::KEY_HOME,
            KeyCode::BTN_LEFT,
            KeyCode::BTN_MIDDLE,
            KeyCode::BTN_SIDE,
        ];
        assert_eq!(clone.keys.iter().collect::<Vec<_>>(), keys);
    }

    #[test]
    fn the_wheel_axes_come_with_a_mode_and_are_made_up_only_where_the_node_lacks_them() {
        let [x, y] = [RelativeAxisCode::REL_X, RelativeAxisCode::REL_Y];
        let [(hwheel, hwheel_hi), (wheel, wheel_hi)] = WHEELS;
        let scroll = || Bindings::from([(KeyCode::BTN_SIDE, Binding::Toggle(Mode::Scroll))]);
        // The axes of the clone of a pointer with these, and the wheels that are made up.
        let made = |keys: Bindings, axes: &[RelativeAxisCode]| {
            let settings = DeviceConfig { keys, ..double() };
            let node = caps(&[], axes);
            let clone = pointer_clone(&settings.keys, &node);
            let axes: Vec<RelativeAxisCode> = clone.axes.iter().collect();
            (axes, Core::new(&settings, &node, &clone).add_hi_res)
        };
        // In the order of their codes.
        let all = vec![x, y, hwheel, wheel, wheel_hi, hwheel_hi];
        let both = WHEELS.to_vec();
        assert_eq!(made(scroll(), &[x, y]), (all.clone(), both));
        // A wheel that has its high-resolution axis sends that itself.
        let sideways = vec![(hwheel, hwheel_hi)];
        assert_eq!(
            made(scroll(), &[x, y, wheel, wheel_hi]),
            (all.clone(), sideways)
        );
        let up_and_down = vec![(wheel, wheel_hi)];
        assert_eq!(
            made(scroll(), &[x, y, hwheel, hwheel_hi, wheel]),
            (all, up_and_down)
        );
        // Without a mode nothing scrolls: the clone has the axes of its node as they are.
        assert_eq!(
            made(Bindings::new(), &[x, y, wheel]),
            (vec![x, y, wheel], vec![])
        );
    }

    #[test]
    fn a_frame_without_motion_leaves_the_time_that_the_next_speed_is_measured_over() {
        let settings = DeviceConfig {
            pointer: PointerConfig::example_trackball(),
            ..DeviceConfig::DEFAULT
        };
        let mut core = Core::new(&settings, &caps(&[], &[]), &caps(&[], &[]));
        let mut frame = |t_ms, ev| {
            let reads = [vec![at(t_ms, ev), at(t_ms, (SYN, 0))], vec![]];
            let held = || Ok::<_, io::Error>(AttributeSet::new());
            let frames = core.feed(reads, held).unwrap();
            frames.concat().iter().map(plain).collect::<Vec<Event>>()
        };
        assert!(frame(0, (X, 1)).is_empty());
        assert_eq!(frame(900, (LEFT, 1)), [(LEFT, 1)]);
        // Slow, as after 900 ms at rest: 1 ms after a frame that counts, it would be 6.
        assert_eq!(frame(901, (X, 10)), [(X, 1)]);
    }
}
