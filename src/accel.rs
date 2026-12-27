use crate::curve::{Curve, PointerConfig};

pub const MIN_DT_MS: f64 = 0.1;
pub const MAX_DT_MS: f64 = 100.0;

/// What a frame needs of a `PointerConfig`, worked out once, so that a frame costs no sin or cos.
/// Both matrices turn each axis first, and are in row order.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerTransform {
    /// Then weighs each axis by `domain_x` and `domain_y`, for the speed the curve reads.
    speed: [f64; 4],
    /// Then applies `sens`, `sens_x` and `sens_y`, for the motion.
    motion: [f64; 4],
    curve: Curve,
}

impl From<&PointerConfig> for PointerTransform {
    fn from(c: &PointerConfig) -> Self {
        let (ax, ay) = (c.angle_x.to_radians(), c.angle_y.to_radians());
        let turn_then_scale =
            |x: f64, y: f64| [x * ax.cos(), -x * ay.sin(), y * ax.sin(), y * ay.cos()];
        PointerTransform {
            speed: turn_then_scale(c.domain_x, c.domain_y),
            motion: turn_then_scale(c.sens * c.sens_x, c.sens * c.sens_y),
            curve: c.curve.clone(),
        }
    }
}

fn apply([xx, xy, yx, yy]: [f64; 4], x: f64, y: f64) -> (f64, f64) {
    (xx * x + xy * y, yx * x + yy * y)
}

/// What one frame leaves for the next: when it was, and what rounding cut off.
#[derive(Debug, Default)]
pub struct Accelerator {
    last_us: Option<u64>,
    carry: (f64, f64),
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
        let dt = match self.last_us {
            None => MAX_DT_MS,
            Some(last) => (t_us.saturating_sub(last) as f64 / 1000.0).clamp(MIN_DT_MS, MAX_DT_MS),
        };
        self.last_us = Some(t_us);
        let (fx, fy) = (dx as f64, dy as f64);
        let (wx, wy) = apply(t.speed, fx, fy);
        let m = t.curve.multiplier(wx.hypot(wy) / dt);
        let (mx, my) = apply(t.motion, fx, fy);
        let exact = (mx * m + self.carry.0, my * m + self.carry.1);
        let out = (exact.0.round(), exact.1.round());
        self.carry = (exact.0 - out.0, exact.1 - out.1);
        (out.0 as i32, out.1 as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeviceConfig;

    const FLAT: PointerConfig = PointerConfig::FLAT;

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
    fn domain_weighs_the_turned_axes() {
        let s = || PointerConfig {
            domain_y: 0.01,
            angle_x: 90.0,
            angle_y: 90.0,
            ..capped()
        };
        // Turned onto x, which counts in full.
        assert_eq!(after_1ms(s(), (0, 10)), (-19, 0));
        // Turned onto y, which hardly counts: too slow to accelerate
        assert_eq!(after_1ms(s(), (10, 0)), (0, 10));
    }

    #[test]
    fn domain_weights_change_the_speed_but_not_the_motion() {
        let slow_y = || PointerConfig {
            domain_y: 0.01,
            ..capped()
        };
        assert_eq!(after_1ms(slow_y(), (0, 10)), (0, 10));
        assert_eq!(after_1ms(slow_y(), (10, 0)), (19, 0));
        // Were domain_x to scale the motion, the first would be (0, 0); were it ignored, (19, 0).
        let slow_x = || PointerConfig {
            domain_x: 0.01,
            ..capped()
        };
        assert_eq!(after_1ms(slow_x(), (10, 0)), (10, 0));
        assert_eq!(after_1ms(slow_x(), (0, 10)), (0, 19));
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
            "mode='linear'\nsens=1e6\naccel=1e6\noffset=0\nsens_x=1e6\nsens_y=1e6\ndomain_x=1e6\ndomain_y=1e6",
            "mode='linear'\nsens=1e6\naccel=1e6\noffset=0\nsens_x=1e6\nsens_y=1e6\nangle_x=20\nangle_y=-25",
            "mode='lut'\nsens=1e6\nstep=1e-6\npoints=[0,1e6]\nsens_x=1e6\nsens_y=1e6\ndomain_x=1e6\ndomain_y=1e6",
        ] {
            let s = transform(parse(src).unwrap().pointer);
            let mut a = Accelerator::default();
            a.frame(&s, 1_000_000, 1, 0);
            a.frame(&s, 1_000_000, i32::MAX, i32::MIN);
            assert_eq!(a.frame(&s, 1_100_000, 1, -1), (i32::MAX, i32::MIN), "{src}");
        }
    }
}
