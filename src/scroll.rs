//! Scrolling: the modes, their settings, and the wheel events that the motion makes in one.

use evdev::{EventType, InputEvent, RelativeAxisCode};

/// What a key can make active: while it is, the motion goes to it and not to the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Scrolls on both axes.
    Scroll,
    /// Scrolls sideways only, and drops the vertical motion.
    ScrollX,
    /// Scrolls up and down only, and drops the horizontal motion.
    ScrollY,
    /// Scrolls on the axis that the motion takes, and on both while it takes neither.
    ScrollSnap,
    /// Scrolls sideways, and also up and down while the motion is at an angle.
    ScrollSnapX,
    /// Scrolls up and down, and also sideways while the motion is at an angle.
    ScrollSnapY,
}

impl Mode {
    pub const ALL: [Mode; 6] = [
        Mode::Scroll,
        Mode::ScrollX,
        Mode::ScrollY,
        Mode::ScrollSnap,
        Mode::ScrollSnapX,
        Mode::ScrollSnapY,
    ];

    /// As a binding names it.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Scroll => "scroll",
            Mode::ScrollX => "scroll_x",
            Mode::ScrollY => "scroll_y",
            Mode::ScrollSnap => "scroll_snap",
            Mode::ScrollSnapX => "scroll_snap_x",
            Mode::ScrollSnapY => "scroll_snap_y",
        }
    }

    pub fn from_name(name: &str) -> Option<Mode> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }

    /// The axis that it starts on, in the order of `WHEELS`, and whether it snaps.
    fn axis(self) -> (Option<usize>, bool) {
        match self {
            Mode::Scroll => (None, false),
            Mode::ScrollX => (Some(0), false),
            Mode::ScrollY => (Some(1), false),
            Mode::ScrollSnap => (None, true),
            Mode::ScrollSnapX => (Some(0), true),
            Mode::ScrollSnapY => (Some(1), true),
        }
    }
}

/// `[scroll]` as it is written. `config` reads and writes it as TOML.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollConfig {
    /// The calibrated counts that make one notch of a wheel.
    pub step: f64,
    /// The calibrated counts over which a snap mode reads the direction of the motion:
    /// what lies further back counts for little.
    pub window: f64,
    /// Degrees from an axis: motion that keeps closer to the axis than this snaps to it.
    pub snap_angle: f64,
    /// Degrees from an axis: motion that keeps further from the snapped axis than this
    /// scrolls on both.
    pub release_angle: f64,
    /// Without motion for this long, scrolling resets, as when the mode was entered.
    pub idle_ms: u32,
}

impl ScrollConfig {
    /// Every key at its default, as without `[scroll]`.
    pub const DEFAULT: ScrollConfig = ScrollConfig {
        step: 15.0,
        window: 30.0,
        snap_angle: 15.0,
        release_angle: 35.0,
        idle_ms: 300,
    };
}

/// A snap mode counts the motion for the direction in quanta, each axis by itself, and
/// this many of them are a `window`. A jitter of one count that cancels itself makes no
/// quantum while that is more than a count, which is for a window above 16: fine enough
/// for the angles, and 1.875 counts at the default window.
const QUANTA_IN_WINDOW: f64 = 16.0;
/// The quanta that a snap mode without an axis of its own waits for before it decides:
/// a quarter of the window, which is half a notch at the defaults.
const DECIDED_AFTER: u64 = 4;

/// What a frame needs of a `ScrollConfig`, worked out once, so that a frame costs no tan.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollTransform {
    /// The high-resolution units that one calibrated count makes.
    units: f64,
    idle_us: u64,
    /// The calibrated counts in one quantum of a snap mode.
    quantum: f64,
    /// The tangents of `snap_angle` and `release_angle`: the motion across an axis for
    /// one along it.
    snap: f64,
    release: f64,
}

impl From<&ScrollConfig> for ScrollTransform {
    fn from(c: &ScrollConfig) -> Self {
        ScrollTransform {
            units: f64::from(NOTCH) / c.step,
            idle_us: u64::from(c.idle_ms) * 1000,
            quantum: c.window / QUANTA_IN_WINDOW,
            snap: c.snap_angle.to_radians().tan(),
            release: c.release_angle.to_radians().tan(),
        }
    }
}

impl ScrollTransform {
    /// The notches that a path of calibrated counts makes.
    pub fn notches(&self, counts: f64) -> f64 {
        counts * self.units / f64::from(NOTCH)
    }
}

/// The units of a high-resolution axis in one notch.
pub const NOTCH: i32 = 120;

