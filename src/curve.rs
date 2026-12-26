use toml::{Table, Value};

/// The settings as they are written. `accel::PointerTransform` is what a frame uses.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerConfig {
    pub sens: f64,
    pub sens_x: f64,
    pub sens_y: f64,
    pub domain_x: f64,
    pub domain_y: f64,
    /// Degrees, clockwise on screen (evdev y points down).
    pub angle_x: f64,
    pub angle_y: f64,
    pub curve: Curve,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Curve {
    /// Raw Accel "Linear" in Gain mode: the gain (slope of output speed) rises from 1 at
    /// `offset` by `2 * accel` per count/ms, and stops at `cap` when set.
    Linear {
        accel: f64,
        offset: f64,
        cap: Option<f64>,
    },
    Lut { step: f64, points: Vec<f64> },
}

const LINEAR_KEYS: &[&str] = &["mode", "sens", "sens_x", "sens_y", "domain_x", "domain_y", "angle_x", "angle_y", "accel", "offset", "cap"];
const LUT_KEYS: &[&str] = &["mode", "sens", "sens_x", "sens_y", "domain_x", "domain_y", "angle_x", "angle_y", "step", "points"];
pub const AXIS_KEYS: &[&str] = &["sens_x", "sens_y", "domain_x", "domain_y", "angle_x", "angle_y"];
const MAX_ANGLE: f64 = 180.0;
/// Past this the two axes come close to one line, and at 90 they are one.
const MAX_ANGLE_DIFFERENCE: f64 = 45.0;
const MAX_FINITE_FRAME_SETTING: f64 = 1e6;
const MIN_FINITE_FRAME_STEP: f64 = 1e-6;

fn number(v: &Value, key: &str) -> Result<f64, String> {
    let x = match v {
        Value::Float(f) => *f,
        Value::Integer(i) => *i as f64,
        other => return Err(format!("{key}: expected a number, got {}", other.type_str())),
    };
    if !x.is_finite() {
        return Err(format!("{key}: must be finite"));
    }
    if x > MAX_FINITE_FRAME_SETTING {
        return Err(format!("{key}: must be at most {MAX_FINITE_FRAME_SETTING:e}"));
    }
    Ok(x)
}

fn required(t: &Table, key: &str) -> Result<f64, String> {
    number(t.get(key).ok_or_else(|| format!("{key}: missing"))?, key)
}

