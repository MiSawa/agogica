use crate::curve::{Curve, PointerConfig};
use crate::keys::{Binding, Bindings};
use crate::scroll::{Mode, ScrollConfig};
use evdev::KeyCode;
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::ops::RangeInclusive;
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
/// Far more than a curve needs, and few enough to be read in no time.
const MAX_POINTS: usize = 1024;
const MIN_SCROLL_STEP: f64 = 0.01;
const MAX_IDLE_MS: i64 = 60_000;
const MAX_TAP_MS: i64 = 10_000;
/// The tables that a temporary change may be in. `[keys]` is not one: the group that may
/// write /run/agogica would come to type keys through it.
pub const PARTS: [&str; 2] = ["pointer", "scroll"];
/// Every key of those tables as `try` and `reset` take it, in the order they are shown.
pub const TUNABLE: [&str; 19] = [
    "pointer.mode",
    "pointer.sens",
    "pointer.sens_x",
    "pointer.sens_y",
    "pointer.calib",
    "pointer.calib_x",
    "pointer.calib_y",
    "pointer.angle_x",
    "pointer.angle_y",
    "pointer.accel",
    "pointer.offset",
    "pointer.cap",
    "pointer.step",
    "pointer.points",
    "scroll.step",
    "scroll.window",
    "scroll.snap_angle",
    "scroll.release_angle",
    "scroll.idle_ms",
];
/// The keys of `[pointer]` that belong to one mode.
const CURVE_KEYS: [&str; 5] = ["accel", "offset", "cap", "step", "points"];

