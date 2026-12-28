//! The settings file of a device: its keys with their defaults and ranges, read into the
//! settings without trusting what is at the path, and written back as tables.

use crate::curve::Curve;
use crate::keys::{Binding, Bindings};
use crate::pointer::PointerConfig;
use crate::scroll::{Mode, ScrollConfig};
use evdev::KeyCode;
use std::fs;
use std::io::{self, Read};
use std::ops::RangeInclusive;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use toml::{Table, Value};

pub const BASE_DIR: &str = "/etc/agogica";
/// The tables of a settings file, in the order they are shown.
pub const TABLES: [&str; 3] = ["pointer", "scroll", "keys"];
pub const MAX_FILE_LEN: u64 = 1 << 16;
const MAX_ANGLE: f64 = 180.0;
/// Past this the two axes come close to one line, and at 90 they are one.
const MAX_ANGLE_DIFFERENCE: f64 = 45.0;
/// With numbers up to this, and those that must be positive down to that, no frame
/// overflows an f64, and each is a decimal that Nix reads back from `show --format nix`.
const MAX_NUMBER: f64 = 1e6;
const MIN_POSITIVE: f64 = 1e-6;
/// Far more than a curve needs, and few enough to be read in no time.
const MAX_POINTS: usize = 1024;
const MIN_SCROLL_STEP: f64 = 0.01;
const MAX_IDLE_MS: i64 = 60_000;
const MAX_TAP_MS: i64 = 10_000;
/// The keys of `[pointer]` that belong to one mode.
pub const CURVE_KEYS: [&str; 5] = ["accel", "offset", "cap", "step", "points"];

/// At most 61 characters: the name of the keyboard's clone, "agogica NAME keyboard", is the
/// longest that is made of it, and the evdev crate asserts that a clone's name has at most 78
/// bytes.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.len() <= 61
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn base_path(name: &str) -> PathBuf {
    PathBuf::from(BASE_DIR).join(format!("{name}.toml"))
}

fn ensure(ok: bool, key: &str, rule: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("{key}: {rule}"))
    }
}

fn number(v: &Value, key: &str) -> Result<f64, String> {
    let x = match v {
        Value::Float(f) => *f,
        Value::Integer(i) => *i as f64,
        other => {
            return Err(format!(
                "{key}: expected a number, got {}",
                other.type_str()
            ));
        }
    };
    ensure(x.is_finite(), key, "must be finite")?;
    ensure(
        x <= MAX_NUMBER,
        key,
        &format!("must be at most {MAX_NUMBER:e}"),
    )?;
    // Not -0.0, which Nix cannot read back.
    Ok(if x == 0.0 { 0.0 } else { x })
}

/// Takes the number at `key` out of the table, so that what is left in the end is unknown.
fn take(t: &mut Table, key: &str, default: f64) -> Result<f64, String> {
    t.remove(key).map_or(Ok(default), |v| number(&v, key))
}

/// The same for a key that the curve of `mode` cannot do without.
fn required(t: &mut Table, key: &str, mode: &str) -> Result<f64, String> {
    let missing = || format!("{key}: must be set for mode {mode}");
    number(&t.remove(key).ok_or_else(missing)?, key)
}

/// A whole number of `range`, which a length of time in ms is.
fn whole(v: &Value, key: &str, range: RangeInclusive<i64>) -> Result<u32, String> {
    match v {
        Value::Integer(i) if range.contains(i) => Ok(*i as u32),
        _ => Err(format!(
            "{key}: must be a whole number from {} to {}",
            range.start(),
            range.end()
        )),
    }
}

/// A factor, 1 when it is left out.
fn factor(t: &mut Table, key: &str) -> Result<f64, String> {
    let x = take(t, key, 1.0)?;
    ensure(
        x >= MIN_POSITIVE,
        key,
        &format!("must be at least {MIN_POSITIVE:e}"),
    )?;
    Ok(x)
}

fn angle(t: &mut Table, key: &str) -> Result<f64, String> {
    let x = take(t, key, 0.0)?;
    ensure(
        x.abs() <= MAX_ANGLE,
        key,
        &format!("must be from -{MAX_ANGLE} to {MAX_ANGLE} degrees"),
    )?;
    Ok(x)
}