impl PointerConfig {
    pub fn from_table(t: &Table) -> Result<PointerConfig, String> {
        let mode = match t.get("mode") {
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return Err("mode: expected a string".into()),
            None => return Err("mode: missing".into()),
        };
        let allowed = match mode {
            "linear" => LINEAR_KEYS,
            "lut" => LUT_KEYS,
            other => return Err(format!("mode: unknown mode {other:?} (linear or lut)")),
        };
        if let Some(k) = t.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("{k}: unknown key for mode {mode}"));
        }
        let sens = required(t, "sens")?;
        if sens <= 0.0 {
            return Err("sens: must be positive".into());
        }
        let axis = |key: &str| -> Result<f64, String> {
            match t.get(key) {
                None => Ok(1.0),
                Some(v) => {
                    let x = number(v, key)?;
                    if x <= 0.0 {
                        return Err(format!("{key}: must be positive"));
                    }
                    Ok(x)
                }
            }
        };
        let (sens_x, sens_y) = (axis("sens_x")?, axis("sens_y")?);
        let (domain_x, domain_y) = (axis("domain_x")?, axis("domain_y")?);
        let angle = |key: &str| -> Result<f64, String> {
            let x = t.get(key).map_or(Ok(0.0), |v| number(v, key))?;
            if x.abs() > MAX_ANGLE {
                return Err(format!("{key}: must be from -{MAX_ANGLE} to {MAX_ANGLE} degrees"));
            }
            Ok(x)
        };
        let (angle_x, angle_y) = (angle("angle_x")?, angle("angle_y")?);
        // The determinant of the matrix is cos(angle_x - angle_y), which also covers
        // pairs like 179 and -179 that are 2 degrees apart.
        if (angle_x - angle_y).to_radians().cos() < MAX_ANGLE_DIFFERENCE.to_radians().cos() {
            return Err(format!(
                "angle_x, angle_y: must be within {MAX_ANGLE_DIFFERENCE} degrees of each other"
            ));
        }
        let curve = if mode == "linear" {
            let accel = required(t, "accel")?;
            if accel < 0.0 {
                return Err("accel: must not be negative".into());
            }
            let offset = required(t, "offset")?;
            if offset < 0.0 {
                return Err("offset: must not be negative".into());
            }
            let cap = match t.get("cap") {
                None => None,
                Some(v) => {
                    let c = number(v, "cap")?;
                    if c < 1.0 {
                        return Err("cap: must be at least 1 (a gain of 1 is no acceleration)".into());
                    }
                    Some(c)
                }
            };
            Curve::Linear { accel, offset, cap }
        } else {
            let step = required(t, "step")?;
            if step < MIN_FINITE_FRAME_STEP {
                return Err(format!("step: must be at least {MIN_FINITE_FRAME_STEP:e}"));
            }
            let arr = match t.get("points") {
                Some(Value::Array(a)) => a,
                Some(_) => return Err("points: expected an array".into()),
                None => return Err("points: missing".into()),
            };
            if arr.len() < 2 {
                return Err("points: need at least 2 points".into());
            }
            let mut points = Vec::with_capacity(arr.len());
            for p in arr {
                let x = number(p, "points")?;
                if x < 0.0 {
                    return Err("points: must not be negative".into());
                }
                points.push(x);
            }
            if points[0] != 0.0 {
                return Err("points: the first point must be 0".into());
            }
            if points.windows(2).any(|w| w[1] < w[0]) {
                return Err("points: must not decrease".into());
            }
            Curve::Lut { step, points }
        };
        Ok(PointerConfig {
            sens,
            sens_x,
            sens_y,
            domain_x,
            domain_y,
            angle_x,
            angle_y,
            curve,
        })
    }

    pub fn to_table(&self) -> Table {
        let mut t = Table::new();
        match &self.curve {
            Curve::Linear { accel, offset, cap } => {
                t.insert("mode".into(), "linear".into());
                t.insert("sens".into(), self.sens.into());
                t.insert("accel".into(), (*accel).into());
                t.insert("offset".into(), (*offset).into());
                if let Some(c) = cap {
                    t.insert("cap".into(), (*c).into());
                }
            }
            Curve::Lut { step, points } => {
                t.insert("mode".into(), "lut".into());
                t.insert("sens".into(), self.sens.into());
                t.insert("step".into(), (*step).into());
                t.insert(
                    "points".into(),
                    Value::Array(points.iter().map(|p| Value::Float(*p)).collect()),
                );
            }
        }
        for (k, v) in [
            ("sens_x", self.sens_x),
            ("sens_y", self.sens_y),
            ("domain_x", self.domain_x),
            ("domain_y", self.domain_y),
        ] {
            if v != 1.0 {
                t.insert(k.into(), v.into());
            }
        }
        for (k, v) in [("angle_x", self.angle_x), ("angle_y", self.angle_y)] {
            if v != 0.0 {
                t.insert(k.into(), v.into());
            }
        }
        t
    }
}

impl Curve {
    pub fn output_speed(&self, v: f64) -> f64 {
        match self {
            Curve::Linear { accel, offset, cap } => linear(*accel, *offset, *cap, v),
            Curve::Lut { step, points } => lut(*step, points, v),
        }
    }

    pub fn multiplier(&self, v: f64) -> f64 {
        if v <= 0.0 {
            return self.slope_at_zero();
        }
        self.output_speed(v) / v
    }

