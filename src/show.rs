//! What the commands print of the settings: the table, a file, a NixOS option, the curve.

use crate::config::{self, DeviceConfig};
use crate::overrides::Resolved;
use crate::pointer::PointerConfig;
use toml::{Table, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    /// The table that marks the temporary changes.
    Table,
    Toml,
    Nix,
}

const SPEEDS: [f64; 11] = [
    0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0,
];

fn text(v: Option<&Value>) -> String {
    v.map_or("none".into(), Value::to_string)
}

fn nix(v: &Value) -> String {
    match v {
        // With the point, so that a whole number stays a float in Nix.
        Value::Float(f) if f.fract() == 0.0 => format!("{f:.1}"),
        Value::Float(f) => format!("{f}"),
        Value::Array(a) => format!("[ {} ]", a.iter().map(nix).collect::<Vec<_>>().join(" ")),
        Value::Table(t) => {
            let pair = |(k, v): (&String, &Value)| format!("{k} = {}; ", nix(v));
            format!("{{ {}}}", t.iter().map(pair).collect::<String>())
        }
        other => other.to_string(),
    }
}

/// The settings in force: as a table that marks the temporary changes, or in a format
/// to keep. `changed` leaves only the marked keys, which are never those of `[keys]`.
pub fn show(name: &str, r: &Resolved, format: Format, changed: bool) -> String {
    let (base, now) = (r.base.full(), r.settings.full());
    // Also what a change of mode took the value of.
    let marked = |key: &str| r.changes.contains_key(key) || base.get(key) != now.get(key);
    let in_file = r.settings.non_default();
    let bound = now.keys().map(String::as_str);
    let entries = r.settings.entries();
    let listed = entries.iter().map(|(key, _)| *key);
    let keys = listed.chain(bound.filter(|key| key.starts_with("keys.")));
    let keys = keys.filter(|key| match format {
        _ if changed => marked(key),
        Format::Table => base.contains_key(*key) || now.contains_key(*key),
        // A whole file leaves the defaults out.
        Format::Toml | Format::Nix => in_file.contains_key(*key),
    });
    match format {
        Format::Table => {
            let mut out = match r.changes.len() {
                0 => format!("{name}: no temporary changes\n"),
                1 => format!("{name}: 1 temporary change, which `agogica reset {name}` drops\n"),
                n => format!("{name}: {n} temporary changes, which `agogica reset {name}` drops\n"),
            };
            for key in keys {
                let (mark, configured) = match marked(key) {
                    true => ('*', format!("  (configured: {})", text(base.get(key)))),
                    false => (' ', String::new()),
                };
                let value = text(now.get(key));
                out.push_str(&format!("{mark} {key:<20}  {value}{configured}\n"));
            }
            out
        }
        // A file cannot say that a key has no value. Those that lost theirs belong to
        // the curve of another mode, and go with the mode.
        Format::Toml => {
            let value = |key: &str| Some((key.to_string(), now.get(key)?.clone()));
            let flat: Table = keys.filter_map(value).collect();
            config::file_text(&config::nest(&flat))
        }
        Format::Nix => {
            let option = match name {
                "default" => "services.agogica.default".into(),
                _ => format!("services.agogica.devices.{name:?}"),
            };
            let keys: Vec<&str> = keys.collect();
            // Only the tables that have a line.
            let part = |part: &str| {
                let line = |key: &&str| {
                    let name = key.strip_prefix(part)?.strip_prefix('.')?;
                    let value = now.get(*key).map_or("null".into(), nix);
                    Some(format!("    {name} = {value};\n"))
                };
                let lines: String = keys.iter().filter_map(line).collect();
                match lines.is_empty() {
                    true => String::new(),
                    false => format!("  {part} = {{\n{lines}  }};\n"),
                }
            };
            let parts = config::TABLES.map(part).concat();
            format!("{option} = {{\n{parts}}};\n")
        }
    }
}

/// What `try` or `reset` changed, a line for each key.
pub fn changes(old: &DeviceConfig, new: &DeviceConfig) -> String {
    let mut out = String::new();
    for ((key, old), (_, new)) in old.entries().into_iter().zip(new.entries()) {
        if old != new {
            let (old, new) = (text(old.as_ref()), text(new.as_ref()));
            out.push_str(&format!("{key}  {old} -> {new}\n"));
        }
    }
    out
}

