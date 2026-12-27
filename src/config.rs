use crate::curve::{Curve, PointerConfig};
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use toml::{Table, Value};

pub const BASE_DIR: &str = "/etc/agogica";
pub const RUN_DIR: &str = "/run/agogica";
const MAX_FILE_LEN: u64 = 1 << 16;
const MAX_ANGLE: f64 = 180.0;
/// Past this the two axes come close to one line, and at 90 they are one.
const MAX_ANGLE_DIFFERENCE: f64 = 45.0;
/// With numbers up to this and steps down to that, no frame overflows an f64.
const MAX_NUMBER: f64 = 1e6;
const MIN_STEP: f64 = 1e-6;
/// Every key of `[pointer]`, in the order they are shown.
pub const KEYS: [&str; 14] = [
    "mode", "sens", "sens_x", "sens_y", "calib", "calib_x", "calib_y", "angle_x", "angle_y",
    "accel", "offset", "cap", "step", "points",
];
/// Those that belong to one mode.
const CURVE_KEYS: [&str; 5] = ["accel", "offset", "cap", "step", "points"];
/// Those that multiply, in the order of the fields.
const FACTORS: [&str; 6] = ["sens", "sens_x", "sens_y", "calib", "calib_x", "calib_y"];

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn base_path(name: &str) -> PathBuf {
    PathBuf::from(BASE_DIR).join(format!("{name}.toml"))
}