/// Each wheel axis with its high-resolution one: sideways, then up and down.
pub const WHEELS: [(RelativeAxisCode, RelativeAxisCode); 2] = [
    (
        RelativeAxisCode::REL_HWHEEL,
        RelativeAxisCode::REL_HWHEEL_HI_RES,
    ),
    (
        RelativeAxisCode::REL_WHEEL,
        RelativeAxisCode::REL_WHEEL_HI_RES,
    ),
];

/// The axes that a snap mode sends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Sent {
    /// The one with more of the motion so far, until there is enough of it to decide.
    Undecided,
    Only(usize),
    Free,
}

/// What a snap mode knows of the direction of the motion since it started, in quanta. A
/// reload of the settings resets it with all of `Scroll` but what was sent of a notch: a
/// quantum may then be another length.
#[derive(Debug)]
struct Snap {
    sent: Sent,
    /// How far the motion went along each axis, in quanta, where what is further back
    /// than a window has faded.
    sums: [f64; 2],
    /// The motion of each axis that does not make a quantum yet, in calibrated counts.
    part: [f64; 2],
    /// The path since the start, in quanta.
    travel: u64,
}

impl Snap {
    /// Starts on `home`, when the mode has one, with a full window behind it, so that a
    /// few stray counts do not release it.
    fn start(home: Option<usize>) -> Snap {
        let mut sums = [0.0; 2];
        if let Some(home) = home {
            sums[home] = QUANTA_IN_WINDOW;
        }
        Snap {
            sent: home.map_or(Sent::Undecided, Sent::Only),
            sums,
            part: [0.0; 2],
            travel: 0,
        }
    }

    /// Takes the motion `u` of one frame, and how much each axis would have to send
    /// with it. Returns which axes are sent, and how much of what the other axis holds
    /// back is left after this motion.
    fn frame(
        &mut self,
        t: &ScrollTransform,
        home: Option<usize>,
        u: [f64; 2],
        waiting: [f64; 2],
    ) -> ([bool; 2], f64) {
        let moved = [0, 1].map(|i: usize| {
            self.part[i] += u[i];
            let quanta = (self.part[i] / t.quantum).trunc();
            self.part[i] -= quanta * t.quantum;
            quanta.abs()
        });
        let travel = moved[0] + moved[1];
        let fade = (-travel / QUANTA_IN_WINDOW).exp();
        // The motion of the frame fades along its own length, as it would in frames of a
        // quantum each, so that the sums do not depend on how a path is cut into frames:
        // this is the mean of the fade over the frame. The travel is whole quanta, and
        // with none nothing is added.
        let kept = QUANTA_IN_WINDOW * (1.0 - fade) / travel.max(1.0);
        self.sums = [0, 1].map(|i: usize| self.sums[i] * fade + moved[i] * kept);
        // A path that is longer than the count holds is as long as it holds.
        self.travel = self.travel.saturating_add(travel as u64);
        // Level sums tell no direction, as before the first quantum of either: then the
        // axis with more to send leads, so that a start along an axis scrolls at once.
        let level = self.sums[0] == self.sums[1];
        let by = if level { waiting } else { self.sums };
        let lead = if by[0] > by[1] { 0 } else { 1 };
        // The sum along an axis is multiplied by the tangent, and the other not divided
        // by it, so that no motion gives a NaN.
        let across = |axis: usize| self.sums[1 - axis];
        let limit = |axis: usize, tan: f64| tan * self.sums[axis];
        let to = home.unwrap_or(lead);
        self.sent = match self.sent {
            Sent::Undecided if self.travel < DECIDED_AFTER => Sent::Undecided,
            Sent::Undecided if across(lead) > limit(lead, t.release) => Sent::Free,
            Sent::Undecided => Sent::Only(lead),
            Sent::Only(axis) if across(axis) > limit(axis, t.release) => Sent::Free,
            Sent::Free if across(to) < limit(to, t.snap) => Sent::Only(to),
            same => same,
        };
        let sent = match self.sent {
            Sent::Undecided => [lead == 0, lead == 1],
            Sent::Only(axis) => [axis == 0, axis == 1],
            Sent::Free => [true; 2],
        };
        (sent, fade)
    }
}