/// The curve of `mode`, from the keys of `[pointer]` that belong to it.
fn curve(t: &mut Table, mode: Option<&str>) -> Result<Curve, String> {
    match mode {
        None => Ok(Curve::Identity),
        Some("linear") => {
            let accel = required(t, "accel", "linear")?;
            ensure(accel >= 0.0, "accel", "must not be negative")?;
            let offset = required(t, "offset", "linear")?;
            ensure(offset >= 0.0, "offset", "must not be negative")?;
            let cap = t.remove("cap").map(|v| number(&v, "cap")).transpose()?;
            ensure(
                cap.is_none_or(|c| c >= 1.0),
                "cap",
                "must be at least 1 (a gain of 1 is no acceleration)",
            )?;
            Ok(Curve::Linear { accel, offset, cap })
        }
        Some("lut") => {
            let step = required(t, "step", "lut")?;
            ensure(
                step >= MIN_POSITIVE,
                "step",
                &format!("must be at least {MIN_POSITIVE:e}"),
            )?;
            let points = match t.remove("points") {
                Some(Value::Array(a)) => {
                    a.iter()
                        .map(|p| number(p, "points"))
                        .collect::<Result<Vec<f64>, String>>()?
                }
                Some(_) => return Err("points: expected an array".into()),
                None => return Err("points: must be set for mode lut".into()),
            };
            ensure(points.len() >= 2, "points", "need at least 2 points")?;
            ensure(
                points.len() <= MAX_POINTS,
                "points",
                &format!("need at most {MAX_POINTS} points"),
            )?;
            // From 0 and never down, so none is negative.
            ensure(points[0] == 0.0, "points", "the first point must be 0")?;
            ensure(
                points.windows(2).all(|w| w[0] <= w[1]),
                "points",
                "must not decrease",
            )?;
            Ok(Curve::Lut { step, points })
        }
        Some(other) => Err(format!("mode: unknown mode {other:?} (linear or lut)")),
    }
}

impl PointerConfig {
    pub fn from_table(t: &Table) -> Result<PointerConfig, String> {
        let t = &mut t.clone();
        let mode = match t.remove("mode") {
            Some(Value::String(s)) => Some(s),
            Some(_) => return Err("mode: expected a string".into()),
            None => None,
        };
        let (sens, sens_x, sens_y) = (
            factor(t, "sens")?,
            factor(t, "sens_x")?,
            factor(t, "sens_y")?,
        );
        let (calib, calib_x, calib_y) = (
            factor(t, "calib")?,
            factor(t, "calib_x")?,
            factor(t, "calib_y")?,
        );
        let (angle_x, angle_y) = (angle(t, "angle_x")?, angle(t, "angle_y")?);
        // The determinant of the matrix is cos(angle_x - angle_y). The angles are compared
        // and not their cosines, whose rounding would refuse some pairs at the bound, and
        // the shorter way round: 179 and -179 are 2 degrees apart. The margin is for
        // decimals, whose difference is rarely exact: -127.8 and -172.8 are 45 apart.
        let apart = (angle_x - angle_y).rem_euclid(360.0);
        ensure(
            apart.min(360.0 - apart) <= MAX_ANGLE_DIFFERENCE + 1e-9,
            "angle_x, angle_y",
            &format!("must be within {MAX_ANGLE_DIFFERENCE} degrees of each other"),
        )?;
        let curve = curve(t, mode.as_deref())?;
        if let Some(k) = t.keys().next() {
            return Err(match mode {
                Some(mode) => format!("{k}: unknown key for mode {mode}"),
                None if CURVE_KEYS.contains(&k.as_str()) => {
                    format!("{k}: needs pointer.mode (linear or lut)")
                }
                None => format!("{k}: unknown key"),
            });
        }
        Ok(PointerConfig {
            sens,
            sens_x,
            sens_y,
            calib,
            calib_x,
            calib_y,
            angle_x,
            angle_y,
            curve,
        })
    }
}

impl ScrollConfig {
    pub fn from_table(t: &Table) -> Result<ScrollConfig, String> {
        let t = &mut t.clone();
        let step = take(t, "step", Self::DEFAULT.step)?;
        ensure(
            step >= MIN_SCROLL_STEP,
            "step",
            &format!("must be at least {MIN_SCROLL_STEP}"),
        )?;
        let window = take(t, "window", Self::DEFAULT.window)?;
        ensure(window >= 1.0, "window", "must be at least 1")?;
        let snap_angle = take(t, "snap_angle", Self::DEFAULT.snap_angle)?;
        ensure(
            snap_angle >= MIN_POSITIVE,
            "snap_angle",
            &format!("must be at least {MIN_POSITIVE:e} degrees"),
        )?;
        let release_angle = take(t, "release_angle", Self::DEFAULT.release_angle)?;
        // Below 45 degrees: a steady diagonal is no further than that from the axis it is
        // nearer to, and would never release it.
        ensure(
            snap_angle < release_angle && release_angle < 45.0,
            "release_angle",
            "must be more than snap_angle and less than 45 degrees",
        )?;
        let idle_ms = match t.remove("idle_ms") {
            Some(v) => whole(&v, "idle_ms", 1..=MAX_IDLE_MS)?,
            None => Self::DEFAULT.idle_ms,
        };
        match t.keys().next() {
            Some(k) => Err(format!("{k}: unknown key")),
            None => Ok(ScrollConfig {
                step,
                window,
                snap_angle,
                release_angle,
                idle_ms,
            }),
        }
    }
}

fn key_code(name: &str) -> Result<KeyCode, String> {
    name.parse()
        .map_err(|_| format!("{name:?} is not the name of a key (such as BTN_SIDE or KEY_HOME)"))
}

fn mode(v: &Value, key: &str) -> Result<Mode, String> {
    let named = v.as_str().and_then(Mode::from_name);
    named.ok_or_else(|| {
        let names = Mode::ALL.map(Mode::name).join(", ");
        format!("{key}: expected one of {names}, got {v}")
    })
}

