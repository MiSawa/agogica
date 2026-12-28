//! The temporary changes of a device: its override file, read and written where others may
//! write, laid over the configured settings, and changed by `try` and `reset`.

use crate::config::{
    CURVE_KEYS, DeviceConfig, MAX_FILE_LEN, base_path, file_text, nest, plain, read, read_settings,
};
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use toml::{Table, Value};

pub const RUN_DIR: &str = "/run/agogica";
/// The tables that a temporary change may be in. `[keys]` is not one: the group that may
/// write /run/agogica would come to type keys through it.
pub const PARTS: [&str; 2] = ["pointer", "scroll"];

/// The override of `name` in `dir`, which is `RUN_DIR` but in a test.
pub fn override_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.toml"))
}

/// The active settings, the same for the daemon and for every command.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// As configured.
    pub base: DeviceConfig,
    /// The temporary changes: the override's keys, each as `table.key`, none when it is
    /// ignored.
    pub changes: Table,
    /// The base with the changes laid over it.
    pub settings: DeviceConfig,
    /// Why the override is ignored, when there is one and it cannot be used: one short
    /// line of plain text.
    pub ignored: Option<String>,
}

fn of_curve(key: &str) -> bool {
    let key = key.strip_prefix("pointer.");
    key.is_some_and(|key| CURVE_KEYS.contains(&key))
}

/// Lays `over` on `under`, both with keys as `table.key`. When it names another pointer
/// mode than `mode`, the active one if there is one, the keys of that mode's curve go
/// first.
fn lay(under: &mut Table, mode: Option<&str>, over: Table) {
    if over.get("pointer.mode").is_some_and(|m| m.as_str() != mode) {
        under.retain(|key, _| !of_curve(key));
    }
    under.extend(over);
}

/// The changes that an override file holds: the keys of its `[pointer]` and `[scroll]`,
/// each as `table.key`, as the temporary changes are kept and as `try` and `reset` name
/// a key.
pub fn changes_of(file: Table) -> Result<Table, String> {
    let mut changes = Table::new();
    for (part, table) in file {
        match table {
            Value::Table(table) if PARTS.contains(&part.as_str()) => {
                let keys = table.into_iter();
                changes.extend(keys.map(|(key, v)| (format!("{part}.{key}"), v)));
            }
            _ => return Err("expected [pointer] and [scroll] tables and nothing else".into()),
        }
    }
    Ok(changes)
}

impl Resolved {
    /// `changes` has keys as `table.key`, of the tables that may change.
    pub fn new(base: DeviceConfig, changes: Table) -> Result<Resolved, String> {
        let mut flat = base.non_default();
        lay(&mut flat, base.pointer.curve.mode(), changes.clone());
        let settings = DeviceConfig::from_table(&nest(&flat))?;
        Ok(Resolved {
            base,
            changes,
            settings,
            ignored: None,
        })
    }

    /// What tells that the override of `name` is ignored, when it is: the same line in
    /// the journal and from every command.
    pub fn warning(&self, name: &str) -> Option<String> {
        let why = self.ignored.as_ref()?;
        Some(format!(
            "temporary changes ignored (`agogica reset {name}` removes them): {}: {why}",
            override_path(Path::new(RUN_DIR), name).display()
        ))
    }

    /// Which settings are active, as the journal says it.
    pub fn state(&self) -> &'static str {
        if self.changes.is_empty() {
            "configured settings"
        } else {
            "temporary changes"
        }
    }
}

/// `file` is the override, empty when there is none. One that cannot be read, or that
/// does not give valid settings over this base, is ignored whole and never applied in
/// part.
fn resolved(base: DeviceConfig, file: Result<Table, String>) -> Resolved {
    let loaded = file.and_then(|file| Resolved::new(base.clone(), changes_of(file)?));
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
    let file = match read(&override_path(Path::new(RUN_DIR), name), false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Table::new()),
        file => file.map_err(|e| e.to_string()),
    };
    Ok(resolved(base, file))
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
    lay(&mut changes, r.settings.pointer.curve.mode(), given);
    Resolved::new(r.base.clone(), changes)
}