pub fn override_path(name: &str) -> PathBuf {
    PathBuf::from(RUN_DIR).join(format!("{name}.toml"))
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
fn take(t: &mut Table, key: &str, default: Option<f64>) -> Result<f64, String> {
    match t.remove(key) {
        Some(v) => number(&v, key),
        None => default.ok_or_else(|| format!("{key}: missing")),
    }
}

/// A factor, 1 when it is left out.
fn factor(t: &mut Table, key: &str) -> Result<f64, String> {
    let x = take(t, key, Some(1.0))?;
    ensure(x > 0.0, key, "must be positive")?;
    Ok(x)
}

fn angle(t: &mut Table, key: &str) -> Result<f64, String> {
    let x = take(t, key, Some(0.0))?;
    ensure(
        x.abs() <= MAX_ANGLE,
        key,
        &format!("must be from -{MAX_ANGLE} to {MAX_ANGLE} degrees"),
    )?;
    Ok(x)
}

impl PointerConfig {
    pub fn from_table(t: &Table) -> Result<PointerConfig, String> {
        let t = &mut t.clone();
        let mode = match t.remove("mode") {
            Some(Value::String(s)) => Some(s),
            Some(_) => return Err("mode: expected a string".into()),
            None => None,
        };
        let [sens, sens_x, sens_y, calib, calib_x, calib_y] = FACTORS.map(|key| factor(t, key));
        let (angle_x, angle_y) = (angle(t, "angle_x")?, angle(t, "angle_y")?);
        // The determinant of the matrix is cos(angle_x - angle_y), which also covers
        // pairs like 179 and -179 that are 2 degrees apart.
        ensure(
            (angle_x - angle_y).to_radians().cos() >= MAX_ANGLE_DIFFERENCE.to_radians().cos(),
            "angle_x, angle_y",
            &format!("must be within {MAX_ANGLE_DIFFERENCE} degrees of each other"),
        )?;
        let curve = match mode.as_deref() {
            None => Curve::Identity,
            Some("linear") => {
                let accel = take(t, "accel", None)?;
                ensure(accel >= 0.0, "accel", "must not be negative")?;
                let offset = take(t, "offset", None)?;
                ensure(offset >= 0.0, "offset", "must not be negative")?;
                let cap = t.remove("cap").map(|v| number(&v, "cap")).transpose()?;
                ensure(
                    cap.is_none_or(|c| c >= 1.0),
                    "cap",
                    "must be at least 1 (a gain of 1 is no acceleration)",
                )?;
                Curve::Linear { accel, offset, cap }
            }
            Some("lut") => {
                let step = take(t, "step", None)?;
                ensure(
                    step >= MIN_STEP,
                    "step",
                    &format!("must be at least {MIN_STEP:e}"),
                )?;
                let points = match t.remove("points") {
                    Some(Value::Array(a)) => a
                        .iter()
                        .map(|p| number(p, "points"))
                        .collect::<Result<Vec<f64>, String>>()?,
                    Some(_) => return Err("points: expected an array".into()),
                    None => return Err("points: missing".into()),
                };
                ensure(points.len() >= 2, "points", "need at least 2 points")?;
                // From 0 and never down, so none is negative.
                ensure(points[0] == 0.0, "points", "the first point must be 0")?;
                ensure(
                    points.windows(2).all(|w| w[0] <= w[1]),
                    "points",
                    "must not decrease",
                )?;
                Curve::Lut { step, points }
            }
            Some(other) => return Err(format!("mode: unknown mode {other:?} (linear or lut)")),
        };
        if let Some(k) = t.keys().next() {
            return Err(match mode {
                Some(mode) => format!("{k:?}: unknown key for mode {mode}"),
                None if CURVE_KEYS.contains(&k.as_str()) => format!("{k}: needs mode"),
                None => format!("{k:?}: unknown key"),
            });
        }
        Ok(PointerConfig {
            sens: sens?,
            sens_x: sens_x?,
            sens_y: sens_y?,
            calib: calib?,
            calib_x: calib_x?,
            calib_y: calib_y?,
            angle_x,
            angle_y,
            curve,
        })
    }

    /// As a settings file has them: the factors and angles only where they are not the
    /// default.
    pub fn to_table(&self) -> Table {
        let mut t = self.full_table();
        let defaults = FACTORS.map(|key| (key, 1.0)).into_iter();
        for (key, default) in defaults.chain([("angle_x", 0.0), ("angle_y", 0.0)]) {
            if t[key].as_float() == Some(default) {
                t.remove(key);
            }
        }
        t
    }

    /// Every key that has a value.
    pub fn full_table(&self) -> Table {
        let mut t = Table::new();
        for (key, x) in [
            ("sens", self.sens),
            ("sens_x", self.sens_x),
            ("sens_y", self.sens_y),
            ("calib", self.calib),
            ("calib_x", self.calib_x),
            ("calib_y", self.calib_y),
            ("angle_x", self.angle_x),
            ("angle_y", self.angle_y),
        ] {
            t.insert(key.into(), x.into());
        }
        let mut put = |key: &str, v: Value| t.insert(key.into(), v);
        match &self.curve {
            Curve::Identity => {}
            Curve::Linear { accel, offset, cap } => {
                put("mode", "linear".into());
                put("accel", (*accel).into());
                put("offset", (*offset).into());
                if let Some(c) = cap {
                    put("cap", (*c).into());
                }
            }
            Curve::Lut { step, points } => {
                put("mode", "lut".into());
                put("step", (*step).into());
                put(
                    "points",
                    Value::Array(points.iter().map(|p| Value::Float(*p)).collect()),
                );
            }
        }
        t
    }
}

/// One device's settings file, a table for each part. A part that is left out is as an
/// empty table: every key at its default, which for `[pointer]` changes nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceConfig {
    pub pointer: PointerConfig,
}

impl DeviceConfig {
    pub fn from_table(t: &Table) -> Result<DeviceConfig, String> {
        if let Some(k) = t.keys().find(|k| *k != "pointer") {
            return Err(format!("{k:?}: unknown key outside [pointer]"));
        }
        let pointer = match t.get("pointer") {
            Some(Value::Table(p)) => PointerConfig::from_table(p),
            Some(_) => return Err("pointer: expected a table".into()),
            None => PointerConfig::from_table(&Table::new()),
        };
        let pointer = pointer.map_err(|e| format!("pointer.{e}"))?;
        Ok(DeviceConfig { pointer })
    }
}