impl Binding {
    /// The name of a key, or a table that says how a mode is entered. Nothing else has a
    /// meaning yet, so that what comes later can give it one.
    fn from_value(v: &Value) -> Result<Binding, String> {
        let mut t = match v {
            Value::String(name) => {
                // A mode alone does not say how it is entered.
                let hint = match Mode::from_name(name) {
                    Some(_) => format!("; for a scroll mode write {{ hold = {name:?} }}"),
                    None => String::new(),
                };
                return key_code(name).map(Binding::Key).map_err(|e| e + &hint);
            }
            Value::Table(t) => t.clone(),
            other => {
                return Err(format!(
                    "expected the name of a key or a table, got {}",
                    other.type_str()
                ));
            }
        };
        let tap = |v: &Value| -> Result<KeyCode, String> {
            key_code(v.as_str().ok_or("expected the name of a key")?)
        };
        let binding = match (t.remove("hold"), t.remove("toggle")) {
            (Some(hold), None) => Binding::Hold {
                mode: mode(&hold, "hold")?,
                tap: match t.remove("tap") {
                    Some(v) => Some(tap(&v).map_err(|e| format!("tap: {e}"))?),
                    None => None,
                },
                tap_ms: match t.remove("tap_ms") {
                    Some(v) => whole(&v, "tap_ms", 0..=MAX_TAP_MS)?,
                    None => Binding::TAP_MS,
                },
            },
            (None, Some(toggle)) => Binding::Toggle(mode(&toggle, "toggle")?),
            _ => return Err("set exactly one of hold and toggle".into()),
        };
        // What is left is of no binding, or not of this one.
        match t.keys().next() {
            Some(k) => Err(format!("{k}: unknown key")),
            None => Ok(binding),
        }
    }

    fn to_value(self) -> Value {
        let name = |key: KeyCode| Value::String(format!("{key:?}"));
        let mut t = Table::new();
        match self {
            Binding::Key(key) => return name(key),
            Binding::Hold { mode, tap, tap_ms } => {
                t.insert("hold".into(), mode.name().into());
                if let Some(tap) = tap {
                    t.insert("tap".into(), name(tap));
                }
                if tap_ms != Binding::TAP_MS {
                    t.insert("tap_ms".into(), tap_ms.into());
                }
            }
            Binding::Toggle(mode) => {
                t.insert("toggle".into(), mode.name().into());
            }
        }
        Value::Table(t)
    }
}

fn bindings(t: &Table) -> Result<Bindings, String> {
    let mut bindings = Bindings::new();
    for (name, v) in t {
        let key = key_code(name)?;
        let binding = Binding::from_value(v).map_err(|e| format!("{name}: {e}"))?;
        if bindings.insert(key, binding).is_some() {
            return Err(format!(
                "{name}: the key is bound twice, by two of its names"
            ));
        }
    }
    Ok(bindings)
}

/// One device's settings file, a table for each part. A part that is left out is as an
/// empty table: every key at its default and no key bound, which changes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceConfig {
    pub pointer: PointerConfig,
    pub scroll: ScrollConfig,
    pub keys: Bindings,
}

impl DeviceConfig {
    /// Nothing configured.
    pub const DEFAULT: DeviceConfig = DeviceConfig {
        pointer: PointerConfig::DEFAULT,
        scroll: ScrollConfig::DEFAULT,
        keys: Bindings::new(),
    };

    pub fn from_table(t: &Table) -> Result<DeviceConfig, String> {
        if let Some(k) = t.keys().find(|k| !TABLES.contains(&k.as_str())) {
            return Err(format!("{k}: unknown table (pointer, scroll or keys)"));
        }
        let part = |name: &str| match t.get(name) {
            Some(Value::Table(table)) => Ok(table.clone()),
            Some(_) => Err(format!("{name}: expected a table")),
            None => Ok(Table::new()),
        };
        let (pointer, scroll, keys) = (part("pointer")?, part("scroll")?, part("keys")?);
        Ok(DeviceConfig {
            pointer: PointerConfig::from_table(&pointer).map_err(|e| format!("pointer.{e}"))?,
            scroll: ScrollConfig::from_table(&scroll).map_err(|e| format!("scroll.{e}"))?,
            keys: bindings(&keys).map_err(|e| format!("keys.{e}"))?,
        })
    }