/// `reset` with keys: those keys back to what is configured. When the active mode goes
/// with them, so do the changes to its curve, as when `try` names another mode.
pub fn unassign(r: &Resolved, keys: &[String]) -> Result<Resolved, String> {
    let mut changes = r.changes.clone();
    for k in keys {
        let key = tunable_key(k)?;
        // A key named twice was there the first time.
        if changes.remove(key).is_some() || r.changes.contains_key(key) {
            continue;
        }
        let configured = r.base.non_default().contains_key(key);
        let active = r.settings.full().contains_key(key);
        return Err(if configured && !active {
            format!("{key} has no value because pointer.mode is changed: reset pointer.mode")
        } else {
            format!("{key} has no temporary change")
        });
    }
    let mode = |c: &DeviceConfig| c.pointer.curve.mode();
    if !changes.contains_key("pointer.mode") && mode(&r.settings) != mode(&r.base) {
        changes.retain(|key, _| !of_curve(key));
    }
    Resolved::new(r.base.clone(), changes)
        .map_err(|e| format!("the changes that are left are not valid without those keys: {e}"))
}

/// Why an override could not be written or removed. Without permission it names the
/// option that says who has it, which the error of the system does not.
fn refused(path: &Path, e: io::Error) -> String {
    let hint = match e.kind() {
        io::ErrorKind::PermissionDenied => {
            " (only root and the members of services.agogica.overrideGroup may change settings)"
        }
        _ => "",
    };
    format!("{}: {e}{hint}", path.display())
}

/// Writes the override with these changes, or removes it when no change is left.
pub fn write_override(dir: &Path, name: &str, changes: &Table) -> Result<(), String> {
    if changes.is_empty() {
        return remove_override(dir, name);
    }
    let text = file_text(&nest(changes));
    if text.len() as u64 > MAX_FILE_LEN {
        return Err(format!("the changes are larger than {MAX_FILE_LEN} bytes"));
    }
    let path = override_path(dir, name);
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
    result.map_err(|e| refused(&path, e))
}