/// What one frame of scrolling leaves for the next, for each axis in the order of `WHEELS`.
#[derive(Debug, Default)]
pub struct Scroll {
    last_us: Option<u64>,
    /// The high-resolution units that are not sent yet: the fraction that was cut off,
    /// and what a snap mode holds back of an axis that it does not send.
    rest: [f64; 2],
    /// The units sent that do not make a notch yet. No reset takes them: a reader of the
    /// notches stays in step with a reader of the units only while every unit that was
    /// sent counts towards a notch.
    in_notch: [i64; 2],
    /// None until the first frame of a snap mode, which starts it as the mode says.
    snap: Option<Snap>,
    /// Set when what is kept here was NaN or infinite and was reset, until the caller
    /// takes it to report the bug.
    pub healed: bool,
}

impl Scroll {
    /// As when a mode is entered: without the remainder of the motion before, and with
    /// what was sent of a notch.
    pub fn reset(&mut self) {
        *self = Scroll {
            in_notch: self.in_notch,
            healed: self.healed,
            ..Scroll::default()
        };
    }

    /// Adds the wheel events that the calibrated motion `(ux, uy)` at `t_us` makes in `mode`.
    pub fn frame(
        &mut self,
        t: &ScrollTransform,
        mode: Mode,
        t_us: u64,
        (ux, uy): (f64, f64),
        out: &mut Vec<InputEvent>,
    ) {
        if self
            .last_us
            .is_some_and(|last| t_us.saturating_sub(last) >= t.idle_us)
        {
            self.reset();
        }
        self.last_us = Some(t_us);
        // The ball rolled down scrolls down: REL_Y counts downwards and REL_WHEEL upwards.
        let moved = [ux, -uy].map(|u| u * t.units);
        let (home, snaps) = mode.axis();
        let (sent, fade) = if snaps {
            let waiting = [0, 1].map(|i: usize| (self.rest[i] + moved[i]).abs());
            let snap = self.snap.get_or_insert_with(|| Snap::start(home));
            let (sent, fade) = snap.frame(t, home, [ux, uy], waiting);
            (sent, Some(fade))
        } else {
            ([home != Some(1), home != Some(0)], None)
        };
        for (i, moved) in moved.into_iter().enumerate() {
            if !sent[i] {
                // A snap mode holds the motion back, and what is old of it fades: when
                // the axis is released, the motion that released it comes out. A frame is
                // taken whole, so what comes out depends on the frame that releases.
                if let Some(fade) = fade {
                    self.rest[i] = self.rest[i] * fade + moved;
                }
                continue;
            }
            self.rest[i] += moved;
            // All of it is taken off: what is more than an event can carry is dropped, and
            // not sent again with every frame after.
            let whole = self.rest[i].trunc();
            self.rest[i] -= whole;
            let units = whole.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            self.in_notch[i] += i64::from(units);
            let notches = self.in_notch[i] / i64::from(NOTCH);
            self.in_notch[i] -= notches * i64::from(NOTCH);
            let (low, high) = WHEELS[i];
            for (axis, value) in [(high, units), (low, notches as i32)] {
                if value != 0 {
                    out.push(InputEvent::new(EventType::RELATIVE.0, axis.0, value));
                }
            }
        }
        // A NaN or an infinity would stay in every frame after it. No valid settings or
        // motion lead there: it is a bug, which `healed` reports.
        let snap = self.snap.iter().flat_map(|snap| [snap.sums, snap.part]);
        if !snap.chain([self.rest]).flatten().all(f64::is_finite) {
            self.reset();
            self.healed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X: RelativeAxisCode = RelativeAxisCode::REL_HWHEEL;
    const X_HI: RelativeAxisCode = RelativeAxisCode::REL_HWHEEL_HI_RES;
    const Y: RelativeAxisCode = RelativeAxisCode::REL_WHEEL;
    const Y_HI: RelativeAxisCode = RelativeAxisCode::REL_WHEEL_HI_RES;

    fn config(step: f64) -> ScrollConfig {
        ScrollConfig {
            step,
            ..ScrollConfig::DEFAULT
        }
    }

    /// What the motion `u` at `t_ms` adds.
    fn frame(
        s: &mut Scroll,
        step: f64,
        mode: Mode,
        t_ms: u64,
        u: (f64, f64),
    ) -> Vec<(RelativeAxisCode, i32)> {
        send(s, &config(step), mode, t_ms, u)
    }

    /// The same under any settings.
    fn send(
        s: &mut Scroll,
        c: &ScrollConfig,
        mode: Mode,
        t_ms: u64,
        u: (f64, f64),
    ) -> Vec<(RelativeAxisCode, i32)> {
        let mut out = Vec::new();
        s.frame(&ScrollTransform::from(c), mode, t_ms * 1000, u, &mut out);
        out.iter()
            .map(|ev| {
                assert_eq!(ev.event_type(), EventType::RELATIVE);
                (RelativeAxisCode(ev.code()), ev.value())
            })
            .collect()
    }

    #[test]
    fn modes_have_the_names_that_bindings_use() {
        for mode in Mode::ALL {
            assert_eq!(Mode::from_name(mode.name()), Some(mode));
        }
        assert_eq!(Mode::from_name("scroll_y"), Some(Mode::ScrollY));
        assert_eq!(Mode::from_name("scroll_snap"), Some(Mode::ScrollSnap));
        assert_eq!(Mode::from_name("scroll_snap_x"), Some(Mode::ScrollSnapX));
        assert_eq!(Mode::from_name("scroll_snap_y"), Some(Mode::ScrollSnapY));
        assert_eq!(Mode::from_name("scroll_z"), None);
    }

    #[test]
    fn the_fraction_that_is_cut_off_goes_into_the_next_frame() {
        // 7.5 units for each count.
        let mut s = Scroll::default();
        assert_eq!(
            frame(&mut s, 16.0, Mode::Scroll, 0, (0.0, 1.0)),
            [(Y_HI, -7)]
        );
        assert_eq!(
            frame(&mut s, 16.0, Mode::Scroll, 10, (0.0, 1.0)),
            [(Y_HI, -8)]
        );
        assert_eq!(s.rest, [0.0, 0.0]);
        // Towards zero in both directions, and each axis by itself.
        let mut s = Scroll::default();
        assert_eq!(
            frame(&mut s, 16.0, Mode::Scroll, 0, (1.0, -1.0)),
            [(X_HI, 7), (Y_HI, 7)]
        );
        assert_eq!(s.rest, [0.5, 0.5]);
        assert_eq!(
            frame(&mut s, 16.0, Mode::Scroll, 10, (-3.0, 0.0)),
            [(X_HI, -22)]
        );
        assert_eq!(s.rest, [0.0, 0.5]);
    }

    #[test]
    fn a_mode_of_one_axis_drops_the_motion_of_the_other() {
        let mut s = Scroll::default();
        assert_eq!(
            frame(&mut s, 15.0, Mode::ScrollY, 0, (100.0, 2.0)),
            [(Y_HI, -16)]
        );
        assert_eq!(
            frame(&mut s, 15.0, Mode::ScrollX, 10, (2.0, 100.0)),
            [(X_HI, 16)]
        );
        assert_eq!((s.rest, s.in_notch), ([0.0, 0.0], [16, -16]));
    }

    #[test]
    fn a_notch_is_sent_for_every_120_units() {
        let mut s = Scroll::default();
        let down = |s: &mut Scroll, t_ms| frame(s, 15.0, Mode::Scroll, t_ms, (0.0, 10.0));
        assert_eq!(down(&mut s, 0), [(Y_HI, -80)]);
        assert_eq!(down(&mut s, 10), [(Y_HI, -80), (Y, -1)]);
        assert_eq!(down(&mut s, 20), [(Y_HI, -80), (Y, -1)]);
        assert_eq!(down(&mut s, 30), [(Y_HI, -80)]);
        // Back up through zero: the 80 that are left take 200 to make a notch upwards.
        assert_eq!(
            frame(&mut s, 15.0, Mode::Scroll, 40, (0.0, -25.0)),
            [(Y_HI, 200), (Y, 1)]
        );
        assert_eq!(
            frame(&mut s, 15.0, Mode::Scroll, 50, (30.0, 0.0)),
            [(X_HI, 240), (X, 2)]
        );
    }

    #[test]
    fn after_idle_ms_without_motion_the_fraction_is_gone_and_the_notch_goes_on() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let mut s = Scroll::default();
        let down = |s: &mut Scroll, t_ms| frame(s, 16.0, Mode::Scroll, t_ms, (0.0, 1.0));
        assert_eq!(down(&mut s, 1000), [(Y_HI, -7)]);
        assert_eq!(down(&mut s, 1299), [(Y_HI, -8)]);
        assert_eq!(down(&mut s, 1400), [(Y_HI, -7)]);
        // Without the half unit that was left.
        assert_eq!(down(&mut s, 1700), [(Y_HI, -7)]);
        // As when a mode is entered.
        s.reset();
        assert_eq!(down(&mut s, 1710), [(Y_HI, -7)]);
        // The 36 units that were sent still count: 90 more pass the notch.
        assert_eq!(
            frame(&mut s, 16.0, Mode::Scroll, 1720, (0.0, 12.0)),
            [(Y_HI, -90), (Y, -1)]
        );
    }

    #[test]
    fn nudges_with_idle_time_between_them_send_the_notches_that_their_units_make() {
        // written without being run, 2026-12-28; remove this line once it has passed
        // 14 counts are 112 units, which is short of a notch every time.
        let mut s = Scroll::default();
        let (mut units, mut notches) = (0, 0);
        for nudge in 1..=1000 {
            for (axis, value) in frame(&mut s, 15.0, Mode::ScrollY, nudge * 301, (0.0, 14.0)) {
                match axis {
                    Y_HI => units += value,
                    _ => notches += value,
                }
            }
        }
        assert_eq!(units, -112_000);
        assert!((units - notches * NOTCH).abs() < NOTCH, "{notches}");
    }

    #[test]
    fn over_a_long_run_the_notches_stay_within_one_of_what_the_units_make_in_every_mode() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let c = config(17.3);
        for mode in Mode::ALL {
            let r = &mut crate::random(7);
            let mut s = Scroll::default();
            // Sideways, then up and down.
            let (mut units, mut notches) = ([0i64; 2], [0i64; 2]);
            // A frame every millisecond, in every direction, and mostly to the right and up.
            for t_ms in 1..=5000 {
                let u = (r() * 60.0 - 28.0, r() * 60.0 - 31.0);
                for (axis, value) in send(&mut s, &c, mode, t_ms, u) {
                    let value = i64::from(value);
                    match axis {
                        X_HI => units[0] += value,
                        Y_HI => units[1] += value,
                        X => notches[0] += value,
                        _ => notches[1] += value,
                    }
                }
            }
            assert_ne!(units, [0, 0], "{mode:?}");
            for (units, notches) in units.into_iter().zip(notches) {
                let apart = units - notches * i64::from(NOTCH);
                assert!(
                    apart.abs() < i64::from(NOTCH),
                    "{mode:?}: {units} {notches}"
                );
            }
        }
    }