    /// Every key that `try` and `reset` take, in the order they are shown, each with its
    /// value when it has one: a key of the curve has none under another mode.
    pub fn entries(&self) -> [(&'static str, Option<Value>); 19] {
        let (pointer, scroll) = (&self.pointer, &self.scroll);
        let (accel, offset, cap, step, points) = match &pointer.curve {
            Curve::Identity => (None, None, None, None, None),
            Curve::Linear { accel, offset, cap } => (Some(*accel), Some(*offset), *cap, None, None),
            Curve::Lut { step, points } => (None, None, None, Some(*step), Some(points)),
        };
        let points = points.map(|points| points.iter().copied().map(Value::Float).collect());
        [
            ("pointer.mode", pointer.curve.mode().map(Value::from)),
            ("pointer.sens", Some(pointer.sens.into())),
            ("pointer.sens_x", Some(pointer.sens_x.into())),
            ("pointer.sens_y", Some(pointer.sens_y.into())),
            ("pointer.calib", Some(pointer.calib.into())),
            ("pointer.calib_x", Some(pointer.calib_x.into())),
            ("pointer.calib_y", Some(pointer.calib_y.into())),
            ("pointer.angle_x", Some(pointer.angle_x.into())),
            ("pointer.angle_y", Some(pointer.angle_y.into())),
            ("pointer.accel", accel.map(Value::Float)),
            ("pointer.offset", offset.map(Value::Float)),
            ("pointer.cap", cap.map(Value::Float)),
            ("pointer.step", step.map(Value::Float)),
            ("pointer.points", points.map(Value::Array)),
            ("scroll.step", Some(scroll.step.into())),
            ("scroll.window", Some(scroll.window.into())),
            ("scroll.snap_angle", Some(scroll.snap_angle.into())),
            ("scroll.release_angle", Some(scroll.release_angle.into())),
            ("scroll.idle_ms", Some(scroll.idle_ms.into())),
        ]
    }

    /// Every key that has a value, each as `table.key`, and each binding as `keys.NAME`.
    pub fn full(&self) -> Table {
        let binding = |(key, to): (&KeyCode, &Binding)| (format!("keys.{key:?}"), to.to_value());
        let set = self.entries().into_iter();
        let set = set.filter_map(|(key, v)| Some((key.to_string(), v?)));
        set.chain(self.keys.iter().map(binding)).collect()
    }

    /// As a settings file has them: without the keys that are at their default.
    pub fn non_default(&self) -> Table {
        let defaults = Self::DEFAULT.full();
        let mut flat = self.full();
        flat.retain(|key, v| defaults.get(key) != Some(&*v));
        flat
    }
}

#[cfg(test)]
impl DeviceConfig {
    /// The example trackball, and nothing else configured.
    pub fn example() -> DeviceConfig {
        DeviceConfig {
            pointer: PointerConfig::example_trackball(),
            ..Self::DEFAULT
        }
    }
}

/// The tables of a file, from keys as `table.key`.
pub fn nest(flat: &Table) -> Table {
    let mut file = Table::new();
    for (key, v) in flat {
        let (part, key) = key.split_once('.').expect("a key as table.key");
        let table = file.entry(part).or_insert_with(|| Table::new().into());
        if let Value::Table(table) = table {
            table.insert(key.into(), v.clone());
        }
    }
    file
}

pub fn file_text(file: &Table) -> String {
    toml::to_string(file).expect("tables of numbers, strings and arrays of numbers")
}

/// Reads a TOML file without trusting what is at the path: a FIFO would block for ever,
/// and a device such as /dev/zero never ends. A `trusted` file is one that only root
/// places, a settings file: it is a link by design, since NixOS links /etc into the
/// store. An override, which the members of a group place, is read through no link and
/// with no inline table.
pub fn read(path: &Path, trusted: bool) -> io::Result<Table> {
    let nofollow = if trusted { 0 } else { libc::O_NOFOLLOW };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | nofollow)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut text = String::new();
    file.take(MAX_FILE_LEN + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_LEN {
        return Err(io::Error::other(format!(
            "larger than {MAX_FILE_LEN} bytes"
        )));
    }
    // Inline tables nest past the limit of the parser, which holds for them and for a
    // dotted key each but not for the two together, until the stack is used up. Nothing
    // that a temporary change may set needs one.
    if !trusted && text.contains('{') {
        return Err(io::Error::other("`{` is not allowed in temporary changes"));
    }
    text.parse().map_err(io::Error::other)
}

/// Why a settings file cannot be used, as it is shown. The reason quotes the file, which
/// others may have written: on one short line and without control characters, it can
/// neither write to a terminal nor forge a line of the journal.
pub fn plain(why: &str) -> String {
    let spaced = |c: char| if c.is_control() { ' ' } else { c };
    why.chars().take(200).map(spaced).collect()
}

pub fn read_settings(path: &Path) -> Result<DeviceConfig, String> {
    read(path, true)
        .map_err(|e| e.to_string())
        .and_then(|table| DeviceConfig::from_table(&table))
        .map_err(|e| format!("{}: {}", path.display(), plain(&e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<PointerConfig, String> {
        PointerConfig::from_table(&s.parse::<Table>().unwrap())
    }

    fn of(pointer: PointerConfig) -> DeviceConfig {
        DeviceConfig {
            pointer,
            ..DeviceConfig::DEFAULT
        }
    }

    /// `[pointer]` as a settings file has it.
    fn written(s: &PointerConfig) -> Table {
        match nest(&of(s.clone()).non_default()).remove("pointer") {
            Some(Value::Table(t)) => t,
            _ => Table::new(),
        }
    }

    #[test]
    fn rejects_bad_input() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let ok = "mode='linear'\nsens=1\naccel=0.1\noffset=1\n";
        assert!(parse(ok).is_ok());
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,2,2,3]").is_ok());
        assert!(parse("mode='lut'\nsens=1e6\nstep=1e-6\npoints=[0,1e6]").is_ok());
        assert!(parse("mode='linear'\naccel=0.1\noffset=1").is_ok());
        // What the message of the keys starts with, under the mode.
        let refused = |mode: &str, keys: &str, start: &str| {
            let e = parse(&format!("mode='{mode}'\n{keys}")).unwrap_err();
            assert!(e.starts_with(start), "{keys}: {e}");
        };
        for (keys, start) in [
            ("sens=nan\naccel=0.1\noffset=1", "sens: must be finite"),
            ("sens=inf\naccel=0.1\noffset=1", "sens: must be finite"),
            ("accel=-inf\noffset=1", "accel: must be finite"),
            ("accel=0.1\noffset=nan", "offset: must be finite"),
            ("accel=0.1\noffset=1\ncap=inf", "cap: must be finite"),
            (
                "sens=-1\naccel=0.1\noffset=1",
                "sens: must be at least 1e-6",
            ),
            ("sens=0\naccel=0.1\noffset=1", "sens: must be at least 1e-6"),
            ("accel=-0.1\noffset=1", "accel: must not be negative"),
            ("accel=0.1\noffset=-1", "offset: must not be negative"),
            ("accel=0.1\noffset=1\ncap=0.5", "cap: must be at least 1"),
            ("accel=0\noffset=0\nbogus=1", "bogus: unknown key"),
            ("accel=0\noffset=0\nstep=1", "step: unknown key"),
            ("sens='1'\naccel=0.1\noffset=1", "sens: expected a number"),
            ("sens=1e7\naccel=0\noffset=0", "sens: must be at most 1e6"),
            ("accel=0.1\noffset=1\ncap=1e7", "cap: must be at most 1e6"),
        ] {
            refused("linear", keys, start);
        }
        for (keys, start) in [
            ("step=1\npoints=[1]", "points: need at least 2 points"),
            ("step=1\npoints=[]", "points: need at least 2 points"),
            ("step=0\npoints=[0,2]", "step: must be at least 1e-6"),
            ("step=1e-7\npoints=[0,1]", "step: must be at least 1e-6"),
            ("step=1\npoints=[0,nan]", "points: must be finite"),
            ("step=1\npoints=[0,2]\naccel=1", "accel: unknown key"),
            ("step=1\npoints=[1,2]", "points: the first point must be 0"),
            ("step=1\npoints=[0,4,2]", "points: must not decrease"),
            ("step=1\npoints=[0,-1]", "points: must not decrease"),
        ] {
            refused("lut", keys, start);
        }
        refused("cubic", "sens=1", "mode: unknown mode \"cubic\"");
    }

    #[test]
    fn axis_factors_default_to_one_and_round_trip() {
        let s = parse("mode='linear'\nsens=0.12\naccel=0.6\noffset=1.6\ncap=10.0").unwrap();
        assert_eq!(s, PointerConfig::example_trackball());
        assert!(written(&s).get("sens_x").is_none());
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=0\nsens_y=1.5").unwrap();
        assert_eq!((s.sens_x, s.sens_y), (1.0, 1.5));
        assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        let s = parse("mode='linear'\naccel=0\noffset=0\ncalib=2\ncalib_x=0.5").unwrap();
        assert_eq!(
            (s.sens, s.calib, s.calib_x, s.calib_y),
            (1.0, 2.0, 0.5, 1.0)
        );
        assert_eq!(written(&s).keys().len(), 5);
        assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        for bad in [
            "sens=0",
            "sens_x=0",
            "sens_y=-1",
            "sens_x=nan",
            "sens_y='2'",
            "calib=0",
            "calib_x=0",
            "calib_y=-1",
        ] {
            assert!(
                parse(&format!("mode='linear'\naccel=0\noffset=0\n{bad}")).is_err(),
                "{bad}"
            );
        }
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,1]\nsens_x=2").is_ok());
    }

    #[test]
    fn a_factor_is_at_least_a_millionth() {
        // written without being run, 2026-12-28; remove this line once it has passed
        for key in ["sens", "sens_x", "sens_y", "calib", "calib_x", "calib_y"] {
            assert!(parse(&format!("{key}=1e-6")).is_ok(), "{key}");
            // 1e-310 is a number that Nix does not read back.
            for small in ["9.9e-7", "1e-310", "0", "-1"] {
                let e = parse(&format!("{key}={small}")).unwrap_err();
                assert_eq!(e, format!("{key}: must be at least 1e-6"), "{small}");
            }
        }
    }

    #[test]
    fn angles_default_to_zero_and_round_trip() {
        assert!(
            written(&PointerConfig::example_trackball())
                .get("angle_x")
                .is_none()
        );
        let flat = "mode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(&format!("{flat}angle_x=-10\nangle_y=3.5")).unwrap();
        assert_eq!((s.angle_x, s.angle_y), (-10.0, 3.5));
        assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        for ok in [
            "angle_x=180\nangle_y=180",
            "angle_x=179\nangle_y=-179",
            "angle_x=45",
            "angle_y=-45",
            "angle_x=-20\nangle_y=25",
        ] {
            assert!(parse(&format!("{flat}{ok}")).is_ok(), "{ok}");
        }
        for bad in [
            "angle_x=181\nangle_y=180",
            "angle_y=-180.5\nangle_x=-180",
            "angle_x=46",
            "angle_x=90",
            "angle_y=-60",
            "angle_x=-30\nangle_y=30",
            "angle_x=nan",
            "angle_y='3'",
        ] {
            assert!(parse(&format!("{flat}{bad}")).is_err(), "{bad}");
        }
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,1]\nangle_x=2").is_ok());
    }

