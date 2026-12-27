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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Base,
    Override,
}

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

fn positive(t: &mut Table, key: &str, default: Option<f64>) -> Result<f64, String> {
    let x = take(t, key, default)?;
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
            Some(Value::String(s)) => s,
            Some(_) => return Err("mode: expected a string".into()),
            None => return Err("mode: missing".into()),
        };
        let sens = positive(t, "sens", None)?;
        let (sens_x, sens_y) = (
            positive(t, "sens_x", Some(1.0))?,
            positive(t, "sens_y", Some(1.0))?,
        );
        let (domain_x, domain_y) = (
            positive(t, "domain_x", Some(1.0))?,
            positive(t, "domain_y", Some(1.0))?,
        );
        let (angle_x, angle_y) = (angle(t, "angle_x")?, angle(t, "angle_y")?);
        // The determinant of the matrix is cos(angle_x - angle_y), which also covers
        // pairs like 179 and -179 that are 2 degrees apart.
        ensure(
            (angle_x - angle_y).to_radians().cos() >= MAX_ANGLE_DIFFERENCE.to_radians().cos(),
            "angle_x, angle_y",
            &format!("must be within {MAX_ANGLE_DIFFERENCE} degrees of each other"),
        )?;
        let curve = match mode.as_str() {
            "linear" => {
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
            "lut" => {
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
            other => return Err(format!("mode: unknown mode {other:?} (linear or lut)")),
        };
        if let Some(k) = t.keys().next() {
            return Err(format!("{k}: unknown key for mode {mode}"));
        }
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

    /// Every key but those of the curve, which a new mode replaces.
    fn table_without_curve(&self) -> Table {
        let mut t = Table::from_iter([("sens".to_string(), Value::Float(self.sens))]);
        for (key, x, default) in [
            ("sens_x", self.sens_x, 1.0),
            ("sens_y", self.sens_y, 1.0),
            ("domain_x", self.domain_x, 1.0),
            ("domain_y", self.domain_y, 1.0),
            ("angle_x", self.angle_x, 0.0),
            ("angle_y", self.angle_y, 0.0),
        ] {
            if x != default {
                t.insert(key.into(), x.into());
            }
        }
        t
    }

    pub fn to_table(&self) -> Table {
        let mut t = self.table_without_curve();
        let mut put = |key: &str, v: Value| t.insert(key.into(), v);
        match &self.curve {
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

/// One device's settings file, a table for each part.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceConfig {
    pub pointer: PointerConfig,
}

impl DeviceConfig {
    pub fn from_table(t: &Table) -> Result<DeviceConfig, String> {
        if let Some(k) = t.keys().find(|k| *k != "pointer") {
            return Err(format!("{k}: unknown key outside [pointer]"));
        }
        let pointer = match t.get("pointer") {
            Some(Value::Table(p)) => {
                PointerConfig::from_table(p).map_err(|e| format!("pointer.{e}"))?
            }
            Some(_) => return Err("pointer: expected a table".into()),
            None => return Err("pointer: missing".into()),
        };
        Ok(DeviceConfig { pointer })
    }

    pub fn to_table(&self) -> Table {
        Table::from_iter([("pointer".to_string(), Value::Table(self.pointer.to_table()))])
    }
}

/// Reads a settings file without trusting what is at the path: a FIFO would block for
/// ever, and a device such as /dev/zero never ends. `follow` is for the files that are
/// links by design (NixOS links /etc into the store), and not for those others can place.
fn read(path: &Path, follow: bool) -> io::Result<DeviceConfig> {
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
    let table = text.parse::<Table>().map_err(io::Error::other)?;
    DeviceConfig::from_table(&table).map_err(io::Error::other)
}

pub fn read_settings(path: &Path) -> Result<DeviceConfig, String> {
    read(path, true).map_err(|e| format!("{}: {e}", path.display()))
}

/// The settings in force, the same for the daemon and for every command.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub settings: DeviceConfig,
    pub source: Source,
    /// Why the override was passed over, when there is one and it cannot be used.
    pub ignored: Option<String>,
}

/// The override if it is valid, and the base otherwise.
pub fn effective(name: &str) -> Result<Effective, String> {
    let path = override_path(name);
    let ignored = match read(&path, false) {
        Ok(settings) => {
            return Ok(Effective {
                settings,
                source: Source::Override,
                ignored: None,
            });
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(format!("{}: {e}", path.display())),
    };
    let settings = read_settings(&base_path(name))?;
    Ok(Effective {
        settings,
        source: Source::Base,
        ignored,
    })
}

/// The value of a `try` argument: one TOML value, a bare word as a string (`mode=lut`),
/// or nothing, which removes the key.
fn value(text: &str) -> Result<Option<Value>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    match format!("v = {text}").parse::<Table>() {
        Ok(mut t) if t.len() == 1 => Ok(t.remove("v")),
        Ok(_) => Err("expected one value".into()),
        Err(_) => Ok(Some(Value::String(text.to_string()))),
    }
}

pub fn merge(current: &DeviceConfig, args: &[String]) -> Result<DeviceConfig, String> {
    let mut changes: Vec<(&str, Option<Value>)> = Vec::new();
    for a in args {
        let (k, v) = a
            .split_once('=')
            .ok_or_else(|| format!("{a:?}: expected pointer.key=value"))?;
        let key = k
            .trim()
            .strip_prefix("pointer.")
            .filter(|key| !key.is_empty())
            .ok_or_else(|| format!("{k}: unknown key (expected pointer.<key>)"))?;
        if changes.iter().any(|(given, _)| *given == key) {
            return Err(format!("pointer.{key}: given twice"));
        }
        changes.push((
            key,
            value(v.trim()).map_err(|e| format!("pointer.{key}: {e}"))?,
        ));
    }
    let new_mode = changes
        .iter()
        .find(|(key, _)| *key == "mode")
        .and_then(|(_, v)| v.as_ref()?.as_str());
    let mut table = match (new_mode, &current.pointer.curve) {
        (None, _) | (Some("linear"), Curve::Linear { .. }) | (Some("lut"), Curve::Lut { .. }) => {
            current.pointer.to_table()
        }
        _ => current.pointer.table_without_curve(),
    };
    for (key, v) in changes {
        match v {
            Some(v) => table.insert(key.to_string(), v),
            None => Some(
                table
                    .remove(key)
                    .ok_or_else(|| format!("pointer.{key}: not set"))?,
            ),
        };
    }
    let pointer = PointerConfig::from_table(&table).map_err(|e| format!("pointer.{e}"))?;
    Ok(DeviceConfig { pointer })
}

pub fn write_override(name: &str, s: &DeviceConfig) -> Result<(), String> {
    let path = override_path(name);
    // Others can write to the directory: the name is one they cannot guess, and
    // create_new takes neither a file nor a link that is already there.
    let random = RandomState::new().build_hasher().finish();
    let tmp = path.with_file_name(format!(".{name}.{random:016x}.tmp"));
    let text = toml::to_string(&s.to_table()).map_err(|e| e.to_string())?;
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
    let (path, base) = (override_path(name), base_path(name));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(format!("{}: {e}", path.display())),
        Err(_) if base.exists() => Ok(()),
        Err(_) => Err(format!("{name}: no such device (no {})", base.display())),
    }
}

pub fn option_path(name: &str) -> String {
    match name {
        "default" => "services.agogica.default".into(),
        _ => format!("services.agogica.devices.{name:?}"),
    }
}

pub fn to_nix(s: &PointerConfig) -> String {
    fn val(v: &Value) -> String {
        match v {
            Value::String(s) => format!("{s:?}"),
            // Nix has no float without a point, such as the 5e-5 that {:?} writes.
            Value::Float(f) if f.abs() < 1e-4 && *f != 0.0 => format!("{f}"),
            Value::Float(f) => format!("{f:?}"),
            Value::Array(a) => format!("[ {} ]", a.iter().map(val).collect::<Vec<_>>().join(" ")),
            other => other.to_string(),
        }
    }
    let t = s.to_table();
    let mut out = String::from("{\n");
    for (k, v) in &t {
        out.push_str(&format!("  {k} = {};\n", val(v)));
    }
    out.push('}');
    out
}

pub fn describe(s: &PointerConfig) -> String {
    let mut out = String::from("  input speed   output speed   multiplier\n");
    for v in [
        0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0,
    ] {
        out.push_str(&format!(
            "{v:>9} {:>14.3} {:>12.3}\n",
            s.sens * s.curve.output_speed(v),
            s.sens * s.curve.multiplier(v)
        ));
    }
    out.push_str("  (speeds in counts/ms)\n");
    if (s.domain_x, s.domain_y) != (1.0, 1.0) {
        out.push_str(&format!(
            "  input speed weighs x by {} and y by {}\n",
            s.domain_x, s.domain_y
        ));
    }
    if (s.sens_x, s.sens_y) != (1.0, 1.0) {
        out.push_str(&format!(
            "  output multiplied by {} on x and {} on y\n",
            s.sens_x, s.sens_y
        ));
    }
    if (s.angle_x, s.angle_y) != (0.0, 0.0) {
        out.push_str(&format!(
            "  x axis turned {} and y axis {} degrees clockwise\n",
            s.angle_x, s.angle_y
        ));
    }
    out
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
        let s = parse("mode='linear'\nsens=1\naccel=0\noffset=0\ndomain_x=0.5").unwrap();
        assert_eq!((s.domain_x, s.domain_y), (0.5, 1.0));
        assert_eq!(PointerConfig::from_table(&s.to_table()).unwrap(), s);
        for bad in [
            "sens_x=0",
            "sens_y=-1",
            "sens_x=nan",
            "sens_y='2'",
            "domain_x=0",
            "domain_y=-1",
        ] {
            assert!(
                parse(&format!("mode='linear'\nsens=1\naccel=0\noffset=0\n{bad}")).is_err(),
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
        assert_eq!(DeviceConfig::from_table(&s.to_table()).unwrap(), s);
        for bad in [
            "",
            "pointer=1",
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
        let settings = toml::to_string(&base().to_table()).unwrap();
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

    #[test]
    fn try_changes_only_the_given_keys() {
        let s = merge(&base(), &args(&["pointer.sens=0.2", "pointer.cap=5"])).unwrap();
        let t = s.pointer.to_table();
        assert_eq!(t["sens"].as_float(), Some(0.2));
        assert_eq!(t["cap"].as_float(), Some(5.0));
        assert_eq!(t["accel"].as_float(), Some(0.6));
    }

    #[test]
    fn try_with_a_new_mode_keeps_only_sens_and_axis_factors() {
        let tilted = merge(
            &base(),
            &args(&["pointer.sens_y=1.5", "pointer.angle_x=-10"]),
        )
        .unwrap();
        let s = merge(
            &tilted,
            &args(&[
                "pointer.mode=lut",
                "pointer.step=1",
                "pointer.points=[0, 1, 3]",
            ]),
        )
        .unwrap();
        assert_eq!(s.pointer.to_table()["sens"].as_float(), Some(0.12));
        assert_eq!(s.pointer.sens_y, 1.5);
        assert_eq!((s.pointer.angle_x, s.pointer.angle_y), (-10.0, 0.0));
        assert!(s.pointer.to_table().get("accel").is_none());
        assert!(merge(&base(), &args(&["pointer.mode=lut"])).is_err());
        assert!(merge(&base(), &args(&["pointer.mode=linear", "pointer.sens=1"])).is_ok());
    }

    #[test]
    fn try_removes_a_key_with_an_empty_value() {
        let uncapped = merge(&base(), &args(&["pointer.cap="])).unwrap();
        assert_eq!(
            uncapped.pointer,
            PointerConfig::linear(0.12, 0.6, 1.6, None)
        );
        // Not set any more, and one that has to be there.
        assert!(merge(&uncapped, &args(&["pointer.cap="])).is_err());
        assert!(merge(&base(), &args(&["pointer.accel="])).is_err());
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
            &["pointer.mode=lut", "pointer.mode=linear"],
            &["pointer.sens=1", "pointer.sens=1"],
            &["pointer.sens=1\naccel = 2"],
            &["pointer.sens=1\n[pointer]"],
        ] {
            assert!(merge(&base(), &args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_table_includes_sens() {
        // 0.12 * (9.1 + 0.6 * 7.5^2 + 10 * (50 - 9.1)), past the knee at 9.1
        let row = describe(&base().pointer)
            .lines()
            .find(|l| l.trim_start().starts_with("50 "))
            .unwrap()
            .to_string();
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            ["50", "54.222", "1.084"]
        );
    }

    #[test]
    fn show_names_the_option_the_settings_belong_to() {
        assert_eq!(
            option_path("2nd-ergo"),
            "services.agogica.devices.\"2nd-ergo\""
        );
        assert_eq!(option_path("default"), "services.agogica.default");
    }

    #[test]
    fn names_are_restricted() {
        assert!(valid_name("mx-ergo") && valid_name("test_1"));
        for bad in ["", "../x", "a/b", "a b", ".x", "a@b", "-d"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn nix_output_writes_small_numbers_without_an_exponent() {
        let s = merge(
            &base(),
            &args(&[
                "pointer.sens=5e-5",
                "pointer.accel=0",
                "pointer.angle_x=-2.5e-7",
            ]),
        )
        .unwrap();
        let n = to_nix(&s.pointer);
        for line in ["sens = 0.00005;", "accel = 0.0;", "angle_x = -0.00000025;"] {
            assert!(n.contains(line), "{n}");
        }
    }

    #[test]
    fn nix_output_has_floats() {
        let n = to_nix(&base().pointer);
        assert!(
            n.contains("sens = 0.12;")
                && n.contains("cap = 10.0;")
                && n.contains("mode = \"linear\";"),
            "{n}"
        );
        let n = to_nix(
            &merge(
                &base(),
                &args(&["pointer.angle_x=-10", "pointer.angle_y=2.5"]),
            )
            .unwrap()
            .pointer,
        );
        assert!(
            n.contains("angle_x = -10.0;") && n.contains("angle_y = 2.5;"),
            "{n}"
        );
    }

    #[test]
    fn nix_output_has_no_negative_zero() {
        let s = parse("mode='lut'\nsens=1\nstep=1\npoints=[-0.0, 1]\nangle_x=-0.0").unwrap();
        let n = to_nix(&s);
        assert!(
            n.contains("points = [ 0.0 1.0 ];") && !n.contains("-0.0"),
            "{n}"
        );
    }
}