    #[test]
    fn extreme_steps_and_motions_leave_numbers() {
        // The most that a frame can carry: every count of an i32 at the largest calibration.
        let huge = f64::from(i32::MAX) * 1e12;
        for step in [0.01, 15.0, 1e6] {
            let mut s = Scroll::default();
            for (t_ms, u) in [(huge, -huge), (-huge, huge), (1.0, 1.0), (huge, huge)]
                .into_iter()
                .cycle()
                .take(1000)
                .enumerate()
            {
                let events = frame(&mut s, step, Mode::Scroll, t_ms as u64, u);
                assert!(events.len() <= 4, "{events:?}");
                assert!(s.rest.iter().all(|rest| rest.is_finite()), "{s:?}");
            }
        }
        let mut s = Scroll::default();
        assert_eq!(
            frame(&mut s, 0.01, Mode::Scroll, 0, (0.0, 1.0)),
            [(Y_HI, -12000), (Y, -100)]
        );
        assert_eq!(
            frame(&mut s, 0.01, Mode::Scroll, 10, (huge, 0.0)),
            [(X_HI, i32::MAX), (X, i32::MAX / 120)]
        );
        let mut s = Scroll::default();
        assert!(frame(&mut s, 1e6, Mode::Scroll, 0, (1.0, 1.0)).is_empty());
        assert_eq!(s.rest, [0.00012, -0.00012]);
    }

