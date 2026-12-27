/// The settings as they are written. `accel::PointerTransform` is what a frame uses, and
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

#[derive(Debug, Clone, PartialEq)]
pub enum Curve {
    /// No `mode`: the output speed is the input speed.
    Identity,
    /// Raw Accel "Linear" in Gain mode: the gain (slope of output speed) rises from 1 at
    /// `offset` by `2 * accel` per count/ms, and stops at `cap` when set.
    Linear {
        accel: f64,
        offset: f64,
        cap: Option<f64>,
    },
    /// Output speeds at input speeds 0, `step`, `2 * step`, and so on: at least two.
    Lut { step: f64, points: Vec<f64> },
}

impl Curve {
    /// The output speed for the input speed `v`, both in counts/ms.
    pub fn output_speed(&self, v: f64) -> f64 {
        match self {
            Curve::Identity => v,
            Curve::Linear { accel, offset, cap } => {
                if v <= *offset {
                    return v;
                }
                let d = v - offset;
                match cap {
                    Some(c) if *accel > 0.0 => {
                        let knee = offset + (c - 1.0) / (2.0 * accel);
                        if v <= knee {
                            v + accel * d * d
                        } else {
                            let kd = knee - offset;
                            knee + accel * kd * kd + c * (v - knee)
                        }
                    }
                    _ => v + accel * d * d,
                }
            }
            // Past the last point, along the last segment.
            Curve::Lut { step, points } => {
                let n = points.len();
                let pos = v / step;
                let i = if pos >= (n - 1) as f64 {
                    n - 2
                } else {
                    pos.max(0.0).floor() as usize
                };
                let (a, b) = (points[i], points[i + 1]);
                a + (b - a) * (pos - i as f64)
            }
        }
    }

    /// What a motion at speed `v` is multiplied by: at 0, the slope of the curve there.
    pub fn multiplier(&self, v: f64) -> f64 {
        if v <= 0.0 {
            return match self {
                Curve::Lut { step, points } => (points[1] - points[0]) / step,
                _ => 1.0,
            };
        }
        self.output_speed(v) / v
    }
}

#[cfg(test)]
impl PointerConfig {
    /// Every key at its default, as without `[pointer]`: the base that the tests alter.
    pub const FLAT: PointerConfig = PointerConfig {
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

    pub fn linear(sens: f64, accel: f64, offset: f64, cap: Option<f64>) -> PointerConfig {
        PointerConfig {
            sens,
            curve: Curve::Linear { accel, offset, cap },
            ..Self::FLAT
        }
    }

    pub fn example_trackball() -> PointerConfig {
        Self::linear(0.12, 0.6, 1.6, Some(10.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output_speed(s: &PointerConfig, v: f64) -> f64 {
        s.sens * s.curve.output_speed(v)
    }

    fn multiplier(s: &PointerConfig, v: f64) -> f64 {
        s.sens * s.curve.multiplier(v)
    }

    fn near(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol, "{a} vs {b} (tol {tol})");
    }

    #[test]
    fn multiplier_at_50_matches_raw_accel() {
        near(
            multiplier(&PointerConfig::example_trackball(), 50.0),
            1.08,
            0.01,
        );
    }

    #[test]
    fn output_speed_at_175_matches_raw_accel() {
        near(
            output_speed(&PointerConfig::example_trackball(), 175.0),
            204.0,
            1.0,
        );
    }

    fn slope(s: &PointerConfig, v: f64) -> f64 {
        let h = 1e-4;
        (output_speed(s, v + h) - output_speed(s, v - h)) / (2.0 * h)
    }

    #[test]
    fn gain_is_sens_below_offset_and_capped_past_the_knee() {
        let s = PointerConfig::example_trackball();
        near(slope(&s, 0.5), 0.12, 1e-6);
        near(slope(&s, 1.5), 0.12, 1e-6);
        near(slope(&s, 9.5), 1.2, 1e-6);
        near(slope(&s, 100.0), 1.2, 1e-6);
        assert!(slope(&s, 5.0) > 0.12 && slope(&s, 5.0) < 1.2);
        near(slope(&s, 9.0), 0.12 * (1.0 + 1.2 * 7.4), 1e-6);
    }

    #[test]
    fn curve_is_continuous_at_the_offset_and_knee() {
        let s = PointerConfig::example_trackball();
        near(
            output_speed(&s, 1.6 - 1e-9),
            output_speed(&s, 1.6 + 1e-9),
            1e-6,
        );
        let knee = 1.6 + (10.0 - 1.0) / (2.0 * 0.6);
        near(
            output_speed(&s, knee - 1e-9),
            output_speed(&s, knee + 1e-9),
            1e-6,
        );
    }

    #[test]
    fn zero_accel_is_the_identity_times_sens() {
        for s in [
            PointerConfig::linear(1.0, 0.0, 0.0, None),
            PointerConfig::linear(1.0, 0.0, 1.0, Some(2.0)),
        ] {
            for v in [0.01, 1.0, 50.0, 500.0] {
                near(output_speed(&s, v), v, 1e-9);
                near(multiplier(&s, v), 1.0, 1e-9);
            }
        }
    }

    #[test]
    fn without_a_mode_the_multiplier_is_exactly_one() {
        for v in [0.0, 1e-300, 0.1, 3.0, 1e12] {
            assert_eq!(Curve::Identity.multiplier(v), 1.0);
        }
    }

    #[test]
    fn uncapped_linear_keeps_accelerating() {
        let s = PointerConfig::linear(1.0, 0.5, 1.0, None);
        near(output_speed(&s, 3.0), 3.0 + 0.5 * 4.0, 1e-9);
    }

    #[test]
    fn lut_interpolates_and_extrapolates() {
        let curve = Curve::Lut {
            step: 2.0,
            points: vec![0.0, 4.0, 6.0],
        };
        let s = PointerConfig {
            sens: 2.0,
            curve,
            ..PointerConfig::FLAT
        };
        near(output_speed(&s, 0.0), 0.0, 1e-9);
        near(output_speed(&s, 1.0), 4.0, 1e-9);
        near(output_speed(&s, 2.0), 8.0, 1e-9);
        near(output_speed(&s, 3.0), 2.0 * 5.0, 1e-9);
        near(output_speed(&s, 4.0), 12.0, 1e-9);
        near(output_speed(&s, 6.0), 2.0 * 8.0, 1e-9);
        near(output_speed(&s, 10.0), 2.0 * 6.0 + 2.0 * 1.0 * 6.0, 1e-9);
    }
}
