use crate::curve::Curve;

/// The settings as they are written. `PointerTransform` is what a frame uses, and
/// `config` reads and writes them as TOML.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerConfig {
    pub sens: f64,
    pub sens_x: f64,
    pub sens_y: f64,
    pub calib: f64,
    pub calib_x: f64,
    pub calib_y: f64,
    /// Degrees, clockwise on screen (evdev y points down).
    pub angle_x: f64,
    pub angle_y: f64,
    pub curve: Curve,
}

impl PointerConfig {
    /// Every key at its default, as without `[pointer]`.
    pub const DEFAULT: PointerConfig = PointerConfig {
        sens: 1.0,
        sens_x: 1.0,
        sens_y: 1.0,
        calib: 1.0,
        calib_x: 1.0,
        calib_y: 1.0,
        angle_x: 0.0,
        angle_y: 0.0,
        curve: Curve::Identity,
    };
}

#[cfg(test)]
impl PointerConfig {
    pub fn linear(sens: f64, accel: f64, offset: f64, cap: Option<f64>) -> PointerConfig {
        PointerConfig {
            sens,
            curve: Curve::Linear { accel, offset, cap },
            ..Self::DEFAULT
        }
    }

    pub fn example_trackball() -> PointerConfig {
        Self::linear(0.12, 0.6, 1.6, Some(10.0))
    }
}

/// The time between two frames counts as no less and no more than this: 0.1 ms and 100 ms.
const MIN_DT_US: u64 = 100;
const MAX_DT_US: u64 = 100_000;

/// What a frame needs of a `PointerConfig`, worked out once, so that a frame costs no sin or cos.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerTransform {
    /// Turns each axis, then scales it by its calibration: in row order.
    calibrate: [f64; 4],
    /// `sens * sens_x` and `sens * sens_y`.
    sens: (f64, f64),
    curve: Curve,
}

impl From<&PointerConfig> for PointerTransform {
    fn from(c: &PointerConfig) -> Self {
        let (ax, ay) = (c.angle_x.to_radians(), c.angle_y.to_radians());
        let (x, y) = (c.calib * c.calib_x, c.calib * c.calib_y);
        PointerTransform {
            calibrate: [x * ax.cos(), -x * ay.sin(), y * ax.sin(), y * ay.cos()],
            sens: (c.sens * c.sens_x, c.sens * c.sens_y),
            curve: c.curve.clone(),
        }
    }
}

impl PointerTransform {
    /// The motion `(dx, dy)` turned and calibrated. It is what the curve reads the speed of
    /// and multiplies, and what a mode gets when it takes the motion from the pointer.
    pub fn calibrated(&self, dx: f64, dy: f64) -> (f64, f64) {
        let [xx, xy, yx, yy] = self.calibrate;
        (xx * dx + xy * dy, yx * dx + yy * dy)
    }

    /// What the motion `(dx, dy)` over `dt` ms becomes, before rounding.
    fn motion(&self, dt: f64, dx: f64, dy: f64) -> (f64, f64) {
        let (ux, uy) = self.calibrated(dx, dy);
        let m = self.curve.multiplier(ux.hypot(uy) / dt);
        (self.sens.0 * ux * m, self.sens.1 * uy * m)
    }
}

/// What one frame leaves for the next: when it was, and what rounding cut off.
#[derive(Debug, Default)]
pub struct Accelerator {
    last_us: Option<u64>,
    carry: (f64, f64),
    /// Set when what rounding cut off was no number and was dropped, until the caller
    /// takes it to tell of the bug.
    pub healed: bool,
}

impl Accelerator {
    /// Makes the next frame count as the first, which has no interval to measure.
    pub fn reset_timing(&mut self) {
        self.last_us = None;
    }