pub fn remove_override(dir: &Path, name: &str) -> Result<(), String> {
    let path = override_path(dir, name);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(refused(&path, e)),
        Err(_) if base_path(name).exists() => Ok(()),
        Err(_) => Err(no_settings(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::PointerConfig;

    /// The text of an override with these changes.
    fn override_text(changes: &Table) -> String {
        file_text(&nest(changes))
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn configured() -> Resolved {
        resolved(DeviceConfig::example(), Ok(Table::new()))
    }

    fn with_override(file: &str) -> Resolved {
        resolved(DeviceConfig::example(), Ok(file.parse().unwrap()))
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
        assert_eq!(configured().settings, DeviceConfig::example());
        assert_eq!(configured().state(), "configured settings");
        let r = with_override("[pointer]\nsens = 0.5\naccel = 1");
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.5, 1.0, 1.6, Some(10.0))
        );
        assert_eq!((r.state(), &r.ignored), ("temporary changes", &None));
        assert_eq!(
            (keys(&r), &r.base),
            (
                vec!["pointer.accel", "pointer.sens"],
                &DeviceConfig::example()
            )
        );
    }

    #[test]
    fn an_override_with_another_mode_takes_the_place_of_the_base_curve() {
        let r = with_override("[pointer]\nmode = 'lut'\nstep = 1\npoints = [0, 1, 3]\nsens_y = 2");
        let lut = "mode='lut'\nsens=0.12\nsens_y=2\nstep=1\npoints=[0,1,3]";
        let lut = PointerConfig::from_table(&lut.parse().unwrap()).unwrap();
        assert_eq!((r.settings.pointer, r.ignored), (lut, None));
        let r = with_override("[pointer]\nmode = 'linear'\naccel = 1");
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(0.12, 1.0, 1.6, Some(10.0))
        );
    }

    #[test]
    fn an_override_that_cannot_be_used_is_ignored_as_a_whole() {
        let unreadable = resolved(DeviceConfig::example(), Err("not a regular file".into()));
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
                (&DeviceConfig::example(), vec![], "configured settings"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_reason_an_override_is_ignored_is_one_short_line_of_plain_text() {
        let r = with_override("[pointer]\n\"\\u001b[2J\\nforged\" = 1");
        let why = r.ignored.unwrap();
        assert!(why.contains("pointer. [2J forged: unknown key"), "{why}");
        let long = resolved(DeviceConfig::example(), Err("\x1b[2J\nforged ".repeat(100)))
            .ignored
            .unwrap();
        assert!(
            long.len() <= 200 && !long.contains(char::is_control),
            "{long}"
        );
    }

    #[test]
    fn try_writes_no_inline_table_which_an_override_may_not_have() {
        let r = assign(&configured(), &args(&LUT)).unwrap();
        assert!(!override_text(&r.changes).contains('{'));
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
            DeviceConfig {
                pointer,
                ..DeviceConfig::DEFAULT
            },
            Ok(override_text(&r.changes).parse().unwrap()),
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
        assert_eq!(
            r.settings.pointer.curve,
            DeviceConfig::example().pointer.curve
        );
        assert!(assign(&configured(), &args(&["pointer.mode=lut"])).is_err());
    }

    #[test]
    fn a_base_without_a_mode_takes_one_as_a_change_and_gives_it_back_on_reset() {
        let nothing = DeviceConfig::from_table(&Table::new()).unwrap();
        let flat = || resolved(nothing.clone(), Ok(Table::new()));
        let linear = ["pointer.mode=linear", "pointer.accel=1", "pointer.offset=2"];
        let r = assign(&flat(), &args(&linear)).unwrap();
        assert_eq!(
            r.settings.pointer,
            PointerConfig::linear(1.0, 1.0, 2.0, None)
        );
        let again = resolved(flat().base, Ok(override_text(&r.changes).parse().unwrap()));
        assert_eq!(again, r);
        let lut = assign(&r, &args(&LUT)).unwrap();
        assert_eq!(
            keys(&lut),
            ["pointer.mode", "pointer.points", "pointer.step"]
        );
        assert_eq!(unassign(&r, &args(&["pointer.mode"])).unwrap(), flat());
        let keys = linear.map(|a| a.split_once('=').unwrap().0);
        assert_eq!(unassign(&r, &args(&keys)).unwrap(), flat());
        for bad in [&["pointer.accel=1"][..], &["pointer.mode=linear"]] {
            assert!(assign(&flat(), &args(bad)).is_err(), "{bad:?}");
        }
        let bare = resolved(flat().base, Ok("[pointer]\naccel = 1".parse().unwrap()));
        assert_eq!(
            bare.ignored.as_deref(),
            Some("pointer.accel: needs pointer.mode (linear or lut)")
        );
        assert_eq!(bare.settings, flat().base);
    }

    #[test]
    fn reset_of_keys_puts_those_back_to_the_configured_values() {
        let r = assign(&configured(), &args(&["pointer.sens=0.5", "pointer.cap=5"])).unwrap();
        let capped = unassign(&r, &args(&["pointer.cap", "pointer.cap"])).unwrap();
        assert_eq!(keys(&capped), ["pointer.sens"]);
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
            ("sens", "\"sens\": expected pointer.KEY or scroll.KEY"),
        ] {
            assert_eq!(unassign(&r, &args(&[bad])).unwrap_err(), message);
        }
    }

    #[test]
    fn reset_of_a_changed_mode_takes_the_changes_to_its_curve_along() {
        let r = assign(&configured(), &args(&LUT)).unwrap();
        for keys in [
            &["pointer.mode"][..],
            &["pointer.mode", "pointer.step"],
            &["pointer.mode", "pointer.points", "pointer.step"],
        ] {
            assert_eq!(unassign(&r, &args(keys)).unwrap(), configured(), "{keys:?}");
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
        let left = unassign(&r, &args(&["pointer.mode"])).unwrap();
        assert_eq!(keys(&left), ["pointer.accel"]);
    }

    #[test]
    fn random_tries_and_resets_end_at_the_configured_settings_once_every_change_is_reset() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let tries = [
            "pointer.mode=linear",
            "pointer.mode=lut",
            "pointer.accel=1",
            "pointer.offset=2",
            "pointer.cap=3",
            "pointer.step=2",
            "pointer.points=[0,5]",
            "pointer.sens=3",
            "scroll.snap_angle=40",
            "scroll.release_angle=44",
            "scroll.release_angle=10",
            "scroll.snap_angle=5",
        ];
        let bases = [
            "",
            "[pointer]\nmode='linear'\naccel=0.6\noffset=1.6\ncap=10",
            "[pointer]\nmode='lut'\nstep=1\npoints=[0,1,3]",
        ];
        let r = &mut crate::random(5);
        let mut below = |n: usize| (r() * n as f64) as usize;
        for round in 0..300 {
            let base = DeviceConfig::from_table(&bases[round % 3].parse().unwrap()).unwrap();
            let mut current = resolved(base.clone(), Ok(Table::new()));
            for _ in 0..8 {
                let given = 1 + below(4);
                let given: Vec<&str> = (0..given).map(|_| tries[below(tries.len())]).collect();
                let next = if below(3) > 0 {
                    assign(&current, &args(&given))
                } else {
                    let keys = given.iter().map(|a| a.split_once('=').unwrap().0);
                    unassign(&current, &args(&keys.collect::<Vec<_>>()))
                };
                // One that is refused changes nothing.
                current = next.unwrap_or(current);
                // What `try` and `reset` write is read as what they made.
                let file = override_text(&current.changes).parse().unwrap();
                assert_eq!(resolved(base.clone(), Ok(file)), current, "{round}");
            }
            let all: Vec<String> = current.changes.keys().cloned().collect();
            let back = unassign(&current, &all).unwrap();
            assert_eq!(
                (back.settings, back.changes),
                (base, Table::new()),
                "{round}"
            );
        }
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
    }

    #[test]
    fn an_override_larger_than_what_is_read_is_not_written() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let dir = std::env::temp_dir().join(format!("agogica-large-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let points = Value::Array(vec![Value::Float(0.5); MAX_FILE_LEN as usize / 4]);
        let changes = Table::from_iter([("pointer.points".to_string(), points)]);
        let refused = write_override(&dir, "x", &changes);
        let left = fs::read_dir(&dir).unwrap().count();
        fs::remove_dir_all(&dir).unwrap();
        assert!(refused.unwrap_err().contains("larger than"));
        assert_eq!(left, 0);
    }

    #[test]
    fn an_override_takes_the_place_of_a_link_and_is_not_written_through_it() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let dir = std::env::temp_dir().join(format!("agogica-write-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, victim) = (override_path(&dir, "x"), dir.join("victim"));
        fs::write(&victim, "secret").unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let r = assign(&configured(), &args(&["pointer.sens=0.5"])).unwrap();
        let written = write_override(&dir, "x", &r.changes);
        // Read as an override is, which follows no link.
        let read_back = read(&path, false).map(changes_of);
        let victim = fs::read_to_string(&victim);
        // Without a change, the override goes.
        let removed = write_override(&dir, "x", &Table::new());
        let left = path.exists();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(written, Ok(()));
        assert_eq!(read_back.unwrap(), Ok(r.changes));
        assert_eq!(victim.unwrap(), "secret");
        assert_eq!((removed, left), (Ok(()), false));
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
            (1000, &DeviceConfig::example().pointer)
        );
        let r = with_override("[scroll]\nwindow = 100\nsnap_angle = 10\nrelease_angle = 40");
        let scroll = &r.settings.scroll;
        assert_eq!(
            (scroll.window, scroll.snap_angle, scroll.release_angle),
            (100.0, 10.0, 40.0)
        );
        assert_eq!(with_override(&override_text(&r.changes)), r);
        assert_eq!(with_override("[scroll]\n[pointer]"), configured());
        // The ranges are those of the settings file, which `config` tests.
        for bad in [
            "[scroll]\nstep = 0",
            "[pointer]\nsens = 0.5\n[scroll]\nmode = 'lut'",
            "scroll = 1",
        ] {
            let r = with_override(bad);
            assert!(r.ignored.is_some(), "{bad}");
            assert_eq!(
                (&r.settings, keys(&r)),
                (&DeviceConfig::example(), vec![]),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_override_with_keys_is_ignored_and_the_configured_keys_stay() {
        let keys = "[keys]\nBTN_SIDE = 'KEY_HOME'".parse().unwrap();
        let keys = DeviceConfig::from_table(&keys).unwrap().keys;
        let bound = || DeviceConfig {
            keys: keys.clone(),
            ..DeviceConfig::example()
        };
        for bad in [
            "[keys]\nBTN_LEFT = 'KEY_A'",
            "[pointer]\nsens = 0.5\n[keys]\nBTN_LEFT = 'KEY_A'",
            "[scroll]\nstep = 30\n[keys]",
        ] {
            let r = resolved(bound(), Ok(bad.parse().unwrap()));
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
        let r = resolved(bound(), Ok("[scroll]\nstep = 30".parse().unwrap()));
        assert_eq!(
            (r.settings.scroll.step, &r.settings.keys),
            (30.0, &bound().keys)
        );
    }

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
        let r = unassign(&r, &args(&["scroll.step"])).unwrap();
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
        let r = unassign(&r, &args(&["scroll.snap_angle"])).unwrap();
        let scroll = &r.settings.scroll;
        assert_eq!((scroll.snap_angle, scroll.release_angle), (15.0, 44.0));
        for bad in [
            &["scroll.step=0"][..],
            &["scroll.=1"],
            &["buttons.BTN_SIDE=1"],
            &["scroll.step=30", "keys.BTN_SIDE=KEY_HOME"],
        ] {
            assert!(assign(&configured(), &args(bad)).is_err(), "{bad:?}");
        }
    }
}