    #[test]
    fn whole_angles_45_degrees_apart_are_accepted_and_46_refused() {
        // written without being run, 2026-12-28; remove this line once it has passed
        for x in -180..=180 {
            for (by, accepted) in [(45, true), (46, false)] {
                // Past 180 the other angle is the same one counted the other way round.
                let y = if x + by > 180 { x + by - 360 } else { x + by };
                for (angle_x, angle_y) in [(x, y), (y, x)] {
                    let parsed = parse(&format!("angle_x={angle_x}\nangle_y={angle_y}"));
                    assert_eq!(parsed.is_ok(), accepted, "{angle_x} {angle_y}");
                }
            }
        }
        assert!(parse("angle_x=-127.8\nangle_y=-172.8").is_ok());
        // The margin for decimals is far less than a hundredth of a degree.
        assert!(parse("angle_x=-127.8\nangle_y=-172.81").is_err());
    }

    #[test]
    fn without_a_mode_there_is_no_curve_and_its_keys_are_refused() {
        assert_eq!(parse("").unwrap(), PointerConfig::DEFAULT);
        assert!(written(&PointerConfig::DEFAULT).is_empty());
        let s = parse("sens=0.5\ncalib_y=2").unwrap();
        assert_eq!((s.sens, s.calib_y, &s.curve), (0.5, 2.0, &Curve::Identity));
        assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        for key in CURVE_KEYS {
            let value = if key == "points" { "[0, 1]" } else { "1" };
            let e = parse(&format!("sens=0.5\n{key}={value}")).unwrap_err();
            assert_eq!(e, format!("{key}: needs pointer.mode (linear or lut)"));
        }
        assert_eq!(parse("bogus=1").unwrap_err(), "bogus: unknown key");
    }