    pub fn frame(&mut self, t: &PointerTransform, t_us: u64, dx: i32, dy: i32) -> (i32, i32) {
        if dx == 0 && dy == 0 {
            return (0, 0);
        }
        let dt_us = match self.last_us {
            None => MAX_DT_US,
            Some(last) => t_us.saturating_sub(last).clamp(MIN_DT_US, MAX_DT_US),
        };
        self.last_us = Some(t_us);
        let (x, y) = t.motion(dt_us as f64 / 1000.0, dx as f64, dy as f64);
        let exact = (x + self.carry.0, y + self.carry.1);
        let out = (exact.0.round(), exact.1.round());
        // A remainder that is no number would make every frame after it none. No valid
        // settings or motion lead there: it is a bug, which `healed` tells.
        let rest = (exact.0 - out.0, exact.1 - out.1);
        let finite = rest.0.is_finite() && rest.1.is_finite();
        self.carry = if finite { rest } else { (0.0, 0.0) };
        self.healed |= !finite;
        (out.0 as i32, out.1 as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeviceConfig;

    const FLAT: PointerConfig = PointerConfig::DEFAULT;

    fn transform(c: PointerConfig) -> PointerTransform {
        PointerTransform::from(&c)
    }

    fn example_trackball() -> PointerTransform {
        transform(PointerConfig::example_trackball())
    }

    /// The first frame of `d`, which takes the longest interval.
    fn first(c: PointerConfig, d: (i32, i32)) -> (i32, i32) {
        Accelerator::default().frame(&transform(c), 1_000_000, d.0, d.1)
    }

    /// One frame of `d` 1 ms after a first frame, which only starts the clock.
    fn after_1ms(c: PointerConfig, d: (i32, i32)) -> (i32, i32) {
        let s = transform(c);
        let mut a = Accelerator::default();
        a.frame(&s, 1_000_000, 1, 1);
        a.carry = (0.0, 0.0);
        a.frame(&s, 1_001_000, d.0, d.1)
    }

    /// The sum of 1000 frames of `d`, 10 ms apart.
    fn total(s: &PointerTransform, d: (i32, i32)) -> (i32, i32) {
        let mut a = Accelerator::default();
        (0..1000u64).fold((0, 0), |sum, i| {
            let (x, y) = a.frame(s, 10_000 + i * 10_000, d.0, d.1);
            (sum.0 + x, sum.1 + y)
        })
    }

    #[test]
    fn a_carry_that_is_no_number_is_gone_after_one_frame() {
        let t = transform(FLAT);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut a = Accelerator {
                carry: (bad, bad),
                ..Accelerator::default()
            };
            a.frame(&t, 1_000_000, 1, 1);
            assert_eq!((a.carry, a.healed), ((0.0, 0.0), true), "{bad}");
            assert_eq!(a.frame(&t, 1_010_000, 3, -4), (3, -4), "{bad}");
        }
        let mut a = Accelerator::default();
        a.frame(&t, 1_000_000, i32::MAX, i32::MIN);
        assert!(!a.healed);
    }

    #[test]
    fn carry_keeps_slow_motion_totals() {
        let (sx, sy) = total(&example_trackball(), (1, -1));
        assert!((sx - 120).abs() <= 1, "x total {sx}");
        assert!((sy + 120).abs() <= 1, "y total {sy}");
    }

    #[test]
    fn carry_keeps_the_angle_in_slow_motion() {
        let (sx, sy) = total(
            &transform(PointerConfig {
                angle_x: 10.0,
                angle_y: 10.0,
                ..FLAT
            }),
            (1, 0),
        );
        assert!((sx - 985).abs() <= 1, "x total {sx}");
        assert!((sy - 174).abs() <= 1, "y total {sy}");
    }

    #[test]
    fn axis_factors_scale_each_axis_after_the_curve() {
        assert_eq!(
            first(
                PointerConfig {
                    sens_x: 2.0,
                    sens_y: 0.5,
                    ..FLAT
                },
                (10, 10)
            ),
            (20, 5)
        );
    }

    #[test]
    fn positive_angles_turn_the_motion_clockwise_on_screen() {
        let quarter = || PointerConfig {
            angle_x: 90.0,
            angle_y: 90.0,
            ..FLAT
        };
        assert_eq!(first(quarter(), (10, 0)), (0, 10));
        assert_eq!(first(quarter(), (0, 10)), (-10, 0));
        assert_eq!(
            first(
                PointerConfig {
                    angle_x: 180.0,
                    angle_y: 180.0,
                    ..FLAT
                },
                (10, -4)
            ),
            (-10, 4)
        );
    }

    #[test]
    fn each_angle_turns_only_its_own_axis() {
        let x = || PointerConfig {
            angle_x: 30.0,
            ..FLAT
        };
        assert_eq!(first(x(), (100, 0)), (87, 50));
        assert_eq!(first(x(), (0, 100)), (0, 100));
        let y = || PointerConfig {
            angle_y: -30.0,
            ..FLAT
        };
        assert_eq!(first(y(), (100, 0)), (100, 0));
        assert_eq!(first(y(), (0, 100)), (50, 87));
    }

    #[test]
    fn the_axis_factors_come_after_the_turn() {
        let s = || PointerConfig {
            angle_x: 90.0,
            angle_y: 90.0,
            sens_x: 2.0,
            sens_y: 0.5,
            ..FLAT
        };
        assert_eq!(first(s(), (10, 0)), (0, 5));
        assert_eq!(first(s(), (0, 10)), (-20, 0));
    }

    /// Gain 1 up to 1 count/ms, 2 from 1.5: at 10 the output speed is
    /// 1.5 + 0.5^2 + 2 * (10 - 1.5) = 18.75.
    fn capped() -> PointerConfig {
        PointerConfig::linear(1.0, 1.0, 1.0, Some(2.0))
    }

    #[test]
    fn calibration_scales_the_turned_axes() {
        let s = || PointerConfig {
            calib_y: 0.5,
            angle_x: 90.0,
            angle_y: 90.0,
            ..capped()
        };
        // Turned onto x, which counts in full: 10 counts/ms.
        assert_eq!(after_1ms(s(), (0, 10)), (-19, 0));
        // Turned onto y, which counts half: 5 counts/ms, which the curve takes to 8.75.
        assert_eq!(after_1ms(s(), (10, 0)), (0, 9));
    }

    /// A stream of numbers in [0, 1) that is the same on every run.
    fn random(seed: u64) -> impl FnMut() -> f64 {
        let mut state = seed;
        move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    fn random_curve(r: &mut impl FnMut() -> f64) -> Curve {
        match (r() * 3.0) as u32 {
            0 => Curve::Identity,
            1 => Curve::Linear {
                accel: r() * 2.0,
                offset: r() * 5.0,
                cap: (r() < 0.5).then(|| 1.0 + r() * 10.0),
            },
            _ => {
                let mut points = vec![0.0];
                for _ in 0..1 + (r() * 6.0) as usize {
                    points.push(points[points.len() - 1] + r() * 8.0);
                }
                let step = 0.2 + r() * 5.0;
                Curve::Lut { step, points }
            }
        }
    }

    /// The matrix of the angles alone, in row order.
    fn turn(c: &PointerConfig) -> [f64; 4] {
        let (ax, ay) = (c.angle_x.to_radians(), c.angle_y.to_radians());
        [ax.cos(), -ay.sin(), ax.sin(), ay.cos()]
    }

    #[test]
    fn calibration_scales_the_motion_as_well_as_the_speed() {
        let r = &mut random(2);
        for _ in 0..2000 {
            let c = PointerConfig {
                sens: 0.05 + r() * 4.0,
                sens_x: 0.2 + r() * 3.0,
                sens_y: 0.2 + r() * 3.0,
                calib: 0.1 + r() * 4.0,
                calib_x: 0.1 + r() * 4.0,
                calib_y: 0.1 + r() * 4.0,
                angle_x: r() * 40.0 - 20.0,
                angle_y: r() * 40.0 - 20.0,
                curve: random_curve(r),
            };
            let (dt, dx, dy) = (0.1 + r() * 20.0, r() * 80.0 - 40.0, r() * 80.0 - 40.0);
            // sens S W d f(v)/v, with W = D R.
            let [xx, xy, yx, yy] = turn(&c);
            let wx = c.calib * c.calib_x * (xx * dx + xy * dy);
            let wy = c.calib * c.calib_y * (yx * dx + yy * dy);
            let v = wx.hypot(wy) / dt;
            let gain = c.curve.output_speed(v) / v;
            let expected = (c.sens * c.sens_x * wx * gain, c.sens * c.sens_y * wy * gain);
            let (x, y) = transform(c.clone()).motion(dt, dx, dy);
            let tolerance = 1e-9 * (1.0 + expected.0.hypot(expected.1));
            assert!(
                (x - expected.0).abs() <= tolerance && (y - expected.1).abs() <= tolerance,
                "{c:?}: ({x}, {y}) for {expected:?}"
            );
        }
    }

    #[test]
    fn with_equal_axis_factors_the_output_speed_is_sens_times_the_curve_in_every_direction() {
        let c = PointerConfig {
            calib: 0.5,
            calib_x: 3.0,
            calib_y: 0.25,
            ..PointerConfig::linear(0.7, 1.0, 1.0, Some(2.0))
        };
        let speed = 0.7 * c.curve.output_speed(10.0);
        let t = transform(c);
        for degrees in (0..360).step_by(15) {
            let (sin, cos) = (degrees as f64).to_radians().sin_cos();
            // Counts that the calibration brings to 10 units in this direction: the same
            // speed, 10 units/ms, from 6.67 counts on x and from 80 on y.
            let (x, y) = t.motion(1.0, 10.0 * cos / 1.5, 10.0 * sin / 0.125);
            assert!((x.hypot(y) - speed).abs() < 1e-9, "{degrees}: {x} {y}");
            // And along the calibrated direction.
            assert!((x - speed * cos).abs() < 1e-9 && (y - speed * sin).abs() < 1e-9);
        }
    }

    #[test]
    fn a_device_with_nothing_configured_passes_its_counts_through() {
        let nothing = DeviceConfig::from_table(&toml::Table::new()).unwrap();
        let t = transform(nothing.pointer);
        let r = &mut random(3);
        let mut frames: Vec<(i32, i32)> = (0..20_000)
            .map(|_| ((r() * 4001.0) as i32 - 2000, (r() * 4001.0) as i32 - 2000))
            .collect();
        frames.extend([(i32::MAX, i32::MIN), (i32::MIN, 1), (0, -1), (1, 0)]);
        let mut a = Accelerator::default();
        let mut t_us = 0u64;
        for (i, (dx, dy)) in frames.into_iter().enumerate() {
            // Also no time at all between two frames, and a clock that runs backwards.
            t_us = match i % 7 {
                0 => t_us,
                1 => t_us.saturating_sub(500),
                _ => t_us + (r() * r() * 300_000.0) as u64,
            };
            assert_eq!(a.frame(&t, t_us, dx, dy), (dx, dy));
        }
    }

    #[test]
    fn the_curve_reads_the_speed_of_the_turned_motion() {
        // (10, 10) becomes (7.07, 17.07), 18.48 long, and the multiplier is 1 + speed.
        let s = PointerConfig {
            angle_x: 45.0,
            ..PointerConfig::linear(1.0, 1.0, 0.0, None)
        };
        assert_eq!(after_1ms(s, (10, 10)), (138, 333));
    }

    #[test]
    fn sens_does_not_change_the_speed_the_curve_reads() {
        let s = PointerConfig {
            sens_x: 3.0,
            ..PointerConfig::linear(2.0, 1.0, 0.0, None)
        };
        assert_eq!(after_1ms(s, (3, 4)), (3 * 6 * 6, 4 * 6 * 2));
    }

    #[test]
    fn first_frame_uses_the_longest_interval() {
        assert_eq!(
            Accelerator::default().frame(&example_trackball(), 123_456_789, 5, 0),
            (1, 0)
        );
    }

    #[test]
    fn fast_frame_is_near_the_curve() {
        let s = example_trackball();
        let mut a = Accelerator::default();
        a.frame(&s, 1_000_000, 1, 0);
        let (x, _) = a.frame(&s, 1_001_000, 50, 0);
        assert!((53..=55).contains(&x), "{x}");
    }

    #[test]
    fn frames_closer_than_the_minimum_interval_stay_bounded() {
        let s = example_trackball();
        let mut a = Accelerator::default();
        a.frame(&s, 1_000_000, 1, 0);
        let (x, y) = a.frame(&s, 1_000_020, 10, 10);
        let max_gain = 1.2;
        let bound = (10.0_f64 * max_gain).ceil() as i32 + 1;
        assert!(x.abs() <= bound && y.abs() <= bound, "{x} {y}");
        let (x, _) = a.frame(&s, 1_000_020, 10, 0);
        assert!(x.abs() <= bound);
        let (x, _) = a.frame(&s, 999_000, 10, 0);
        assert!(x.abs() <= bound);
    }

    #[test]
    fn long_idle_is_clamped() {
        let s = example_trackball();
        let mut a = Accelerator::default();
        a.frame(&s, 1_000_000, 1, 0);
        let (x, _) = a.frame(&s, 11_000_000, 10, 0);
        assert_eq!(x, 1);
    }

    #[test]
    fn frames_without_motion_do_not_touch_timing() {
        let s = example_trackball();
        let mut a = Accelerator::default();
        a.frame(&s, 1_000_000, 1, 0);
        assert_eq!(a.frame(&s, 1_900_000, 0, 0), (0, 0));
        let (x, _) = a.frame(&s, 1_901_000, 10, 0);
        assert_eq!(x, 1);
    }

    #[test]
    fn settings_that_would_make_the_carry_nan_are_rejected() {
        let parse = |pointer: &str| {
            DeviceConfig::from_table(&format!("[pointer]\n{pointer}").parse().unwrap())
        };
        for src in [
            "mode='linear'\nsens=1\naccel=1e308\noffset=0",
            "mode='lut'\nsens=1\nstep=1\npoints=[0,1e308]",
            "mode='lut'\nsens=1\nstep=5e-324\npoints=[0,1]",
        ] {
            assert!(parse(src).is_err(), "accepted {src:?}");
        }
        for src in [
            "mode='linear'\nsens=1e6\naccel=1e6\noffset=0\nsens_x=1e6\nsens_y=1e6\ncalib=1e6\ncalib_x=1e6\ncalib_y=1e6",
            "mode='linear'\nsens=1e6\naccel=1e6\noffset=0\nsens_x=1e6\nsens_y=1e6\nangle_x=20\nangle_y=-25",
            "mode='lut'\nsens=1e6\nstep=1e-6\npoints=[0,1e6]\nsens_x=1e6\nsens_y=1e6\ncalib=1e6\ncalib_x=1e6\ncalib_y=1e6",
        ] {
            let s = transform(parse(src).unwrap().pointer);
            let mut a = Accelerator::default();
            a.frame(&s, 1_000_000, 1, 0);
            a.frame(&s, 1_000_000, i32::MAX, i32::MIN);
            assert_eq!(a.frame(&s, 1_100_000, 1, -1), (i32::MAX, i32::MIN), "{src}");
        }
    }
}