/// The text of a file with this `[pointer]`.
pub fn file_text(pointer: Table) -> String {
    let file = Table::from_iter([("pointer".to_string(), Value::Table(pointer))]);
    toml::to_string(&file).expect("numbers, strings and arrays of numbers")
}

/// Reads a TOML file without trusting what is at the path: a FIFO would block for ever,
/// and a device such as /dev/zero never ends. `follow` is for the files that are links by
/// design (NixOS links /etc into the store), and not for those others can place.
fn read(path: &Path, follow: bool) -> io::Result<Table> {
    let flags = libc::O_NONBLOCK | if follow { 0 } else { libc::O_NOFOLLOW };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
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
    text.parse().map_err(io::Error::other)
}

pub fn read_settings(path: &Path) -> Result<DeviceConfig, String> {
    read(path, true)
        .map_err(|e| e.to_string())
        .and_then(|table| DeviceConfig::from_table(&table))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The settings in force, the same for the daemon and for every command.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// As configured.
    pub base: DeviceConfig,
    /// The temporary changes: the override's keys of `[pointer]`, none when it is
    /// passed over.
    pub changes: Table,
    /// The base with the changes laid over it.
    pub settings: DeviceConfig,
    /// Why the override was passed over, when there is one and it cannot be used.
    pub ignored: Option<String>,
}

/// Lays `over` on `under`. When it names another mode than `mode`, the one in force if
/// there is one, the keys of that mode's curve go first.
fn lay(under: &mut Table, mode: Option<&Value>, over: Table) {
    if over.get("mode").is_some_and(|m| Some(m) != mode) {
        under.retain(|key, _| !CURVE_KEYS.contains(&key));
    }
    under.extend(over);
}

impl Resolved {
    pub fn new(base: DeviceConfig, changes: Table) -> Result<Resolved, String> {
        let mut table = base.pointer.to_table();
        let mode = table.get("mode").cloned();
        lay(&mut table, mode.as_ref(), changes.clone());
        let pointer = PointerConfig::from_table(&table).map_err(|e| format!("pointer.{e}"))?;
        Ok(Resolved {
            base,
            changes,
            settings: DeviceConfig { pointer },
            ignored: None,
        })
    }

    /// Which settings are in force, as the journal says it.
    pub fn state(&self) -> &'static str {
        if self.changes.is_empty() {
            "configured settings"
        } else {
            "temporary changes"
        }
    }
}

/// `file` is the override, `None` when there is none. One that cannot be read, or that
/// does not give valid settings over this base, is passed over as a whole, so that the
/// settings in force are either the configured ones or what a `try` accepted.
fn resolved(base: DeviceConfig, file: Result<Option<Table>, String>) -> Resolved {
    let loaded = file.and_then(|file| {
        let changes = match file {
            None => Table::new(),
            Some(mut file) => match file.remove("pointer") {
                Some(Value::Table(pointer)) if file.is_empty() => pointer,
                _ => return Err("expected a [pointer] table and nothing else".into()),
            },
        };
        Resolved::new(base.clone(), changes)
    });
    loaded.unwrap_or_else(|why| {
        // The reason quotes a file that others may have written: on one short line and
        // without control characters, it can neither write to a terminal nor forge a
        // line of the journal.
        let why = why
            .chars()
            .take(200)
            .map(|c| if c.is_control() { ' ' } else { c });
        Resolved {
            settings: base.clone(),
            base,
            changes: Table::new(),
            ignored: Some(why.collect()),
        }
    })
}

fn no_settings(name: &str) -> String {
    let base = base_path(name);
    format!("{name}: no such device (no {})", base.display())
}