    #[test]
    fn a_curve_has_at_most_1024_points_and_says_what_its_mode_lacks() {
        let lut = |n: usize| parse(&format!("mode='lut'\nstep=1\npoints={:?}", vec![0; n]));
        assert!(lut(1024).is_ok());
        assert_eq!(lut(1025).unwrap_err(), "points: need at most 1024 points");
        for (lacking, message) in [
            (
                "mode='linear'\naccel=1",
                "offset: must be set for mode linear",
            ),
            (
                "mode='linear'\noffset=1",
                "accel: must be set for mode linear",
            ),
            ("mode='lut'\npoints=[0,1]", "step: must be set for mode lut"),
            ("mode='lut'\nstep=1", "points: must be set for mode lut"),
        ] {
            assert_eq!(parse(lacking).unwrap_err(), message);
        }
    }

    #[test]
    fn table_round_trip() {
        for s in [
            PointerConfig::example_trackball(),
            parse("mode='lut'\nsens=1\nstep=1.5\npoints=[0,1,3]").unwrap(),
            // Every key away from its default: one that the list of the keys lacked would
            // come back as its default.
            parse(
                "mode='linear'\nsens=2\nsens_x=3\nsens_y=4\ncalib=5\ncalib_x=6\ncalib_y=7\nangle_x=8\nangle_y=9\naccel=1\noffset=2\ncap=3",
            )
            .unwrap(),
        ] {
            assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        }
    }

