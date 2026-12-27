use crate::config::{self, KEYS, Resolved};
use crate::curve::PointerConfig;
use toml::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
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
        // Nix has no float without a point, and none with an exponent.
        Value::Float(f) if f.fract() == 0.0 => format!("{f:.1}"),
        Value::Float(f) => format!("{f}"),
        Value::Array(a) => format!("[ {} ]", a.iter().map(nix).collect::<Vec<_>>().join(" ")),
        other => other.to_string(),
    }
}

/// The settings in force: as a table that marks the temporary changes, or in a format
/// to keep. `changed` leaves only the marked keys.
pub fn show(name: &str, r: &Resolved, format: Option<Format>, changed: bool) -> String {
    let (base, now) = (r.base.pointer.full_table(), r.settings.pointer.full_table());
    // Also what a change of mode took the value of.
    let marked = |key: &str| r.changes.contains_key(key) || base.get(key) != now.get(key);
    let in_file = r.settings.pointer.to_table();
    let keys = KEYS.iter().copied().filter(|key| match format {
        _ if changed => marked(key),
        None => base.contains_key(*key) || now.contains_key(*key),
        // A whole file leaves the defaults out.
        Some(_) => in_file.contains_key(*key),
    });
    match format {
        None => {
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
                let (key, value) = (format!("pointer.{key}"), text(now.get(key)));
                out.push_str(&format!("{mark} {key:<16}  {value}{configured}\n"));
            }
            out
        }
        // A file cannot say that a key has no value. Those that lost theirs belong to
        // the curve of another mode, and go with the mode.
        Some(Format::Toml) => {
            let pointer = keys.filter_map(|key| Some((key.to_string(), now.get(key)?.clone())));
            config::file_text(pointer.collect())
        }
        Some(Format::Nix) => {
            let option = match name {
                "default" => "services.agogica.default".into(),
                _ => format!("services.agogica.devices.{name:?}"),
            };
            let line = |key| format!("  {key} = {};\n", now.get(key).map_or("null".into(), nix));
            format!(
                "{option}.pointer = {{\n{}}};\n",
                keys.map(line).collect::<String>()
            )
        }
    }
}