    #[test]
    fn what_an_event_cannot_carry_is_dropped_and_not_sent_later() {
        let huge = f64::from(i32::MAX) * 1e12;
        let mut s = Scroll::default();
        assert_eq!(
            frame(&mut s, 0.01, Mode::Scroll, 0, (huge, 0.0)),
            [(X_HI, i32::MAX), (X, i32::MAX / 120)]
        );
        assert_eq!(s.rest, [0.0, 0.0]);
        // A count is 12000 units, on top of the 7 that the most of an event left in a notch.
        assert_eq!(
            frame(&mut s, 0.01, Mode::Scroll, 10, (1.0, 0.0)),
            [(X_HI, 12000), (X, 100)]
        );
        assert_eq!(s.in_notch, [7, 0]);
    }

    #[test]
    fn a_state_that_is_no_number_starts_again_after_one_frame() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut s = Scroll {
                rest: [bad, 0.0],
                ..Scroll::default()
            };
            frame(&mut s, 16.0, Mode::Scroll, 0, (1.0, 1.0));
            assert!(s.healed, "{bad}");
            assert_eq!(
                frame(&mut s, 16.0, Mode::Scroll, 10, (1.0, -1.0)),
                [(X_HI, 7), (Y_HI, 7)],
                "{bad}"
            );
            let mut run = Run::new(Mode::ScrollSnapY);
            run.until(Sent::Free, (1.0, 0.0));
            run.s.snap.as_mut().unwrap().sums = [bad; 2];
            run.feed((1.0, 0.0));
            assert!(run.s.healed, "{bad}");
            // As when the mode is entered: on its axis.
            assert_eq!(run.feed((1.0, 1.0)), [0, -8], "{bad}");
            assert_eq!(run.sent(), Sent::Only(1), "{bad}");
        }
    }

    /// A snap mode that gets a frame every 10 ms. Its window is 16 counts, so that the
    /// direction counts the motion in quanta of one count. A count is 8 units.
    struct Run {
        s: Scroll,
        c: ScrollConfig,
        mode: Mode,
        t_ms: u64,
    }

    impl Run {
        fn new(mode: Mode) -> Run {
            let c = ScrollConfig {
                window: 16.0,
                ..ScrollConfig::DEFAULT
            };
            Run {
                s: Scroll::default(),
                c,
                mode,
                t_ms: 0,
            }
        }

        /// The high-resolution units that the motion `u` sends sideways, and upwards.
        fn feed(&mut self, u: (f64, f64)) -> [i32; 2] {
            self.t_ms += 10;
            let events = send(&mut self.s, &self.c, self.mode, self.t_ms, u);
            [X_HI, Y_HI].map(|axis| {
                let of_axis = events.iter().filter(|ev| ev.0 == axis);
                of_axis.map(|ev| ev.1).sum()
            })
        }

        /// What the motion `u` sends when it comes `n` times.
        fn repeat(&mut self, n: usize, u: (f64, f64)) -> [i32; 2] {
            let mut all = [0; 2];
            for _ in 0..n {
                let units = self.feed(u);
                all = [all[0] + units[0], all[1] + units[1]];
            }
            all
        }

        /// Feeds the motion `u` until the mode sends `sent`. Returns how many frames
        /// that took, and what the last of them sent.
        fn until(&mut self, sent: Sent, u: (f64, f64)) -> (i32, [i32; 2]) {
            for frames in 1..1000 {
                let units = self.feed(u);
                if self.sent() == sent {
                    return (frames, units);
                }
            }
            panic!("{u:?} does not bring {:?} to {sent:?}", self.mode);
        }

        fn sent(&self) -> Sent {
            self.s.snap.as_ref().unwrap().sent
        }
    }

    #[test]
    fn a_snap_mode_sends_one_axis_while_the_motion_is_mostly_along_it() {
        // 14 degrees from the axis.
        for mode in [Mode::ScrollSnapY, Mode::ScrollSnap] {
            let mut run = Run::new(mode);
            assert_eq!(run.repeat(50, (1.0, 4.0)), [0, -1600], "{mode:?}");
            assert_eq!(run.sent(), Sent::Only(1), "{mode:?}");
        }
        let mut run = Run::new(Mode::ScrollSnapX);
        assert_eq!(run.repeat(50, (-4.0, 1.0)), [-1600, 0]);
    }

    #[test]
    fn motion_that_stays_off_the_axis_releases_it_and_sooner_when_it_is_further_off() {
        // The length of the path until both axes are sent.
        let path = |u: (f64, f64)| {
            let (frames, _) = Run::new(Mode::ScrollSnapY).until(Sent::Free, u);
            f64::from(frames) * u.0.hypot(u.1)
        };
        let (sideways, diagonal) = (path((1.0, 0.0)), path((1.0, 1.0)));
        assert!(sideways < diagonal, "{sideways} {diagonal}");
        assert!(path((4.0, 1.0)) < diagonal);
        // From then on the sideways motion is sent as it comes.
        let mut run = Run::new(Mode::ScrollSnapY);
        run.until(Sent::Free, (1.0, 0.0));
        assert_eq!(run.feed((1.0, 0.0)), [8, 0]);
    }

    #[test]
    fn a_snapped_axis_holds_as_long_however_the_path_is_cut_into_frames() {
        // written without being run, 2026-12-28; remove this line once it has passed
        // 960 counts down in frames of `per_frame`, then a count sideways in each frame:
        // how many of those it takes until one scrolls sideways.
        let held = |per_frame: u32| {
            let mut run = Run::new(Mode::ScrollSnapY);
            run.c = ScrollConfig::DEFAULT;
            run.repeat(960 / per_frame as usize, (0.0, f64::from(per_frame)));
            (1..1000).find(|_| run.feed((1.0, 0.0))[0] != 0)
        };
        // At the default window a quantum is 1.875 counts. The axis is released once the
        // sideways sum is more than tan 35 degrees of the other, after 16 * ln(1 + tan 35)
        // = 8.49 quanta: with the ninth, which the 17th count makes. No cut needs a
        // tolerance: a sum of a full window stays one along its axis.
        for per_frame in [1, 8, 30, 120, 960] {
            assert_eq!(held(per_frame), Some(17), "{per_frame}");
        }
    }

    #[test]
    fn after_a_release_motion_that_stays_along_an_axis_snaps_again() {
        // `until` fails when the motion does not bring the mode there.
        let mut run = Run::new(Mode::ScrollSnapY);
        run.until(Sent::Free, (1.0, 0.0));
        run.until(Sent::Only(1), (0.0, 1.0));
        assert_eq!(run.feed((1.0, 0.0)), [0, 0]);
        // Without an axis of its own, to the axis that the motion is along.
        let mut run = Run::new(Mode::ScrollSnap);
        run.until(Sent::Free, (1.0, 1.0));
        run.until(Sent::Only(1), (0.0, 1.0));
        run.until(Sent::Free, (1.0, 0.0));
        run.until(Sent::Only(0), (1.0, 0.0));
    }

    #[test]
    fn after_idle_ms_without_motion_a_snap_mode_starts_again() {
        let mut run = Run::new(Mode::ScrollSnapY);
        run.until(Sent::Free, (1.0, 0.0));
        run.t_ms += 300;
        assert_eq!(run.feed((1.0, 0.0)), [0, 0]);
        assert_eq!(run.sent(), Sent::Only(1));
        let mut run = Run::new(Mode::ScrollSnap);
        run.until(Sent::Free, (1.0, 1.0));
        run.t_ms += 300;
        assert_eq!(run.feed((0.0, 1.0)), [0, -8]);
        assert_eq!(run.sent(), Sent::Undecided);
    }

    #[test]
    fn the_direction_of_the_first_motion_does_not_decide() {
        let mut run = Run::new(Mode::ScrollSnapY);
        assert_eq!(run.feed((2.0, 0.0)), [0, 0]);
        assert_eq!(run.repeat(10, (0.0, 1.0)), [0, -80]);
        assert_eq!(run.sent(), Sent::Only(1));
        // Without an axis of its own: a count or two sideways, and then down.
        for sideways in [1, 2] {
            let mut run = Run::new(Mode::ScrollSnap);
            run.repeat(sideways, (1.0, 0.0));
            run.repeat(20, (0.0, 1.0));
            assert_eq!(run.sent(), Sent::Only(1), "{sideways}");
        }
    }

    #[test]
    fn a_snap_mode_sends_on_its_axis_what_the_mode_of_that_axis_sends() {
        let c = Run::new(Mode::ScrollSnapY).c;
        let (mut snap, mut plain) = (Scroll::default(), Scroll::default());
        let (mut t_ms, mut released) = (0, false);
        // Down, then mostly sideways, which releases, then down again.
        for (frames, u) in [(30, (0.5, 3.3)), (20, (3.0, 1.1)), (60, (0.0, 2.7))] {
            for _ in 0..frames {
                t_ms += 10;
                let mut events = send(&mut snap, &c, Mode::ScrollSnapY, t_ms, u);
                let all = events.len();
                events.retain(|ev| [Y, Y_HI].contains(&ev.0));
                released |= events.len() < all;
                let expected = send(&mut plain, &c, Mode::ScrollY, t_ms, u);
                assert_eq!(events, expected, "{t_ms}");
            }
        }
        assert!(released);
        assert_eq!(snap.snap.unwrap().sent, Sent::Only(1));
    }

    #[test]
    fn a_snap_mode_without_an_axis_takes_the_axis_that_the_motion_starts_on() {
        let mut run = Run::new(Mode::ScrollSnap);
        assert_eq!(run.repeat(5, (0.0, 1.0)), [0, -40]);
        assert_eq!(run.sent(), Sent::Only(1));
        let mut run = Run::new(Mode::ScrollSnap);
        assert_eq!(run.repeat(5, (1.0, 0.0)), [40, 0]);
        assert_eq!(run.sent(), Sent::Only(0));
        // At 45 degrees it takes neither, and sends what it held back until it knew.
        let mut run = Run::new(Mode::ScrollSnap);
        assert_eq!(run.feed((1.0, 1.0)), [0, -8]);
        assert_eq!(run.sent(), Sent::Undecided);
        assert_eq!(run.feed((1.0, 1.0)), [16, -8]);
        assert_eq!(run.sent(), Sent::Free);
    }

    #[test]
    fn a_snap_mode_without_an_axis_scrolls_from_the_first_count_as_the_mode_of_the_axis() {
        // At the default window, where the first counts make no quantum for the direction.
        let c = ScrollConfig::DEFAULT;
        for (plain, u, first) in [
            (Mode::ScrollX, (1.0, 0.0), (X_HI, 8)),
            (Mode::ScrollY, (0.0, 1.0), (Y_HI, -8)),
        ] {
            let (mut snap, mut axis) = (Scroll::default(), Scroll::default());
            assert_eq!(send(&mut snap, &c, Mode::ScrollSnap, 0, u), [first]);
            send(&mut axis, &c, plain, 0, u);
            for t_ms in 1..40 {
                let events = send(&mut snap, &c, Mode::ScrollSnap, t_ms, u);
                assert_eq!(events, send(&mut axis, &c, plain, t_ms, u), "{t_ms}");
            }
        }
    }

    #[test]
    fn a_jitter_of_one_count_that_cancels_itself_does_not_release_at_the_default_window() {
        for down in [0.0, 2.0] {
            let mut run = Run::new(Mode::ScrollSnapY);
            // At the default window, whose quantum is more than a count.
            run.c = ScrollConfig::DEFAULT;
            for _ in 0..5000 {
                let (right, left) = (run.feed((1.0, down)), run.feed((-1.0, down)));
                assert_eq!((right[0], left[0]), (0, 0), "{down}");
            }
            assert_eq!(run.sent(), Sent::Only(1), "{down}");
        }
    }

    #[test]
    fn a_released_axis_sends_its_recent_motion_and_not_its_old() {
        // A long way down, then sideways until that releases: the frames it takes, and
        // what the last of them sends sideways. `old` is sideways motion before it all.
        let released = |old: f64| {
            let mut run = Run::new(Mode::ScrollSnapY);
            assert_eq!(run.feed((old, 0.0)), [0, 0]);
            run.repeat(200, (0.0, 1.0));
            let (frames, units) = run.until(Sent::Free, (1.0, 0.0));
            (frames, units[0])
        };
        let (frames, units) = released(0.0);
        // More than the 8 units of the last frame, and less than those of all: the first
        // of them have faded in part.
        assert!(8 < units && units < 8 * frames, "{units} in {frames}");
        assert_eq!(released(2.0), (frames, units));
    }

    #[test]
    fn the_axis_that_a_mode_of_the_other_releases_sends_what_it_held_back_downwards() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let mut run = Run::new(Mode::ScrollSnapX);
        assert_eq!(run.repeat(20, (1.0, 0.0)), [160, 0]);
        let (frames, units) = run.until(Sent::Free, (0.0, 1.0));
        // Downwards, more than the 8 units of the last frame and less than those of all.
        assert!(
            -8 * frames < units[1] && units[1] < -8,
            "{units:?} in {frames}"
        );
        assert_eq!(units[0], 0);
        // From then on as the motion comes.
        assert_eq!(run.feed((0.0, 1.0)), [0, -8]);
    }

    #[test]
    fn extreme_windows_angles_and_motions_leave_numbers() {
        let huge = f64::from(i32::MAX) * 1e12;
        let motions = [(huge, -huge), (-huge, huge), (1.0, 1.0), (huge, huge)];
        for (window, snap_angle, release_angle) in [
            (1.0, 1e-9, 2e-9),
            (1.0, 44.999998, 44.999999),
            (1e6, 1e-9, 44.999999),
            (1e6, 15.0, 35.0),
        ] {
            let c = ScrollConfig {
                window,
                snap_angle,
                release_angle,
                ..ScrollConfig::DEFAULT
            };
            for mode in [Mode::ScrollSnap, Mode::ScrollSnapX, Mode::ScrollSnapY] {
                let mut s = Scroll::default();
                for (t_ms, u) in motions.into_iter().cycle().take(1000).enumerate() {
                    let events = send(&mut s, &c, mode, t_ms as u64, u);
                    assert!(events.len() <= 4, "{events:?}");
                    // Still there: nothing had to be reset for being NaN or infinite.
                    let snap = s.snap.as_ref().unwrap();
                    let numbers = [s.rest, snap.sums, snap.part];
                    let finite = numbers.as_flattened().iter().all(|x| x.is_finite());
                    assert!(finite, "{s:?}");
                }
            }
        }
    }
}