pub fn resolve(name: &str) -> Result<Resolved, String> {
    if !base_path(name).exists() {
        return Err(no_settings(name));
    }
    let base = read_settings(&base_path(name))?;
    let path = override_path(name);
    let file = match read(&path, false) {
        Ok(table) => Ok(Some(table)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    let mut resolved = resolved(base, file);
    resolved.ignored = resolved
        .ignored
        .map(|why| format!("{}: {why}", path.display()));
    Ok(resolved)
}

fn pointer_key(text: &str) -> Result<&str, String> {
    text.strip_prefix("pointer.")
        .filter(|key| !key.is_empty())
        .ok_or_else(|| format!("{text:?}: expected pointer.KEY"))
}

/// The value of a `try` argument: one TOML value, or a bare word as a string (`mode=lut`).
fn value(text: &str) -> Result<Value, String> {
    match format!("v = {text}").parse::<Table>() {
        Ok(mut t) if t.len() == 1 => Ok(t.remove("v").unwrap()),
        Ok(_) => Err("expected one value".into()),
        Err(_) => Ok(Value::String(text.to_string())),
    }
}

/// `try`: the given `pointer.KEY=VALUE` laid over the changes there are.
pub fn assign(r: &Resolved, args: &[String]) -> Result<Resolved, String> {
    let mut given = Table::new();
    for a in args {
        let (k, v) = a
            .split_once('=')
            .ok_or_else(|| format!("{a:?}: expected pointer.KEY=VALUE"))?;
        let key = pointer_key(k.trim())?;
        let v = value(v.trim()).map_err(|e| format!("pointer.{key}: {e}"))?;
        if given.insert(key.to_string(), v).is_some() {
            return Err(format!("pointer.{key}: given twice"));
        }
    }
    let mut changes = r.changes.clone();
    lay(
        &mut changes,
        r.settings.pointer.to_table().get("mode"),
        given,
    );
    Resolved::new(r.base.clone(), changes)
}

/// `reset` with keys: those keys back to what is configured.
pub fn unassign(r: &Resolved, keys: &[String]) -> Result<Resolved, String> {
    let mut changes = r.changes.clone();
    for k in keys {
        let key = pointer_key(k)?;
        // A key named twice was there the first time.
        if changes.remove(key).is_some() || r.changes.contains_key(key) {
            continue;
        }
        let configured = r.base.pointer.to_table().contains_key(key);
        let in_force = r.settings.pointer.full_table().contains_key(key);
        return Err(if configured && !in_force {
            format!(
                "pointer.{key} has no value because pointer.mode is changed: reset pointer.mode"
            )
        } else {
            format!("pointer.{key} has no temporary change")
        });
    }
    Resolved::new(r.base.clone(), changes.clone()).map_err(|e| {
        let of_curve = |key: &&String| CURVE_KEYS.contains(&key.as_str());
        let curve: Vec<String> = changes.keys().filter(of_curve).cloned().collect();
        if changes.contains_key("mode") || !r.changes.contains_key("mode") || curve.is_empty() {
            format!("the changes that are left are not valid without those keys: {e}")
        } else {
            format!(
                "pointer.mode cannot be reset alone: with it, reset the changed keys of its curve, pointer.{}",
                curve.join(" pointer.")
            )
        }
    })
}

/// Writes the override, or removes it when no change is left.
pub fn write_override(name: &str, changes: &Table) -> Result<(), String> {
    if changes.is_empty() {
        return remove_override(name);
    }
    let text = file_text(changes.clone());
    if text.len() as u64 > MAX_FILE_LEN {
        return Err(format!("the changes are larger than {MAX_FILE_LEN} bytes"));
    }
    let path = override_path(name);
    // Others can write to the directory: the name is one they cannot guess, and
    // create_new takes neither a file nor a link that is already there.
    let random = RandomState::new().build_hasher().finish();
    let tmp = path.with_file_name(format!(".{name}.{random:016x}.tmp"));
    let result = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.set_permissions(fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("{}: {e}", path.display()))
}

pub fn remove_override(name: &str) -> Result<(), String> {
    let path = override_path(name);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("{}: {e}", path.display())),
        Err(_) if base_path(name).exists() => Ok(()),
        Err(_) => Err(no_settings(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<PointerConfig, String> {
        PointerConfig::from_table(&s.parse::<Table>().unwrap())
    }

    fn base() -> DeviceConfig {
        DeviceConfig {
            pointer: PointerConfig::example_trackball(),
        }
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rejects_bad_input() {
        let ok = "mode='linear'\nsens=1\naccel=0.1\noffset=1\n";
        assert!(parse(ok).is_ok());
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,2,2,3]").is_ok());
        assert!(parse("mode='lut'\nsens=1e6\nstep=1e-6\npoints=[0,1e6]").is_ok());
        assert!(parse("mode='linear'\naccel=0.1\noffset=1").is_ok());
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
            "mode='linear'\nsens=1\naccel=0.1",
            "mode='linear'\nsens=1\noffset=1",
            "mode='lut'\nsens=1\nstep=1\npoints=[1]",
            "mode='lut'\nsens=1\nstep=1\npoints=[]",
            "mode='lut'\nsens=1\nstep=0\npoints=[1,2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,-2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,nan]",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,2]\naccel=1",
            "mode='lut'\nsens=1\nstep=1\npoints=[1,2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[0,4,2]",
            "mode='lut'\nsens=1\nstep=1\npoints=[0,-1]",
            "mode='linear'\nsens=1e7\naccel=0.1\noffset=1",
            "mode='linear'\nsens=1\naccel=0.1\noffset=1\ncap=1e7",
            "mode='lut'\nsens=1\nstep=1e-7\npoints=[0,1]",
        ] {
            assert!(parse(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn axis_factors_default_to_one_and_round_trip() {
        let s = parse("mode='linear'\nsens=0.12\naccel=0.6\noffset=1.6\ncap=10.0").unwrap();
        assert_eq!(s, PointerConfig::example_trackball());
        assert!(s.to_table().get("sens_x").is_none());
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=0\nsens_y=1.5").unwrap();
        assert_eq!((s.sens_x, s.sens_y), (1.0, 1.5));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        let s = parse("mode='linear'\naccel=0\noffset=0\ncalib=2\ncalib_x=0.5").unwrap();
        assert_eq!(
            (s.sens, s.calib, s.calib_x, s.calib_y),
            (1.0, 2.0, 0.5, 1.0)
        );
        assert_eq!(s.to_table().keys().len(), 5);
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        for bad in [
            "sens=0",
            "sens_x=0",
            "sens_y=-1",
            "sens_x=nan",
            "sens_y='2'",
            "calib=0",
            "calib_x=0",
            "calib_y=-1",
            "domain_x=1",
        ] {
            assert!(
                parse(&format!("mode='linear'\naccel=0\noffset=0\n{bad}")).is_err(),
                "{bad}"
            );
        }
        assert!(parse("mode='lut'\nsens=1\nstep=1\npoints=[0,1]\nsens_x=2").is_ok());
    }

    #[test]
    fn angles_default_to_zero_and_round_trip() {
        assert!(
            PointerConfig::example_trackball()
                .to_table()
                .get("angle_x")
                .is_none()
        );
        let flat = "mode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(&format!("{flat}angle_x=-10\nangle_y=3.5")).unwrap();
        assert_eq!((s.angle_x, s.angle_y), (-10.0, 3.5));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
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
    fn without_a_mode_there_is_no_curve_and_its_keys_are_refused() {
        assert_eq!(parse("").unwrap(), PointerConfig::FLAT);
        assert!(PointerConfig::FLAT.to_table().is_empty());
        let s = parse("sens=0.5\ncalib_y=2").unwrap();
        assert_eq!((s.sens, s.calib_y, &s.curve), (0.5, 2.0, &Curve::Identity));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        for key in CURVE_KEYS {
            let value = if key == "points" { "[0, 1]" } else { "1" };
            let e = parse(&format!("sens=0.5\n{key}={value}")).unwrap_err();
            assert_eq!(e, format!("{key}: needs mode"));
        }
        assert_eq!(parse("bogus=1").unwrap_err(), "\"bogus\": unknown key");
    }

    #[test]
    fn table_round_trip() {
        for s in [
            PointerConfig::example_trackball(),
            parse("mode='lut'\nsens=1\nstep=1.5\npoints=[0,1,3]").unwrap(),
        ] {
            assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        }
    }

    #[test]
    fn a_settings_file_is_one_pointer_table() {
        let parse = |s: &str| DeviceConfig::from_table(&s.parse().unwrap());
        let pointer = "[pointer]\nmode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(pointer).unwrap();
        assert_eq!(parse(&file_text(s.pointer.to_table())).unwrap(), s);
        assert_eq!(parse("").unwrap().pointer, PointerConfig::FLAT);
        assert_eq!(parse("[pointer]").unwrap().pointer, PointerConfig::FLAT);
        for bad in [
            "pointer=1",
            "[pointer]\nmode='linear'",
            "[pointer]\naccel=1",
            "mode='linear'\nsens=1\naccel=0\noffset=0",
            &format!("{pointer}[scroll]\nsens=1"),
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_small_regular_file_is_read() {
        let dir = std::env::temp_dir().join(format!("agogica-read-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name);
        let settings = file_text(base().pointer.to_table());
        fs::write(at("good"), &settings).unwrap();
        fs::write(
            at("huge"),
            format!("{settings}{}", "#\n".repeat(MAX_FILE_LEN as usize)),
        )
        .unwrap();
        std::os::unix::fs::symlink(at("good"), at("link")).unwrap();
        let fifo = std::ffi::CString::new(at("fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let results = [
            read(&at("good"), false).is_ok(),
            read(&at("link"), true).is_ok(),
            read(&at("link"), false).is_err(),
            // Without O_NONBLOCK this one would never return.
            read(&at("fifo"), false).is_err(),
            read(&at("huge"), false).is_err(),
            read(&dir, false).is_err(),
            read(&at("none"), false).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        ];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(results, [true; 7]);
    }

    fn configured() -> Resolved {
        resolved(base(), Ok(None))
    }

    fn with_override(file: &str) -> Resolved {
        resolved(base(), Ok(Some(file.parse().unwrap())))
    }

    fn keys(r: &Resolved) -> Vec<&str> {
        r.changes.keys().map(String::as_str).collect()
    }

    const LUT: [&str; 3] = [
        "pointer.mode=lut",
        "pointer.step=1",
        "pointer.points=[0, 1, 3]",
    ];

    #[test]
    fn the_override_is_laid_over_the_base_key_by_key() {
        assert_eq!(configured().settings, base());
        assert_eq!(configured().state(), "configured settings");
        let r = with_override("[pointer]\nsens = 0.5\naccel = 1");
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.5, 1.0, 1.6, Some(10.0))
        );
        assert_eq!((r.state(), &r.ignored), ("temporary changes", &None));
        assert_eq!((keys(&r), &r.base), (vec!["accel", "sens"], &base()));
    }

    #[test]
    fn an_override_with_another_mode_takes_the_place_of_the_base_curve() {
        let r = with_override("[pointer]\nmode = 'lut'\nstep = 1\npoints = [0, 1, 3]\nsens_y = 2");
        let lut = parse("mode='lut'\nsens=0.12\nsens_y=2\nstep=1\npoints=[0,1,3]").unwrap();
        assert_eq!((r.settings.pointer, r.ignored), (lut, None));
        let r = with_override("[pointer]\nmode = 'linear'\naccel = 1");
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.12, 1.0, 1.6, Some(10.0))
        );
    }

    #[test]
    fn an_override_that_cannot_be_used_is_passed_over_as_a_whole() {
        let unreadable = resolved(base(), Err("not a regular file".into()));
        assert_eq!(unreadable.ignored.as_deref(), Some("not a regular file"));
        for bad in [
            "sens = 1",
            "pointer = 1",
            "[pointer]\nsens = 0.5\n[scroll]\nsens = 1",
            "[pointer]\nsens = 0.5\naccel = -1",
            "[pointer]\nsens = 0.5\nstep = 1",
            "[pointer]\nsens = 0.5\nmode = 'lut'",
            "[pointer]\nsens = 0.5\nbogus = 1",
            "[pointer]\nsens = 0.5\ncap = inf",
        ] {
            let r = with_override(bad);
            assert!(r.ignored.is_some(), "{bad}");
            assert_eq!(
                (&r.settings, keys(&r), r.state()),
                (&base(), vec![], "configured settings"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_reason_an_override_is_passed_over_is_one_short_line_of_plain_text() {
        let r = with_override("[pointer]\n\"\\u001b[2J\\nforged\" = 1");
        let why = r.ignored.unwrap();
        assert!(why.contains("\\u{1b}[2J\\nforged"), "{why}");
        let long = resolved(base(), Err("\x1b[2J\nforged ".repeat(100)))
            .ignored
            .unwrap();
        assert!(
            long.len() <= 200 && !long.contains(char::is_control),
            "{long}"
        );
    }

    #[test]
    fn try_adds_to_the_changes_there_are() {
        let r = assign(&configured(), &args(&["pointer.sens=0.2", "pointer.cap=5"])).unwrap();
        let r = assign(&r, &args(&["pointer.accel = 1"])).unwrap();
        assert_eq!(keys(&r), ["accel", "cap", "sens"]);
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.2, 1.0, 1.6, Some(5.0))
        );
        assert_eq!(with_override(&file_text(r.changes.clone())), r);
    }

    #[test]
    fn a_change_stays_one_when_the_configured_value_comes_to_equal_it() {
        let r = assign(&configured(), &args(&["pointer.sens=0.5"])).unwrap();
        let pointer = PointerConfig::linear(0.5, 0.6, 1.6, Some(10.0));
        let rebuilt = resolved(
            DeviceConfig { pointer },
            Ok(Some(file_text(r.changes).parse().unwrap())),
        );
        assert_eq!(
            (keys(&rebuilt), rebuilt.state()),
            (vec!["sens"], "temporary changes")
        );
        assert_eq!(rebuilt.settings, rebuilt.base);
        let same = assign(&configured(), &args(&["pointer.sens=0.12"])).unwrap();
        assert_eq!(keys(&same), ["sens"]);
    }

    #[test]
    fn try_with_a_new_mode_drops_the_changes_to_the_old_curve() {
        let r = assign(
            &configured(),
            &args(&["pointer.accel=1", "pointer.sens_y=1.5"]),
        )
        .unwrap();
        let r = assign(&r, &args(&LUT)).unwrap();
        assert_eq!(keys(&r), ["mode", "points", "sens_y", "step"]);
        assert_eq!(
            (r.settings.pointer.sens, r.settings.pointer.sens_y),
            (0.12, 1.5)
        );
        let r = assign(&r, &args(&["pointer.mode=linear"])).unwrap();
        assert_eq!(keys(&r), ["mode", "sens_y"]);
        assert_eq!(r.settings.pointer.curve, base().pointer.curve);
        assert!(assign(&configured(), &args(&["pointer.mode=lut"])).is_err());
    }

    #[test]
    fn a_base_without_a_mode_takes_one_as_a_change_and_gives_it_back_on_reset() {
        let flat = || resolved(DeviceConfig::from_table(&Table::new()).unwrap(), Ok(None));
        let linear = ["pointer.mode=linear", "pointer.accel=1", "pointer.offset=2"];
        let r = assign(&flat(), &args(&linear)).unwrap();
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(1.0, 1.0, 2.0, None)
        );
        assert_eq!(
            resolved(
                flat().base,
                Ok(Some(file_text(r.changes.clone()).parse().unwrap()))
            ),
            r
        );
        let lut = assign(&r, &args(&LUT)).unwrap();
        assert_eq!(keys(&lut), ["mode", "points", "step"]);
        assert_eq!(
            unassign(&r, &args(&["pointer.mode"])).unwrap_err(),
            "pointer.mode cannot be reset alone: with it, reset the changed keys of its curve, pointer.accel pointer.offset"
        );
        let keys = linear.map(|a| a.split_once('=').unwrap().0);
        assert_eq!(unassign(&r, &args(&keys)).unwrap(), flat());
        for bad in [&["pointer.accel=1"][..], &["pointer.mode=linear"]] {
            assert!(assign(&flat(), &args(bad)).is_err(), "{bad:?}");
        }
        let passed_over = resolved(
            flat().base,
            Ok(Some("[pointer]\naccel = 1".parse().unwrap())),
        );
        assert_eq!(
            passed_over.ignored.as_deref(),
            Some("pointer.accel: needs mode")
        );
        assert_eq!(passed_over.settings, flat().base);
    }

    #[test]
    fn reset_of_keys_puts_those_back_to_the_configured_values() {
        let r = assign(&configured(), &args(&["pointer.sens=0.5", "pointer.cap=5"])).unwrap();
        let capped = unassign(&r, &args(&["pointer.cap", "pointer.cap"])).unwrap();
        assert_eq!(keys(&capped), ["sens"]);
        assert_eq!(
            capped.settings.pointer,
            PointerConfig::linear(0.5, 0.6, 1.6, Some(10.0))
        );
        assert_eq!(
            unassign(&r, &args(&["pointer.cap", "pointer.sens"])).unwrap(),
            configured()
        );
        for (bad, message) in [
            ("pointer.accel", "pointer.accel has no temporary change"),
            ("sens", "\"sens\": expected pointer.KEY"),
        ] {
            assert_eq!(unassign(&r, &args(&[bad])).unwrap_err(), message);
        }
    }

    #[test]
    fn reset_says_which_keys_go_together_with_a_changed_mode() {
        let r = assign(&configured(), &args(&LUT)).unwrap();
        for (keys, message) in [
            (
                &["pointer.mode"][..],
                "pointer.mode cannot be reset alone: with it, reset the changed keys of its curve, pointer.points pointer.step",
            ),
            (
                &["pointer.mode", "pointer.step"],
                "pointer.mode cannot be reset alone: with it, reset the changed keys of its curve, pointer.points",
            ),
            (
                &["pointer.accel"],
                "pointer.accel has no value because pointer.mode is changed: reset pointer.mode",
            ),
            (
                &["pointer.step"],
                "the changes that are left are not valid without those keys: pointer.step: missing",
            ),
        ] {
            assert_eq!(unassign(&r, &args(keys)).unwrap_err(), message);
        }
        assert_eq!(
            unassign(&r, &args(&LUT.map(|a| a.split_once('=').unwrap().0))).unwrap(),
            configured()
        );
    }

    #[test]
    fn try_rejects_bad_values() {
        for bad in [
            &["pointer.sens=nan"][..],
            &["pointer.sens=-1"],
            &["pointer.bogus=1"],
            &["pointer.sens"],
            &["sens=1"],
            &["scroll.sens=1"],
            &["pointer.sens=abc"],
            &["pointer.step=1"],
            &["pointer.cap="],
            &["pointer.cap=inf"],
            &["pointer.mode=lut", "pointer.mode=linear"],
            &["pointer.sens=1", "pointer.sens=1"],
            &["pointer.sens=1\naccel = 2"],
            &["pointer.sens=1\n[pointer]"],
        ] {
            assert!(assign(&configured(), &args(bad)).is_err(), "{bad:?}");
        }
        let e = assign(&configured(), &args(&["pointer.\x1b[2J=1"])).unwrap_err();
        assert_eq!(e, "pointer.\"\\u{1b}[2J\": unknown key for mode linear");
    }

    #[test]
    fn an_override_larger_than_what_is_read_is_not_written() {
        let points = Value::Array(vec![Value::Float(0.5); MAX_FILE_LEN as usize / 4]);
        let changes = Table::from_iter([("points".to_string(), points)]);
        let e = write_override("-not-a-name", &changes).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn names_are_restricted() {
        assert!(valid_name("mx-ergo") && valid_name("test_1"));
        for bad in ["", "../x", "a/b", "a b", ".x", "a@b", "-d"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