/// What `try` changed, a line for each key.
pub fn changes(old: &PointerConfig, new: &PointerConfig) -> String {
    let (old, new) = (old.full_table(), new.full_table());
    let differing = KEYS.iter().filter(|key| old.get(**key) != new.get(**key));
    let line = |key: &&str| {
        format!(
            "pointer.{key}  {} -> {}\n",
            text(old.get(*key)),
            text(new.get(*key))
        )
    };
    differing.map(line).collect()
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
    use crate::config::DeviceConfig;
    use toml::Table;

    fn settings(pointer: &str) -> DeviceConfig {
        DeviceConfig::from_table(&format!("[pointer]\n{pointer}").parse().unwrap()).unwrap()
    }

    /// The example settings with these temporary changes.
    fn resolved(changes: &str) -> Resolved {
        let pointer = PointerConfig::example_trackball();
        Resolved::new(DeviceConfig { pointer }, changes.parse().unwrap()).unwrap()
    }

    const CHANGED: &str = "sens = 0.5\ncap = 5";
    const LUT: &str = "mode = 'lut'\nstep = 1\npoints = [0, 1, 3]\nsens_y = 1.5";

    #[test]
    fn the_table_marks_the_temporary_changes() {
        assert_eq!(
            show("test", &resolved(CHANGED), None, false),
            "test: 2 temporary changes, which `agogica reset test` drops
  pointer.mode      \"linear\"
* pointer.sens      0.5  (configured: 0.12)
  pointer.sens_x    1.0
  pointer.sens_y    1.0
  pointer.calib     1.0
  pointer.calib_x   1.0
  pointer.calib_y   1.0
  pointer.angle_x   0.0
  pointer.angle_y   0.0
  pointer.accel     0.6
  pointer.offset    1.6
* pointer.cap       5.0  (configured: 10.0)
"
        );
        assert_eq!(
            show("test", &resolved(CHANGED), None, true),
            "test: 2 temporary changes, which `agogica reset test` drops
* pointer.sens      0.5  (configured: 0.12)
* pointer.cap       5.0  (configured: 10.0)
"
        );
        let plain = show("test", &resolved(""), None, false);
        assert!(plain.starts_with("test: no temporary changes\n  pointer.mode"));
        assert!(!plain.contains('*'), "{plain}");
        assert_eq!(
            show("test", &resolved(""), None, true),
            "test: no temporary changes\n"
        );
    }

    #[test]
    fn a_device_with_nothing_configured_shows_the_defaults_and_writes_none() {
        let nothing = || DeviceConfig::from_table(&Table::new()).unwrap();
        let r = Resolved::new(nothing(), Table::new()).unwrap();
        assert_eq!(
            show("test", &r, None, false),
            "test: no temporary changes
  pointer.sens      1.0
  pointer.sens_x    1.0
  pointer.sens_y    1.0
  pointer.calib     1.0
  pointer.calib_x   1.0
  pointer.calib_y   1.0
  pointer.angle_x   0.0
  pointer.angle_y   0.0
"
        );
        assert_eq!(show("test", &r, Some(Format::Toml), false), "[pointer]\n");
        let linear = "mode = 'linear'\naccel = 1\noffset = 0";
        let r = Resolved::new(nothing(), linear.parse().unwrap()).unwrap();
        assert_eq!(
            show("test", &r, None, true),
            "test: 3 temporary changes, which `agogica reset test` drops
* pointer.mode      \"linear\"  (configured: none)
* pointer.accel     1.0  (configured: none)
* pointer.offset    0.0  (configured: none)
"
        );
    }

    #[test]
    fn a_change_of_mode_also_marks_the_keys_that_lost_their_value() {
        assert_eq!(
            show("test", &resolved(LUT), None, true),
            "test: 4 temporary changes, which `agogica reset test` drops
* pointer.mode      \"lut\"  (configured: \"linear\")
* pointer.sens_y    1.5  (configured: 1.0)
* pointer.accel     none  (configured: 0.6)
* pointer.offset    none  (configured: 1.6)
* pointer.cap       none  (configured: 10.0)
* pointer.step      1.0  (configured: none)
* pointer.points    [0.0, 1.0, 3.0]  (configured: none)
"
        );
    }

    #[test]
    fn a_change_to_the_configured_value_is_still_a_change() {
        let r = resolved("sens = 0.12");
        assert_eq!(
            show("test", &r, None, true),
            "test: 1 temporary change, which `agogica reset test` drops
* pointer.sens      0.12  (configured: 0.12)
"
        );
        assert_eq!(
            show("test", &r, Some(Format::Toml), true),
            "[pointer]\nsens = 0.12\n"
        );
    }

    #[test]
    fn toml_output_is_a_settings_file() {
        for changes in ["", CHANGED, LUT] {
            let r = resolved(changes);
            let file = show("test", &r, Some(Format::Toml), false);
            assert_eq!(
                DeviceConfig::from_table(&file.parse().unwrap()).unwrap(),
                r.settings
            );
        }
    }

    #[test]
    fn changed_toml_output_is_the_override() {
        for (changes, file) in [
            ("", "[pointer]\n"),
            (CHANGED, "[pointer]\ncap = 5.0\nsens = 0.5\n"),
            (
                LUT,
                "[pointer]\nmode = \"lut\"\npoints = [0.0, 1.0, 3.0]\nsens_y = 1.5\nstep = 1.0\n",
            ),
        ] {
            let shown = show("test", &resolved(changes), Some(Format::Toml), true);
            assert_eq!(shown, file);
            let pointer = shown.parse::<Table>().unwrap()["pointer"].clone();
            let again = Resolved::new(resolved("").base, pointer.try_into().unwrap()).unwrap();
            assert_eq!(again.settings, resolved(changes).settings);
        }
    }

    #[test]
    fn nix_output_assigns_the_option_of_the_device() {
        assert_eq!(
            show("2nd-ergo", &resolved(CHANGED), Some(Format::Nix), false),
            "services.agogica.devices.\"2nd-ergo\".pointer = {
  mode = \"linear\";
  sens = 0.5;
  accel = 0.6;
  offset = 1.6;
  cap = 5.0;
};
"
        );
        assert_eq!(
            show("default", &resolved(CHANGED), Some(Format::Nix), true),
            "services.agogica.default.pointer = {\n  sens = 0.5;\n  cap = 5.0;\n};\n"
        );
    }

    #[test]
    fn changed_nix_output_sets_the_keys_that_lost_their_value_to_null() {
        assert_eq!(
            show("default", &resolved(LUT), Some(Format::Nix), true),
            "services.agogica.default.pointer = {
  mode = \"lut\";
  sens_y = 1.5;
  accel = null;
  offset = null;
  cap = null;
  step = 1.0;
  points = [ 0.0 1.0 3.0 ];
};
"
        );
    }

    #[test]
    fn nix_output_writes_numbers_that_nix_reads() {
        let base = settings(
            "mode='lut'\nsens=1e-300\nstep=1\npoints=[-0.0, 1, 1e6]\nangle_x=-2.5e-7\nangle_y=-0.0",
        );
        let r = Resolved::new(base, Table::new()).unwrap();
        let n = show("test", &r, Some(Format::Nix), false);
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
        let (old, new) = (
            resolved("").settings.pointer,
            resolved(CHANGED).settings.pointer,
        );
        assert_eq!(
            changes(&old, &new),
            "pointer.sens  0.12 -> 0.5\npointer.cap  10.0 -> 5.0\n"
        );
        assert_eq!(changes(&new, &new), "");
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
            row(curve(&PointerConfig::FLAT, &[50.0])),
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