/// At most 61 characters: the name of the keyboard's clone, "agogica NAME keyboard", is the
/// longest that is made of it, and uinput takes 78.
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
    ensure(x > 0.0, key, "must be positive")?;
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
                Curve::Linear { accel, offset, cap }
            }
            Some("lut") => {
                let step = required(t, "step", "lut")?;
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
                Curve::Lut { step, points }
            }
            Some(other) => return Err(format!("mode: unknown mode {other:?} (linear or lut)")),
        };
        if let Some(k) = t.keys().next() {
            return Err(match mode {
                Some(mode) => format!("{k:?}: unknown key for mode {mode}"),
                None if CURVE_KEYS.contains(&k.as_str()) => {
                    format!("{k}: needs pointer.mode (linear or lut)")
                }
                None => format!("{k:?}: unknown key"),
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
        ensure(snap_angle > 0.0, "snap_angle", "must be more than 0 degrees")?;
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
            Some(k) => Err(format!("{k:?}: unknown key")),
            None => Ok(ScrollConfig {
                step,
                window,
                snap_angle,
                release_angle,
                idle_ms,
            }),
        }
    }

    pub fn full_table(&self) -> Table {
        Table::from_iter([
            ("step".to_string(), self.step.into()),
            ("window".to_string(), self.window.into()),
            ("snap_angle".to_string(), self.snap_angle.into()),
            ("release_angle".to_string(), self.release_angle.into()),
            ("idle_ms".to_string(), self.idle_ms.into()),
        ])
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
            Some(k) => Err(format!("{k:?}: unknown key")),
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
        pointer: PointerConfig::FLAT,
        scroll: ScrollConfig::DEFAULT,
        keys: Bindings::new(),
    };

    pub fn from_table(t: &Table) -> Result<DeviceConfig, String> {
        let tables = ["pointer", "scroll", "keys"];
        if let Some(k) = t.keys().find(|k| !tables.contains(&k.as_str())) {
            return Err(format!("{k:?}: unknown table (pointer, scroll or keys)"));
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

    /// Every key that has a value, each as `table.key`, and each binding as `keys.NAME`.
    pub fn full(&self) -> Table {
        let binding = |(key, to): (&KeyCode, &Binding)| (format!("{key:?}"), to.to_value());
        dotted([
            ("pointer", self.pointer.full_table()),
            ("scroll", self.scroll.full_table()),
            ("keys", self.keys.iter().map(binding).collect()),
        ])
    }

    /// As a settings file has them: without the keys that are at their default.
    pub fn non_default(&self) -> Table {
        let defaults = Self::DEFAULT.full();
        let mut flat = self.full();
        flat.retain(|key, v| defaults.get(key) != Some(&*v));
        flat
    }
}

/// The keys of some tables in one, each as `table.key`: the form in which the temporary
/// changes are kept, and in which `try` and `reset` name a key.
fn dotted<S: AsRef<str>>(parts: impl IntoIterator<Item = (S, Table)>) -> Table {
    let mut flat = Table::new();
    for (part, table) in parts {
        let part = part.as_ref();
        for (key, v) in table {
            flat.insert(format!("{part}.{key}"), v);
        }
    }
    flat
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
    if !follow && nests_without_limit(&text) {
        return Err(io::Error::other("`{` is not allowed in temporary changes"));
    }
    text.parse().map_err(io::Error::other)
}

/// Whether parsing the text may use up the stack. The parser stops at 80 levels of arrays
/// and inline tables and at 80 keys in a dotted key, but each inline table starts a dotted
/// key anew: 70 of them with 70 keys each are 4900 tables in one another, in 10 KB. Without
/// an inline table, the deepest is a table header with a dotted key and an array under it,
/// 240 levels. No temporary change needs one, and `try` writes none.
fn nests_without_limit(text: &str) -> bool {
    text.contains('{')
}

/// Why a settings file cannot be used, as it is shown. The reason quotes the file, which
/// others may have written: on one short line and without control characters, it can
/// neither write to a terminal nor forge a line of the journal.
fn plain(why: &str) -> String {
    let spaced = |c: char| if c.is_control() { ' ' } else { c };
    why.chars().take(200).map(spaced).collect()
}

pub fn read_settings(path: &Path) -> Result<DeviceConfig, String> {
    read(path, true)
        .map_err(|e| e.to_string())
        .and_then(|table| DeviceConfig::from_table(&table))
        .map_err(|e| format!("{}: {}", path.display(), plain(&e)))
}

/// The settings in force, the same for the daemon and for every command.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// As configured.
    pub base: DeviceConfig,
    /// The temporary changes: the override's keys, each as `table.key`, none when it is
    /// passed over.
    pub changes: Table,
    /// The base with the changes laid over it.
    pub settings: DeviceConfig,
    /// Why the override was passed over, when there is one and it cannot be used.
    pub ignored: Option<String>,
}

fn of_curve(key: &str) -> bool {
    let key = key.strip_prefix("pointer.");
    key.is_some_and(|key| CURVE_KEYS.contains(&key))
}

/// Lays `over` on `under`, both with keys as `table.key`. When it names another pointer
/// mode than `mode`, the one in force if there is one, the keys of that mode's curve go
/// first.
fn lay(under: &mut Table, mode: Option<&Value>, over: Table) {
    if over.get("pointer.mode").is_some_and(|m| Some(m) != mode) {
        under.retain(|key, _| !of_curve(key));
    }
    under.extend(over);
}

/// The changes that an override file holds: the keys of its `[pointer]` and `[scroll]`.
pub fn changes_of(file: Table) -> Result<Table, String> {
    let tables = file.into_iter().map(|(part, table)| match table {
        Value::Table(table) if PARTS.contains(&part.as_str()) => Ok((part, table)),
        _ => Err("expected [pointer] and [scroll] tables and nothing else".to_string()),
    });
    Ok(dotted(tables.collect::<Result<Vec<_>, _>>()?))
}

impl Resolved {
    /// `changes` has keys as `table.key`, of the tables that may change.
    pub fn new(base: DeviceConfig, changes: Table) -> Result<Resolved, String> {
        let mut flat = base.non_default();
        let mode = flat.get("pointer.mode").cloned();
        lay(&mut flat, mode.as_ref(), changes.clone());
        let settings = DeviceConfig::from_table(&nest(&flat))?;
        Ok(Resolved {
            base,
            changes,
            settings,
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
    let loaded =
        file.and_then(|file| Resolved::new(base.clone(), changes_of(file.unwrap_or_default())?));
    loaded.unwrap_or_else(|why| Resolved {
        settings: base.clone(),
        base,
        changes: Table::new(),
        ignored: Some(plain(&why)),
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

/// A key as `try` and `reset` take it.
fn tunable_key(text: &str) -> Result<&str, String> {
    match text.split_once('.') {
        Some((part, key)) if PARTS.contains(&part) && !key.is_empty() => Ok(text),
        Some(("keys", _)) => Err(format!(
            "{text:?}: keys can only be set in the configuration, not temporarily"
        )),
        _ => Err(format!("{text:?}: expected pointer.KEY or scroll.KEY")),
    }
}

/// The value of a `try` argument: one TOML value, or a bare word as a string (`mode=lut`).
fn value(text: &str) -> Result<Value, String> {
    match format!("v = {text}").parse::<Table>() {
        Ok(mut t) if t.len() == 1 => Ok(t.remove("v").unwrap()),
        Ok(_) => Err("expected one value".into()),
        Err(_) => Ok(Value::String(text.to_string())),
    }
}

/// `try`: the given `pointer.KEY=VALUE` and `scroll.KEY=VALUE` laid over the changes
/// there are.
pub fn assign(r: &Resolved, args: &[String]) -> Result<Resolved, String> {
    let mut given = Table::new();
    for a in args {
        let (k, v) = a
            .split_once('=')
            .ok_or_else(|| format!("{a:?}: expected pointer.KEY=VALUE or scroll.KEY=VALUE"))?;
        let key = tunable_key(k.trim())?;
        let v = value(v.trim()).map_err(|e| format!("{key}: {e}"))?;
        if given.insert(key.to_string(), v).is_some() {
            return Err(format!("{key}: given twice"));
        }
    }
    let mut changes = r.changes.clone();
    lay(
        &mut changes,
        r.settings.non_default().get("pointer.mode"),
        given,
    );
    Resolved::new(r.base.clone(), changes)
}

/// `reset` with keys: those keys back to what is configured. When the mode in force goes
/// with them, so do the changes to its curve, as when `try` names another mode: they are
/// returned, as they were not named.
pub fn unassign(r: &Resolved, keys: &[String]) -> Result<(Resolved, Vec<String>), String> {
    let mut changes = r.changes.clone();
    for k in keys {
        let key = tunable_key(k)?;
        // A key named twice was there the first time.
        if changes.remove(key).is_some() || r.changes.contains_key(key) {
            continue;
        }
        let configured = r.base.non_default().contains_key(key);
        let in_force = r.settings.full().contains_key(key);
        return Err(if configured && !in_force {
            format!("{key} has no value because pointer.mode is changed: reset pointer.mode")
        } else {
            format!("{key} has no temporary change")
        });
    }
    let mode = |c: &DeviceConfig| c.full().remove("pointer.mode");
    let mut with_mode = Vec::new();
    if !changes.contains_key("pointer.mode") && mode(&r.settings) != mode(&r.base) {
        with_mode.extend(changes.keys().filter(|key| of_curve(key)).cloned());
        changes.retain(|key, _| !of_curve(key));
    }
    let left = Resolved::new(r.base.clone(), changes).map_err(|e| {
        format!("the changes that are left are not valid without those keys: {e}")
    })?;
    Ok((left, with_mode))
}

/// Writes the override with these changes, or removes it when no change is left.
pub fn write_override(name: &str, changes: &Table) -> Result<(), String> {
    if changes.is_empty() {
        return remove_override(name);
    }
    let text = file_text(&nest(changes));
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

    fn of(pointer: PointerConfig) -> DeviceConfig {
        DeviceConfig {
            pointer,
            ..DeviceConfig::DEFAULT
        }
    }

    fn base() -> DeviceConfig {
        of(PointerConfig::example_trackball())
    }

    /// `[pointer]` as a settings file has it.
    fn written(s: &PointerConfig) -> Table {
        match nest(&of(s.clone()).non_default()).remove("pointer") {
            Some(Value::Table(t)) => t,
            _ => Table::new(),
        }
    }

    /// The text of an override with these changes.
    fn override_text(changes: &Table) -> String {
        file_text(&nest(changes))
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
    fn without_a_mode_there_is_no_curve_and_its_keys_are_refused() {
        assert_eq!(parse("").unwrap(), PointerConfig::FLAT);
        assert!(written(&PointerConfig::FLAT).is_empty());
        let s = parse("sens=0.5\ncalib_y=2").unwrap();
        assert_eq!((s.sens, s.calib_y, &s.curve), (0.5, 2.0, &Curve::Identity));
        assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        for key in CURVE_KEYS {
            let value = if key == "points" { "[0, 1]" } else { "1" };
            let e = parse(&format!("sens=0.5\n{key}={value}")).unwrap_err();
            assert_eq!(e, format!("{key}: needs pointer.mode (linear or lut)"));
        }
        assert_eq!(parse("bogus=1").unwrap_err(), "\"bogus\": unknown key");
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn a_curve_has_at_most_1024_points_and_says_what_its_mode_lacks() {
        let lut = |n: usize| parse(&format!("mode='lut'\nstep=1\npoints={:?}", vec![0; n]));
        assert!(lut(1024).is_ok());
        assert_eq!(lut(1025).unwrap_err(), "points: need at most 1024 points");
        for (lacking, message) in [
            ("mode='linear'\naccel=1", "offset: must be set for mode linear"),
            ("mode='linear'\noffset=1", "accel: must be set for mode linear"),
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
        ] {
            assert_eq!(PointerConfig::from_table(&written(&s)).unwrap(), s);
        }
    }

    #[test]
    fn a_settings_file_has_a_table_for_each_part() {
        let parse = |s: &str| DeviceConfig::from_table(&s.parse().unwrap());
        let pointer = "[pointer]\nmode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(pointer).unwrap();
        assert_eq!(parse(&override_text(&s.non_default())).unwrap(), s);
        assert_eq!(parse("").unwrap().pointer, PointerConfig::FLAT);
        assert_eq!(parse("[pointer]").unwrap().pointer, PointerConfig::FLAT);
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

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn only_a_small_regular_file_is_read() {
        let dir = std::env::temp_dir().join(format!("agogica-read-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name);
        let settings = override_text(&base().non_default());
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
        let results = [
            read(&at("good"), false).is_ok(),
            read(&at("link"), true).is_ok(),
            read(&at("link"), false).is_err(),
            // Without O_NONBLOCK this one would never return.
            read(&at("fifo"), false).is_err(),
            read(&at("huge"), false).is_err(),
            read(&dir, false).is_err(),
            read(&at("none"), false).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
            // An inline table only where others cannot place the file.
            read(&at("inline"), true).is_ok(),
            read(&at("inline"), false).is_err(),
        ];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(results, [true; 9]);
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
        assert_eq!(
            (keys(&r), &r.base),
            (vec!["pointer.accel", "pointer.sens"], &base())
        );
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

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn the_error_of_a_settings_file_is_plain_text_after_its_path() {
        let name = format!("agogica-plain-{}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::write(&path, "sens = \x1b[2J\n").unwrap();
        let e = read_settings(&path);
        fs::remove_file(&path).unwrap();
        let e = e.unwrap_err();
        let why = e.strip_prefix(&format!("{}: ", path.display())).unwrap();
        assert!(why.contains("[2J") && !why.contains(char::is_control), "{e}");
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn inline_tables_are_found_before_the_parser_meets_them() {
        // Not parsed here: it would end the test run as it would end the daemon.
        let open = format!("{} = {{ ", ["a"; 70].join(".")).repeat(70);
        assert!(nests_without_limit(&format!("{open}a = 1{}", " }".repeat(70))));
        // What `try` writes has none, also with the points of a curve.
        let r = assign(&configured(), &args(&LUT)).unwrap();
        assert!(!nests_without_limit(&override_text(&r.changes)));
    }

    #[test]
    fn try_adds_to_the_changes_there_are() {
        let r = assign(&configured(), &args(&["pointer.sens=0.2", "pointer.cap=5"])).unwrap();
        let r = assign(&r, &args(&["pointer.accel = 1"])).unwrap();
        assert_eq!(keys(&r), ["pointer.accel", "pointer.cap", "pointer.sens"]);
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.2, 1.0, 1.6, Some(5.0))
        );
        assert_eq!(with_override(&override_text(&r.changes)), r);
    }

    #[test]
    fn a_change_stays_one_when_the_configured_value_comes_to_equal_it() {
        let r = assign(&configured(), &args(&["pointer.sens=0.5"])).unwrap();
        let pointer = PointerConfig::linear(0.5, 0.6, 1.6, Some(10.0));
        let rebuilt = resolved(
            of(pointer),
            Ok(Some(override_text(&r.changes).parse().unwrap())),
        );
        assert_eq!(
            (keys(&rebuilt), rebuilt.state()),
            (vec!["pointer.sens"], "temporary changes")
        );
        assert_eq!(rebuilt.settings, rebuilt.base);
        let same = assign(&configured(), &args(&["pointer.sens=0.12"])).unwrap();
        assert_eq!(keys(&same), ["pointer.sens"]);
    }

    #[test]
    fn try_with_a_new_mode_drops_the_changes_to_the_old_curve() {
        let r = assign(
            &configured(),
            &args(&["pointer.accel=1", "pointer.sens_y=1.5"]),
        )
        .unwrap();
        let r = assign(&r, &args(&LUT)).unwrap();
        assert_eq!(
            keys(&r),
            [
                "pointer.mode",
                "pointer.points",
                "pointer.sens_y",
                "pointer.step",
            ]
        );
        assert_eq!(
            (r.settings.pointer.sens, r.settings.pointer.sens_y),
            (0.12, 1.5)
        );
        let r = assign(&r, &args(&["pointer.mode=linear"])).unwrap();
        assert_eq!(keys(&r), ["pointer.mode", "pointer.sens_y"]);
        assert_eq!(r.settings.pointer.curve, base().pointer.curve);
        assert!(assign(&configured(), &args(&["pointer.mode=lut"])).is_err());
    }

    // written without being run, 2026-12-28; remove this line once it has passed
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
                Ok(Some(override_text(&r.changes).parse().unwrap()))
            ),
            r
        );
        let lut = assign(&r, &args(&LUT)).unwrap();
        assert_eq!(
            keys(&lut),
            ["pointer.mode", "pointer.points", "pointer.step"]
        );
        assert_eq!(
            unassign(&r, &args(&["pointer.mode"])).unwrap(),
            (flat(), args(&["pointer.accel", "pointer.offset"]))
        );
        let keys = linear.map(|a| a.split_once('=').unwrap().0);
        assert_eq!(unassign(&r, &args(&keys)).unwrap(), (flat(), vec![]));
        for bad in [&["pointer.accel=1"][..], &["pointer.mode=linear"]] {
            assert!(assign(&flat(), &args(bad)).is_err(), "{bad:?}");
        }
        let passed_over = resolved(
            flat().base,
            Ok(Some("[pointer]\naccel = 1".parse().unwrap())),
        );
        assert_eq!(
            passed_over.ignored.as_deref(),
            Some("pointer.accel: needs pointer.mode (linear or lut)")
        );
        assert_eq!(passed_over.settings, flat().base);
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn reset_of_keys_puts_those_back_to_the_configured_values() {
        let r = assign(&configured(), &args(&["pointer.sens=0.5", "pointer.cap=5"])).unwrap();
        let (capped, _) = unassign(&r, &args(&["pointer.cap", "pointer.cap"])).unwrap();
        assert_eq!(keys(&capped), ["pointer.sens"]);
        assert_eq!(
            capped.settings.pointer,
            PointerConfig::linear(0.5, 0.6, 1.6, Some(10.0))
        );
        assert_eq!(
            unassign(&r, &args(&["pointer.cap", "pointer.sens"])).unwrap(),
            (configured(), vec![])
        );
        for (bad, message) in [
            ("pointer.accel", "pointer.accel has no temporary change"),
            ("sens", "\"sens\": expected pointer.KEY or scroll.KEY"),
        ] {
            assert_eq!(unassign(&r, &args(&[bad])).unwrap_err(), message);
        }
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn reset_of_a_changed_mode_takes_the_changes_to_its_curve_along() {
        let r = assign(&configured(), &args(&LUT)).unwrap();
        for (keys, along) in [
            (&["pointer.mode"][..], &["pointer.points", "pointer.step"][..]),
            (&["pointer.mode", "pointer.step"], &["pointer.points"]),
            (&["pointer.mode", "pointer.points", "pointer.step"], &[]),
        ] {
            assert_eq!(
                unassign(&r, &args(keys)).unwrap(),
                (configured(), args(along)),
                "{keys:?}"
            );
        }
        for (keys, message) in [
            (
                &["pointer.accel"][..],
                "pointer.accel has no value because pointer.mode is changed: reset pointer.mode",
            ),
            (
                &["pointer.step"],
                "the changes that are left are not valid without those keys: pointer.step: must be set for mode lut",
            ),
        ] {
            assert_eq!(unassign(&r, &args(keys)).unwrap_err(), message);
        }
        // A mode that is changed to the configured one takes nothing along when it goes.
        let same = ["pointer.mode=linear", "pointer.accel=1"];
        let r = assign(&configured(), &args(&same)).unwrap();
        let (left, along) = unassign(&r, &args(&["pointer.mode"])).unwrap();
        assert_eq!((keys(&left), along), (vec!["pointer.accel"], vec![]));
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
        let changes = Table::from_iter([("pointer.points".to_string(), points)]);
        let e = write_override("-not-a-name", &changes).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
    }

    fn device(s: &str) -> Result<DeviceConfig, String> {
        DeviceConfig::from_table(&s.parse().unwrap())
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn scroll_has_defaults_and_ranges() {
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
            "snap_angle = 1e-9\nrelease_angle = 2e-9",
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
        let snap = "scroll.snap_angle: must be more than 0 degrees";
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
            ("snap_angle = 44\nrelease_angle = 45", release),
            ("release_angle = 45", release),
            ("snap_angle = nan", "scroll.snap_angle: must be finite"),
            ("snap_angle = 35", release),
            ("release_angle = 15", release),
            ("snap_angle = 30\nrelease_angle = 20", release),
            ("release_angle = 90", release),
            ("sens = 1", "scroll.\"sens\": unknown key"),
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

    // written without being run, 2026-12-28; remove this line once it has passed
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
                "\"tap\": unknown key".into(),
            ),
            (
                "{ toggle = 'scroll', tap_ms = 100 }",
                "\"tap_ms\": unknown key".into(),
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
                "\"after\": unknown key".into(),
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
    fn every_key_that_has_a_value_is_tunable_or_a_binding() {
        let full = |pointer: &str| {
            let file = format!("[pointer]\n{pointer}\n{KEYS_FILE}");
            device(&file).unwrap().full()
        };
        let linear = full("mode = 'linear'\naccel = 1\noffset = 0\ncap = 2");
        let lut = full("mode = 'lut'\nstep = 1\npoints = [0, 1]");
        for key in linear.keys().chain(lut.keys()) {
            assert!(
                TUNABLE.contains(&key.as_str()) || key.starts_with("keys.BTN_"),
                "{key}"
            );
        }
        for key in TUNABLE {
            assert!(linear.contains_key(key) || lut.contains_key(key), "{key}");
        }
        assert_eq!(linear.len(), 12 + 5 + 4);
    }

    #[test]
    fn an_override_changes_scroll_as_it_changes_pointer() {
        let r = with_override("[scroll]\nstep = 30\n[pointer]\nsens = 0.5");
        assert_eq!(
            (r.settings.scroll.step, r.settings.scroll.idle_ms),
            (30.0, 300)
        );
        assert_eq!(r.settings.pointer.sens, 0.5);
        assert_eq!(
            (keys(&r), &r.ignored, r.state()),
            (
                vec!["pointer.sens", "scroll.step"],
                &None,
                "temporary changes",
            )
        );
        assert_eq!(with_override(&override_text(&r.changes)), r);
        let r = with_override("[scroll]\nidle_ms = 1000");
        assert_eq!(
            (r.settings.scroll.idle_ms, &r.settings.pointer),
            (1000, &base().pointer)
        );
        let r = with_override("[scroll]\nwindow = 100\nsnap_angle = 10\nrelease_angle = 40");
        let scroll = &r.settings.scroll;
        assert_eq!(
            (scroll.window, scroll.snap_angle, scroll.release_angle),
            (100.0, 10.0, 40.0)
        );
        assert_eq!(with_override(&override_text(&r.changes)), r);
        assert_eq!(with_override("[scroll]\n[pointer]"), configured());
        for bad in [
            "[scroll]\nstep = 0",
            "[scroll]\nwindow = 0",
            "[scroll]\nsnap_angle = 40",
            "[scroll]\nidle_ms = 0.5",
            "[scroll]\nbogus = 60",
            "[pointer]\nsens = 0.5\n[scroll]\nmode = 'lut'",
            "scroll = 1",
        ] {
            let r = with_override(bad);
            assert!(r.ignored.is_some(), "{bad}");
            assert_eq!((&r.settings, keys(&r)), (&base(), vec![]), "{bad}");
        }
    }

    #[test]
    fn an_override_with_keys_is_passed_over_and_the_configured_keys_stay() {
        let bound = || DeviceConfig {
            keys: device(KEYS_FILE).unwrap().keys,
            ..base()
        };
        for bad in [
            "[keys]\nBTN_LEFT = 'KEY_A'",
            "[pointer]\nsens = 0.5\n[keys]\nBTN_LEFT = 'KEY_A'",
            "[scroll]\nstep = 30\n[keys]",
        ] {
            let r = resolved(bound(), Ok(Some(bad.parse().unwrap())));
            assert_eq!(
                r.ignored.as_deref(),
                Some("expected [pointer] and [scroll] tables and nothing else"),
                "{bad}"
            );
            assert_eq!(
                (&r.settings, r.state()),
                (&bound(), "configured settings"),
                "{bad}"
            );
        }
        let r = resolved(bound(), Ok(Some("[scroll]\nstep = 30".parse().unwrap())));
        assert_eq!(
            (r.settings.scroll.step, &r.settings.keys),
            (30.0, &bound().keys)
        );
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn try_and_reset_take_the_keys_of_scroll_and_refuse_those_of_keys() {
        let r = assign(
            &configured(),
            &args(&["scroll.step=30", "pointer.sens=0.5"]),
        )
        .unwrap();
        let r = assign(&r, &args(&["scroll.idle_ms = 500"])).unwrap();
        assert_eq!(keys(&r), ["pointer.sens", "scroll.idle_ms", "scroll.step"]);
        assert_eq!(
            (r.settings.scroll.step, r.settings.scroll.idle_ms),
            (30.0, 500)
        );
        let (r, _) = unassign(&r, &args(&["scroll.step"])).unwrap();
        assert_eq!(keys(&r), ["pointer.sens", "scroll.idle_ms"]);
        assert_eq!(
            (r.settings.scroll.step, r.settings.scroll.idle_ms),
            (15.0, 500)
        );
        assert_eq!(
            unassign(&r, &args(&["scroll.step"])).unwrap_err(),
            "scroll.step has no temporary change"
        );
        let refused =
            "\"keys.BTN_SIDE\": keys can only be set in the configuration, not temporarily";
        assert_eq!(
            assign(&r, &args(&["keys.BTN_SIDE=KEY_HOME"])).unwrap_err(),
            refused
        );
        assert_eq!(
            unassign(&r, &args(&["keys.BTN_SIDE"])).unwrap_err(),
            refused
        );
        // An angle to snap at must stay below the one that releases, here the default.
        let alone = ["scroll.window=100", "scroll.snap_angle=40"];
        assert_eq!(
            assign(&configured(), &args(&alone)).unwrap_err(),
            "scroll.release_angle: must be more than snap_angle and less than 45 degrees"
        );
        let both = ["scroll.snap_angle=40", "scroll.release_angle=44"];
        let r = assign(&configured(), &args(&both)).unwrap();
        assert_eq!(
            unassign(&r, &args(&["scroll.release_angle"])).unwrap_err(),
            "the changes that are left are not valid without those keys: scroll.release_angle: must be more than snap_angle and less than 45 degrees"
        );
        let (r, _) = unassign(&r, &args(&["scroll.snap_angle"])).unwrap();
        let scroll = &r.settings.scroll;
        assert_eq!((scroll.snap_angle, scroll.release_angle), (15.0, 44.0));
        for bad in [
            &["scroll.step=0"][..],
            &["scroll.window=0.5"],
            &["scroll.release_angle=90"],
            &["scroll.idle_ms=0.5"],
            &["scroll.bogus=60"],
            &["scroll.=1"],
            &["buttons.BTN_SIDE=1"],
            &["scroll.step=30", "keys.BTN_SIDE=KEY_HOME"],
        ] {
            assert!(assign(&configured(), &args(bad)).is_err(), "{bad:?}");
        }
    }

    // written without being run, 2026-12-28; remove this line once it has passed
    #[test]
    fn names_are_restricted() {
        assert!(valid_name("mx-ergo") && valid_name("test_1"));
        assert!(valid_name(&"c".repeat(61)) && !valid_name(&"c".repeat(62)));
        for bad in ["", "../x", "a/b", "a b", ".x", "a@b", "-d"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