    fn slope_at_zero(&self) -> f64 {
        match self {
            Curve::Linear { .. } => 1.0,
            Curve::Lut { step, points } => (points[1] - points[0]) / step,
        }
    }
}

fn linear(accel: f64, offset: f64, cap: Option<f64>, v: f64) -> f64 {
    if v <= offset {
        return v;
    }
    let d = v - offset;
    match cap {
        Some(c) if accel > 0.0 => {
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

fn lut(step: f64, points: &[f64], v: f64) -> f64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<PointerConfig, String> {
        PointerConfig::from_table(&s.parse::<Table>().unwrap())
    }

    fn gameball() -> PointerConfig {
        parse("mode='linear'\nsens=0.12\naccel=0.6\noffset=1.6\ncap=10.0").unwrap()
    }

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
        near(multiplier(&gameball(), 50.0), 1.08, 0.01);
    }

    #[test]
    fn output_speed_at_175_matches_raw_accel() {
        near(output_speed(&gameball(), 175.0), 204.0, 1.0);
    }

    fn slope(s: &PointerConfig, v: f64) -> f64 {
        let h = 1e-4;
        (output_speed(s, v + h) - output_speed(s, v - h)) / (2.0 * h)
    }

    #[test]
    fn gain_is_sens_below_offset_and_capped_past_the_knee() {
        let s = gameball();
        near(slope(&s, 0.5), 0.12, 1e-6);
        near(slope(&s, 1.5), 0.12, 1e-6);
        near(slope(&s, 9.5), 1.2, 1e-6);
        near(slope(&s, 100.0), 1.2, 1e-6);
        assert!(slope(&s, 5.0) > 0.12 && slope(&s, 5.0) < 1.2);
        near(slope(&s, 9.0), 0.12 * (1.0 + 1.2 * 7.4), 1e-6);
    }

    #[test]
    fn curve_is_continuous_at_the_offset_and_knee() {
        let s = gameball();
        near(output_speed(&s, 1.6 - 1e-9), output_speed(&s, 1.6 + 1e-9), 1e-6);
        let knee = 1.6 + (10.0 - 1.0) / (2.0 * 0.6);
        near(output_speed(&s, knee - 1e-9), output_speed(&s, knee + 1e-9), 1e-6);
    }

    #[test]
    fn zero_accel_is_the_identity_times_sens() {
        let s = parse("mode='linear'\nsens=1.0\naccel=0.0\noffset=0.0").unwrap();
        for v in [0.01, 1.0, 50.0, 500.0] {
            near(output_speed(&s, v), v, 1e-9);
            near(multiplier(&s, v), 1.0, 1e-9);
        }
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=1\ncap=2").unwrap();
        near(output_speed(&s, 100.0), 100.0, 1e-9);
    }

    #[test]
    fn uncapped_linear_keeps_accelerating() {
        let s = parse("mode='linear'\nsens=1\naccel=0.5\noffset=1").unwrap();
        near(output_speed(&s, 3.0), 3.0 + 0.5 * 4.0, 1e-9);
    }

    #[test]
    fn lut_interpolates_and_extrapolates() {
        let s = parse("mode='lut'\nsens=2\nstep=2\npoints=[0, 4, 6]").unwrap();
        near(output_speed(&s, 0.0), 0.0, 1e-9);
        near(output_speed(&s, 1.0), 4.0, 1e-9);
        near(output_speed(&s, 2.0), 8.0, 1e-9);
        near(output_speed(&s, 3.0), 2.0 * 5.0, 1e-9);
        near(output_speed(&s, 4.0), 12.0, 1e-9);
        near(output_speed(&s, 6.0), 2.0 * 8.0, 1e-9);
        near(output_speed(&s, 10.0), 2.0 * 6.0 + 2.0 * 1.0 * 6.0, 1e-9);
    }

    #[test]
    fn rejects_bad_input() {
        let ok = "mode='linear'\nsens=1\naccel=0.1\noffset=1\n";
        assert!(parse(ok).is_ok());
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,2,2,3]").is_ok());
        assert!(parse("mode='lut'\nsens=1e6\nstep=1e-6\npoints=[0,1e6]").is_ok());
        for bad in [
            "mode='linear'\nsens=nan\naccel=0.1\noffset=1",
            "mode='linear'\nsens=inf\naccel=0.1\noffset=1",
            "mode='linear'\nsens=1\naccel=-inf\noffset=1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=nan",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\ncap=inf",
            "mode='linear'\nsens=-1\naccel=0.1\noffset=1",
            "mode='linear'\nsens=0\naccel=0.1\noffset=1",
            "mode='linear'\nsens=1\naccel=-0.1\noffset=1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=-1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\ncap=0.5",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\nbogus=1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\nstep=1",
            "mode='linear'\nsens='1'\naccel=0.1\noffset=1",
            "sens=1\naccel=0.1\noffset=1",
            "mode='cubic'\nsens=1",
            "mode='linear'\naccel=0.1\noffset=1",
            "mode='lut'\nsens=1\nstep=1\npoints=[1]",
            "mode='lut'\nsens=1\nstep=1\npoints=[]",
            "mode='lut'\nsens=1\nstep=0\npoints=[1,2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,-2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,nan]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,2]\naccel=1",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[0,4,2]",
            "mode='linear'\nsens=1e7\naccel=0.1\noffset=1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\ncap=1e7",
            "mode='lut'\nsens=1\nstep=1e-7\npoints=[0,1]",
        ] {
            assert!(parse(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn axis_factors_default_to_one_and_round_trip() {
        let s = gameball();
        assert_eq!((s.sens_x, s.sens_y), (1.0, 1.0));
        assert!(s.to_table().get("sens_x").is_none());
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=0\nsens_y=1.5").unwrap();
        assert_eq!((s.sens_x, s.sens_y), (1.0, 1.5));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=0\ndomain_x=0.5").unwrap();
        assert_eq!((s.domain_x, s.domain_y), (0.5, 1.0));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        for bad in ["sens_x=0", "sens_y=-1", "sens_x=nan", "sens_y='2'", "domain_x=0", "domain_y=-1"] {
            assert!(parse(&format!("mode='linear'\nsens=1\naccel=0\noffset=0\n{bad}")).is_err(), "{bad}");
        }
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,1]\nsens_x=2").is_ok());
    }

    #[test]
    fn angles_default_to_zero_and_round_trip() {
        let s = gameball();
        assert_eq!((s.angle_x, s.angle_y), (0.0, 0.0));
        assert!(s.to_table().get("angle_x").is_none());
        let flat = "mode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(&format!("{flat}angle_x=-10\nangle_y=3.5")).unwrap();
        assert_eq!((s.angle_x, s.angle_y), (-10.0, 3.5));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        for ok in ["angle_x=180\nangle_y=180", "angle_x=179\nangle_y=-179", "angle_x=45", "angle_y=-45", "angle_x=-20\nangle_y=25"] {
            assert!(parse(&format!("{flat}{ok}")).is_ok(), "{ok}");
        }
        for bad in ["angle_x=181\nangle_y=180", "angle_y=-180.5\nangle_x=-180", "angle_x=46", "angle_x=90", "angle_y=-60", "angle_x=-30\nangle_y=30", "angle_x=nan", "angle_y='3'"] {
            assert!(parse(&format!("{flat}{bad}")).is_err(), "{bad}");
        }
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,1]\nangle_x=2").is_ok());
    }

    #[test]
    fn table_round_trip() {
        for s in [
            gameball(),
            parse("mode='lut'\nsens=1\nstep=1.5\npoints=[0,1,3]").unwrap(),
        ] {
            assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        }
    }
}