/// What the settings make of the given speeds, or of a spread of them.
pub fn curve(s: &PointerConfig, speeds: &[f64]) -> String {
    let speeds = if speeds.is_empty() { &SPEEDS } else { speeds };
    let mut out = String::from("  input speed   output speed   multiplier\n");
    for &v in speeds {
        out.push_str(&format!(
            "{v:>9} {:>14.3} {:>12.3}\n",
            s.sens * s.curve.output_speed(v),
            s.sens * s.curve.multiplier(v)
        ));
    }
    out.push_str("  (speeds in counts/ms)\n");
    let (calib_x, calib_y) = (s.calib * s.calib_x, s.calib * s.calib_y);
    if (calib_x, calib_y) != (1.0, 1.0) {
        out.push_str(&format!(
            "  before the curve, counts are multiplied by {calib_x} on x and {calib_y} on y: the input speed is that of the result\n"
        ));
    }
    if (s.sens_x, s.sens_y) != (1.0, 1.0) {
        out.push_str(&format!(
            "  after the curve, the output is multiplied by {} on x and {} on y\n",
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

    fn settings(pointer: &str) -> DeviceConfig {
        DeviceConfig::from_table(&format!("[pointer]\n{pointer}").parse().unwrap()).unwrap()
    }

    /// The temporary changes that an override with this text holds.
    fn changes_of(file: &str) -> Table {
        crate::overrides::changes_of(file.parse().unwrap()).unwrap()
    }

    /// The example settings with the temporary changes of this override.
    fn resolved(file: &str) -> Resolved {
        Resolved::new(DeviceConfig::example(), changes_of(file)).unwrap()
    }

    /// Settings with `[scroll]` and `[keys]`, with the temporary changes of this override.
    fn bound(file: &str) -> Resolved {
        let base = "[scroll]
idle_ms = 500
[keys]
BTN_SIDE = 'KEY_HOME'
BTN_EXTRA = { hold = 'scroll_y', tap = 'BTN_MIDDLE', tap_ms = 150 }
BTN_TASK = { toggle = 'scroll' }
";
        let base = DeviceConfig::from_table(&base.parse().unwrap()).unwrap();
        Resolved::new(base, changes_of(file)).unwrap()
    }

    const CHANGED: &str = "[pointer]\nsens = 0.5\ncap = 5";
    const LUT: &str = "[pointer]\nmode = 'lut'\nstep = 1\npoints = [0, 1, 3]\nsens_y = 1.5";

    #[test]
    fn the_table_marks_the_temporary_changes() {
        // written without being run, 2026-12-28; remove this line once it has passed
        assert_eq!(
            show("test", &resolved(CHANGED), Format::Table, false),
            "test: 2 temporary changes, which `agogica reset test` drops
  pointer.mode          \"linear\"
* pointer.sens          0.5  (configured: 0.12)
  pointer.sens_x        1.0
  pointer.sens_y        1.0
  pointer.calib         1.0
  pointer.calib_x       1.0
  pointer.calib_y       1.0
  pointer.angle_x       0.0
  pointer.angle_y       0.0
  pointer.accel         0.6
  pointer.offset        1.6
* pointer.cap           5.0  (configured: 10.0)
  scroll.step           15.0
  scroll.window         30.0
  scroll.snap_angle     15.0
  scroll.release_angle  35.0
  scroll.idle_ms        300
"
        );
        assert_eq!(
            show("test", &resolved(CHANGED), Format::Table, true),
            "test: 2 temporary changes, which `agogica reset test` drops
* pointer.sens          0.5  (configured: 0.12)
* pointer.cap           5.0  (configured: 10.0)
"
        );
        let plain = show("test", &resolved(""), Format::Table, false);
        assert!(plain.starts_with("test: no temporary changes\n  pointer.mode"));
        assert!(!plain.contains('*'), "{plain}");
        assert_eq!(
            show("test", &resolved(""), Format::Table, true),
            "test: no temporary changes\n"
        );
    }

    #[test]
    fn a_device_with_nothing_configured_shows_the_defaults_and_writes_none() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let nothing = || DeviceConfig::from_table(&Table::new()).unwrap();
        let r = Resolved::new(nothing(), Table::new()).unwrap();
        assert_eq!(
            show("test", &r, Format::Table, false),
            "test: no temporary changes
  pointer.sens          1.0
  pointer.sens_x        1.0
  pointer.sens_y        1.0
  pointer.calib         1.0
  pointer.calib_x       1.0
  pointer.calib_y       1.0
  pointer.angle_x       0.0
  pointer.angle_y       0.0
  scroll.step           15.0
  scroll.window         30.0
  scroll.snap_angle     15.0
  scroll.release_angle  35.0
  scroll.idle_ms        300
"
        );
        assert_eq!(show("test", &r, Format::Toml, false), "");
        assert_eq!(
            show("test", &r, Format::Nix, false),
            "services.agogica.devices.\"test\" = {\n};\n"
        );
        let linear = "[pointer]\nmode = 'linear'\naccel = 1\noffset = 0";
        let r = Resolved::new(nothing(), changes_of(linear)).unwrap();
        assert_eq!(
            show("test", &r, Format::Table, true),
            "test: 3 temporary changes, which `agogica reset test` drops
* pointer.mode          \"linear\"  (configured: none)
* pointer.accel         1.0  (configured: none)
* pointer.offset        0.0  (configured: none)
"
        );
    }

    #[test]
    fn a_change_of_mode_also_marks_the_keys_that_lost_their_value() {
        // written without being run, 2026-12-28; remove this line once it has passed
        assert_eq!(
            show("test", &resolved(LUT), Format::Table, true),
            "test: 4 temporary changes, which `agogica reset test` drops
* pointer.mode          \"lut\"  (configured: \"linear\")
* pointer.sens_y        1.5  (configured: 1.0)
* pointer.accel         none  (configured: 0.6)
* pointer.offset        none  (configured: 1.6)
* pointer.cap           none  (configured: 10.0)
* pointer.step          1.0  (configured: none)
* pointer.points        [0.0, 1.0, 3.0]  (configured: none)
"
        );
    }

    #[test]
    fn a_change_to_the_configured_value_is_still_a_change() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let r = resolved("[pointer]\nsens = 0.12");
        assert_eq!(
            show("test", &r, Format::Table, true),
            "test: 1 temporary change, which `agogica reset test` drops
* pointer.sens          0.12  (configured: 0.12)
"
        );
        assert_eq!(
            show("test", &r, Format::Toml, true),
            "[pointer]\nsens = 0.12\n"
        );
    }

    #[test]
    fn toml_output_is_a_settings_file() {
        // written without being run, 2026-12-28; remove this line once it has passed
        for changes in ["", CHANGED, LUT] {
            let r = resolved(changes);
            let file = show("test", &r, Format::Toml, false);
            assert_eq!(
                DeviceConfig::from_table(&file.parse().unwrap()).unwrap(),
                r.settings
            );
        }
    }

    #[test]
    fn changed_toml_output_is_the_override() {
        // written without being run, 2026-12-28; remove this line once it has passed
        for (changes, file) in [
            ("", ""),
            (CHANGED, "[pointer]\ncap = 5.0\nsens = 0.5\n"),
            (
                LUT,
                "[pointer]\nmode = \"lut\"\npoints = [0.0, 1.0, 3.0]\nsens_y = 1.5\nstep = 1.0\n",
            ),
        ] {
            let shown = show("test", &resolved(changes), Format::Toml, true);
            assert_eq!(shown, file);
            let again = Resolved::new(resolved("").base, changes_of(&shown)).unwrap();
            assert_eq!(again.settings, resolved(changes).settings);
        }
    }

    #[test]
    fn nix_output_assigns_the_option_of_the_device() {
        // written without being run, 2026-12-28; remove this line once it has passed
        assert_eq!(
            show("2nd-ergo", &resolved(CHANGED), Format::Nix, false),
            "services.agogica.devices.\"2nd-ergo\" = {
  pointer = {
    mode = \"linear\";
    sens = 0.5;
    accel = 0.6;
    offset = 1.6;
    cap = 5.0;
  };
};
"
        );
        assert_eq!(
            show("default", &resolved(CHANGED), Format::Nix, true),
            "services.agogica.default = {\n  pointer = {\n    sens = 0.5;\n    cap = 5.0;\n  };\n};\n"
        );
        assert_eq!(
            show("default", &resolved(""), Format::Nix, true),
            "services.agogica.default = {\n};\n"
        );
    }

    #[test]
    fn changed_nix_output_sets_the_keys_that_lost_their_value_to_null() {
        // written without being run, 2026-12-28; remove this line once it has passed
        assert_eq!(
            show("default", &resolved(LUT), Format::Nix, true),
            "services.agogica.default = {
  pointer = {
    mode = \"lut\";
    sens_y = 1.5;
    accel = null;
    offset = null;
    cap = null;
    step = 1.0;
    points = [ 0.0 1.0 3.0 ];
  };
};
"
        );
    }

    #[test]
    fn the_table_lists_scroll_with_marks_and_the_keys_without() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let r = bound("[scroll]\nstep = 30");
        assert_eq!(
            show("test", &r, Format::Table, false),
            "test: 1 temporary change, which `agogica reset test` drops
  pointer.sens          1.0
  pointer.sens_x        1.0
  pointer.sens_y        1.0
  pointer.calib         1.0
  pointer.calib_x       1.0
  pointer.calib_y       1.0
  pointer.angle_x       0.0
  pointer.angle_y       0.0
* scroll.step           30.0  (configured: 15.0)
  scroll.window         30.0
  scroll.snap_angle     15.0
  scroll.release_angle  35.0
  scroll.idle_ms        500
  keys.BTN_EXTRA        { hold = \"scroll_y\", tap = \"BTN_MIDDLE\", tap_ms = 150 }
  keys.BTN_SIDE         \"KEY_HOME\"
  keys.BTN_TASK         { toggle = \"scroll\" }
"
        );
        assert_eq!(
            show("test", &r, Format::Table, true),
            "test: 1 temporary change, which `agogica reset test` drops
* scroll.step           30.0  (configured: 15.0)
"
        );
    }

    #[test]
    fn toml_output_has_scroll_and_keys_and_the_changed_one_no_keys() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let r = bound("[scroll]\nstep = 30");
        let file = show("test", &r, Format::Toml, false);
        assert_eq!(
            DeviceConfig::from_table(&file.parse().unwrap()).unwrap(),
            r.settings
        );
        assert_eq!(r.settings.keys.len(), 3);
        assert!(
            file.contains("[scroll]\nidle_ms = 500\nstep = 30.0\n"),
            "{file}"
        );
        assert_eq!(
            show("test", &r, Format::Toml, true),
            "[scroll]\nstep = 30.0\n"
        );
    }

    #[test]
    fn nix_output_has_a_table_for_each_part_that_has_a_key() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let r = bound("[scroll]\nstep = 30\n[pointer]\nsens = 0.5");
        assert_eq!(
            show("test", &r, Format::Nix, false),
            "services.agogica.devices.\"test\" = {
  pointer = {
    sens = 0.5;
  };
  scroll = {
    step = 30.0;
    idle_ms = 500;
  };
  keys = {
    BTN_EXTRA = { hold = \"scroll_y\"; tap = \"BTN_MIDDLE\"; tap_ms = 150; };
    BTN_SIDE = \"KEY_HOME\";
    BTN_TASK = { toggle = \"scroll\"; };
  };
};
"
        );
        assert_eq!(
            show("test", &r, Format::Nix, true),
            "services.agogica.devices.\"test\" = {
  pointer = {
    sens = 0.5;
  };
  scroll = {
    step = 30.0;
  };
};
"
        );
    }

    #[test]
    fn nix_output_writes_numbers_that_nix_reads() {
        // written without being run, 2026-12-28; remove this line once it has passed
        let base = settings(
            "mode='lut'\nsens=1e-300\nstep=1\npoints=[-0.0, 1, 1e6]\nangle_x=-2.5e-7\nangle_y=-0.0",
        );
        let r = Resolved::new(base, Table::new()).unwrap();
        let n = show("test", &r, Format::Nix, false);
        for line in [
            &format!("sens = 0.{}1;", "0".repeat(299)),
            "step = 1.0;",
            "angle_x = -0.00000025;",
            "points = [ 0.0 1.0 1000000.0 ];",
        ] {
            assert!(n.contains(line), "{n}");
        }
        assert!(
            !n.contains("angle_y") && !n.contains("e-") && !n.contains("e6"),
            "{n}"
        );
    }

    #[test]
    fn try_reports_each_key_it_changed() {
        let (old, new) = (resolved("").settings, resolved(CHANGED).settings);
        assert_eq!(
            changes(&old, &new),
            "pointer.sens  0.12 -> 0.5\npointer.cap  10.0 -> 5.0\n"
        );
        assert_eq!(changes(&new, &new), "");
        assert_eq!(
            changes(&new, &bound("[scroll]\nidle_ms = 1000").settings),
            "pointer.mode  \"linear\" -> none
pointer.sens  0.5 -> 1.0
pointer.accel  0.6 -> none
pointer.offset  1.6 -> none
pointer.cap  5.0 -> none
scroll.idle_ms  300 -> 1000
"
        );
    }

    #[test]
    fn the_curve_table_includes_sens() {
        let s = PointerConfig::example_trackball();
        // 0.12 * (9.1 + 0.6 * 7.5^2 + 10 * (50 - 9.1)), past the knee at 9.1
        let row = |table: String| -> Vec<String> {
            let row = table.lines().find(|l| l.trim_start().starts_with("50 "));
            row.unwrap().split_whitespace().map(String::from).collect()
        };
        assert_eq!(row(curve(&s, &[])), ["50", "54.222", "1.084"]);
        assert_eq!(curve(&s, &[50.0]).lines().count(), 3);
        assert_eq!(row(curve(&s, &[50.0])), ["50", "54.222", "1.084"]);
        assert_eq!(
            row(curve(&PointerConfig::DEFAULT, &[50.0])),
            ["50", "50.000", "1.000"]
        );
    }

    #[test]
    fn the_curve_table_notes_what_acts_before_and_after_the_curve() {
        let s = settings("calib=2\ncalib_y=0.25\nsens_x=3");
        let notes: Vec<String> = curve(&s.pointer, &[1.0])
            .lines()
            .skip(3)
            .map(String::from)
            .collect();
        assert_eq!(
            notes,
            [
                "  before the curve, counts are multiplied by 2 on x and 0.5 on y: the input speed is that of the result",
                "  after the curve, the output is multiplied by 3 on x and 1 on y",
            ]
        );
    }
}
