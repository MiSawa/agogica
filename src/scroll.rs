use evdev::{EventType, InputEvent, RelativeAxisCode};

/// What a key can put in force: while it is, the motion goes to it and not to the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Scrolls on both axes.
    Scroll,
    /// Scrolls sideways only, and drops the vertical motion.
    ScrollX,
    /// Scrolls up and down only, and drops the horizontal motion.
    ScrollY,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Scroll, Mode::ScrollX, Mode::ScrollY];

    /// As a binding names it.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Scroll => "scroll",
            Mode::ScrollX => "scroll_x",
            Mode::ScrollY => "scroll_y",
        }
    }

    pub fn from_name(name: &str) -> Option<Mode> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

/// `[scroll]` as it is written. `config` reads and writes it as TOML.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollConfig {
    /// The calibrated counts that make one notch of a wheel.
    pub step: f64,
    /// Without motion for this long, scrolling starts again as when the mode was entered.
    pub idle_ms: u32,
}

impl ScrollConfig {
    /// Every key at its default, as without `[scroll]`.
    pub const DEFAULT: ScrollConfig = ScrollConfig {
        step: 15.0,
        idle_ms: 300,
    };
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

/// What one frame of scrolling leaves for the next, for each axis in the order of `WHEELS`.
#[derive(Debug, Default)]
pub struct Scroll {
    last_us: Option<u64>,
    /// The high-resolution units that are not sent yet: the fraction that was cut off.
    rest: [f64; 2],
    /// The units sent that do not make a notch yet.
    in_notch: [i64; 2],
}

impl Scroll {
    /// As when a mode is entered: nothing is left of the motion before.
    pub fn reset(&mut self) {
        *self = Scroll::default();
    }

    /// Adds the wheel events that the calibrated motion `(ux, uy)` at `t_us` makes in `mode`.
    pub fn frame(
        &mut self,
        c: &ScrollConfig,
        mode: Mode,
        t_us: u64,
        (ux, uy): (f64, f64),
        out: &mut Vec<InputEvent>,
    ) {
        let idle_us = u64::from(c.idle_ms) * 1000;
        if self
            .last_us
            .is_some_and(|last| t_us.saturating_sub(last) >= idle_us)
        {
            self.reset();
        }
        self.last_us = Some(t_us);
        // The ball rolled down scrolls down: REL_Y counts downwards and REL_WHEEL upwards.
        let axes = [(ux, mode != Mode::ScrollY), (-uy, mode != Mode::ScrollX)];
        for (i, (u, scrolls)) in axes.into_iter().enumerate() {
            if !scrolls {
                continue;
            }
            self.rest[i] += u * f64::from(NOTCH) / c.step;
            // What is sent is what is taken off, also when the motion is more than an
            // event can carry, so that the rest stays a number.
            let units = self.rest[i].trunc().clamp(i32::MIN as f64, i32::MAX as f64);
            self.rest[i] -= units;
            self.in_notch[i] += units as i64;
            let notches = self.in_notch[i] / i64::from(NOTCH);
            self.in_notch[i] -= notches * i64::from(NOTCH);
            let (low, high) = WHEELS[i];
            for (axis, value) in [(high, units as i32), (low, notches as i32)] {
                if value != 0 {
                    out.push(InputEvent::new(EventType::RELATIVE.0, axis.0, value));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // written without being run, 2026-12-27; remove this line once it has passed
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
        let mut out = Vec::new();
        s.frame(&config(step), mode, t_ms * 1000, u, &mut out);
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
    fn after_idle_ms_without_motion_scrolling_starts_from_nothing() {
        let mut s = Scroll::default();
        let down = |s: &mut Scroll, t_ms| frame(s, 16.0, Mode::Scroll, t_ms, (0.0, 1.0));
        assert_eq!(down(&mut s, 1000), [(Y_HI, -7)]);
        assert_eq!(down(&mut s, 1299), [(Y_HI, -8)]);
        assert_eq!(down(&mut s, 1400), [(Y_HI, -7)]);
        assert_eq!(down(&mut s, 1700), [(Y_HI, -7)]);
        assert_eq!((s.rest, s.in_notch), ([0.0, -0.5], [0, -7]));
        // As does entering a mode.
        s.reset();
        assert_eq!(down(&mut s, 1710), [(Y_HI, -7)]);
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
}