    #[test]
    fn a_settings_file_has_a_table_for_each_part() {
        let parse = |s: &str| DeviceConfig::from_table(&s.parse().unwrap());
        let pointer = "[pointer]\nmode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(pointer).unwrap();
        assert_eq!(parse(&file_text(&nest(&s.non_default()))).unwrap(), s);
        assert_eq!(parse("").unwrap().pointer, PointerConfig::DEFAULT);
        assert_eq!(parse("[pointer]").unwrap().pointer, PointerConfig::DEFAULT);
        for bad in [
            "pointer=1",
            "[pointer]\nmode='linear'",
            "[pointer]\naccel=1",
            "mode='linear'\nsens=1\naccel=0\noffset=0",
            &format!("{pointer}[scroll]\nsens=1"),
            &format!("{pointer}[buttons]"),
            "scroll=1",
            "keys=['BTN_SIDE']",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_small_regular_file_is_read() {
        let dir = std::env::temp_dir().join(format!("agogica-read-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name);
        let settings = file_text(&nest(&DeviceConfig::example().non_default()));
        fs::write(at("good"), &settings).unwrap();
        fs::write(
            at("huge"),
            format!("{settings}{}", "#\n".repeat(MAX_FILE_LEN as usize)),
        )
        .unwrap();
        std::os::unix::fs::symlink(at("good"), at("link")).unwrap();
        fs::write(at("inline"), "[pointer]\nsens = { a = 1 }\n").unwrap();
        let fifo = std::ffi::CString::new(at("fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let placed = |name: &str| read(&at(name), false);
        let results = [
            placed("good").is_ok(),
            read(&at("link"), true).is_ok(),
            placed("link").is_err(),
            // Without O_NONBLOCK this one would never return.
            placed("fifo").is_err(),
            placed("huge").is_err(),
            read(&dir, false).is_err(),
            placed("none").is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            // An inline table only where others cannot place the file.
            read(&at("inline"), true).is_ok(),
            placed("inline").is_err(),
        ];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(results, [true; 9]);
    }

    #[test]
    fn the_error_of_a_settings_file_is_plain_text_after_its_path() {
        let name = format!("agogica-plain-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::write(&path, "sens = \x1b[2J\n").unwrap();
        let e = read_settings(&path);
        fs::remove_file(&path).unwrap();
        let e = e.unwrap_err();
        let why = e.strip_prefix(&format!("{}: ", path.display())).unwrap();
        assert!(
            why.contains("[2J") && !why.contains(char::is_control),
            "{e}"
        );
    }

    fn device(s: &str) -> Result<DeviceConfig, String> {
        DeviceConfig::from_table(&s.parse().unwrap())
    }

    #[test]
    fn scroll_has_defaults_and_ranges() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let default = ScrollConfig {
            step: 15.0,
            window: 30.0,
            snap_angle: 15.0,
            release_angle: 35.0,
            idle_ms: 300,
        };
        assert_eq!(ScrollConfig::DEFAULT, default);
        assert_eq!(device("").unwrap().scroll, default);
        assert_eq!(device("[scroll]").unwrap().scroll, default);
        assert!(DeviceConfig::DEFAULT.non_default().is_empty());
        for ok in [
            "step = 0.01",
            "step = 1e6",
            "step = 20\nidle_ms = 1",
            "idle_ms = 60000",
            "window = 1",
            "window = 1e6",
            "snap_angle = 1e-6\nrelease_angle = 2e-6",
            "snap_angle = 44.8\nrelease_angle = 44.9",
            "snap_angle = 34.9",
            "release_angle = 15.1",
        ] {
            let s = device(&format!("[scroll]\n{ok}")).unwrap();
            let flat = s.non_default();
            assert_eq!(DeviceConfig::from_table(&nest(&flat)).unwrap(), s, "{ok}");
            assert_eq!(flat.len(), ok.lines().count(), "{ok}");
        }
        let whole = "scroll.idle_ms: must be a whole number from 1 to 60000";
        let snap = "scroll.snap_angle: must be at least 1e-6 degrees";
        let release = "scroll.release_angle: must be more than snap_angle and less than 45 degrees";
        for (bad, message) in [
            ("step = 0.009", "scroll.step: must be at least 0.01"),
            ("step = 0", "scroll.step: must be at least 0.01"),
            ("step = -15", "scroll.step: must be at least 0.01"),
            ("step = 1e7", "scroll.step: must be at most 1e6"),
            ("step = nan", "scroll.step: must be finite"),
            ("step = inf", "scroll.step: must be finite"),
            ("step = '15'", "scroll.step: expected a number, got string"),
            ("idle_ms = 0", whole),
            ("idle_ms = 60001", whole),
            ("idle_ms = 300.0", whole),
            ("idle_ms = '300'", whole),
            ("window = 0.9", "scroll.window: must be at least 1"),
            ("window = 1e7", "scroll.window: must be at most 1e6"),
            ("window = inf", "scroll.window: must be finite"),
            ("snap_angle = 0", snap),
            ("snap_angle = -15", snap),
            ("snap_angle = 9.9e-7", snap),
            ("snap_angle = 44\nrelease_angle = 45", release),
            ("release_angle = 45", release),
            ("snap_angle = nan", "scroll.snap_angle: must be finite"),
            ("snap_angle = 35", release),
            ("release_angle = 15", release),
            ("snap_angle = 30\nrelease_angle = 20", release),
            ("release_angle = 90", release),
            ("sens = 1", "scroll.sens: unknown key"),
        ] {
            assert_eq!(device(&format!("[scroll]\n{bad}")).unwrap_err(), message);
        }
    }

    /// What BTN_SIDE is bound to by `value`.
    fn binding(value: &str) -> Result<Binding, String> {
        let keys = device(&format!("[keys]\nBTN_SIDE = {value}"))?.keys;
        Ok(keys[&KeyCode::BTN_SIDE])
    }

    #[test]
    fn a_key_is_bound_to_a_key_or_to_the_way_into_a_mode() {
        let hold = |mode, tap, tap_ms| Binding::Hold { mode, tap, tap_ms };
        let middle = Some(KeyCode::BTN_MIDDLE);
        for (value, expected) in [
            ("'KEY_HOME'", Binding::Key(KeyCode::KEY_HOME)),
            ("'BTN_SIDE'", Binding::Key(KeyCode::BTN_SIDE)),
            ("{ hold = 'scroll' }", hold(Mode::Scroll, None, 200)),
            (
                "{ hold = 'scroll_x', tap_ms = 10000 }",
                hold(Mode::ScrollX, None, 10000),
            ),
            (
                "{ hold = 'scroll_y', tap = 'BTN_MIDDLE', tap_ms = 0 }",
                hold(Mode::ScrollY, middle, 0),
            ),
            ("{ toggle = 'scroll' }", Binding::Toggle(Mode::Scroll)),
            (
                "{ hold = 'scroll_snap_y' }",
                hold(Mode::ScrollSnapY, None, 200),
            ),
        ] {
            assert_eq!(binding(value), Ok(expected), "{value}");
        }
        assert!(device("").unwrap().keys.is_empty());
        assert!(device("[keys]").unwrap().keys.is_empty());
    }

    #[test]
    fn a_binding_without_a_meaning_is_refused() {
        let no_key = "is not the name of a key (such as BTN_SIDE or KEY_HOME)";
        let no_mode = "expected one of scroll, scroll_x, scroll_y, scroll_snap, scroll_snap_x, scroll_snap_y, got";
        let neither = "set exactly one of hold and toggle";
        let as_mode = "; for a scroll mode write { hold = \"scroll_y\" }";
        let whole = "tap_ms: must be a whole number from 0 to 10000";
        for (value, message) in [
            ("{ tap = 'BTN_MIDDLE' }", neither.into()),
            ("{ tap_ms = 100 }", neither.into()),
            ("{ hold = 'scroll', toggle = 'scroll' }", neither.into()),
            ("{}", neither.into()),
            (
                "{ toggle = 'scroll', tap = 'BTN_MIDDLE' }",
                "tap: unknown key".into(),
            ),
            (
                "{ toggle = 'scroll', tap_ms = 100 }",
                "tap_ms: unknown key".into(),
            ),
            ("'HOME'", format!("\"HOME\" {no_key}")),
            ("'scroll_y'", format!("\"scroll_y\" {no_key}{as_mode}")),
            ("'key_home'", format!("\"key_home\" {no_key}")),
            ("''", format!("\"\" {no_key}")),
            (
                "{ hold = 'scroll', tap = 'MIDDLE' }",
                format!("tap: \"MIDDLE\" {no_key}"),
            ),
            (
                "{ hold = 'scroll', tap = 274 }",
                "tap: expected the name of a key".into(),
            ),
            ("{ hold = 'pan' }", format!("hold: {no_mode} \"pan\"")),
            ("{ hold = 1 }", format!("hold: {no_mode} 1")),
            (
                "{ toggle = 'KEY_HOME' }",
                format!("toggle: {no_mode} \"KEY_HOME\""),
            ),
            ("{ hold = 'scroll', tap_ms = -1 }", whole.into()),
            ("{ hold = 'scroll', tap_ms = 10001 }", whole.into()),
            ("{ hold = 'scroll', tap_ms = 1.5 }", whole.into()),
            (
                "{ hold = 'scroll', after = 1 }",
                "after: unknown key".into(),
            ),
            (
                "['KEY_A', 'KEY_B']",
                "expected the name of a key or a table, got array".into(),
            ),
            (
                "1",
                "expected the name of a key or a table, got integer".into(),
            ),
        ] {
            let message: String = message;
            assert_eq!(
                binding(value),
                Err(format!("keys.BTN_SIDE: {message}")),
                "{value}"
            );
        }
        // A table as the mode has no meaning yet either.
        let e = binding("{ hold = { left = 'KEY_BACK' } }").unwrap_err();
        assert!(
            e.starts_with(&format!("keys.BTN_SIDE: hold: {no_mode}")),
            "{e}"
        );
    }

    #[test]
    fn the_key_that_is_bound_is_one_key_by_its_name() {
        for (bad, message) in [
            ("SIDE = 'KEY_HOME'", "\"SIDE\" is not the name of a key"),
            (
                "btn_side = 'KEY_HOME'",
                "\"btn_side\" is not the name of a key",
            ),
            (
                "'BTN_SIDE+BTN_EXTRA' = 'KEY_HOME'",
                "\"BTN_SIDE+BTN_EXTRA\" is not the name of a key",
            ),
            // Two names of one key.
            (
                "KEY_ZOOM = 'KEY_A'\nKEY_FULL_SCREEN = 'KEY_B'",
                "is bound twice",
            ),
        ] {
            let e = device(&format!("[keys]\n{bad}")).unwrap_err();
            assert!(e.starts_with("keys.") && e.contains(message), "{bad}: {e}");
        }
    }

    const KEYS_FILE: &str = "[keys]
BTN_SIDE = 'KEY_HOME'
BTN_EXTRA = { hold = 'scroll_y', tap = 'BTN_MIDDLE', tap_ms = 150 }
BTN_FORWARD = { hold = 'scroll' }
BTN_TASK = { toggle = 'scroll_x' }
";

    #[test]
    fn keys_are_written_as_they_are_read() {
        let s = device(KEYS_FILE).unwrap();
        assert_eq!(s.keys.len(), 4);
        let written = nest(&s.non_default());
        assert_eq!(device(&file_text(&written)).unwrap(), s);
        // Without the time that is the default.
        assert_eq!(
            written["keys"]["BTN_FORWARD"],
            Value::Table("hold = 'scroll'".parse().unwrap())
        );
    }

    #[test]
    fn names_are_restricted() {
        assert!(valid_name("mx-ergo") && valid_name("test_1"));
        assert!(valid_name(&"c".repeat(61)) && !valid_name(&"c".repeat(62)));
        for bad in ["", "../x", "a/b", "a b", ".x", "a@b", "-d"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
