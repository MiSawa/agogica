use crate::config::{self, Pair, Resolved};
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

fn differs((_, old, new): &Pair) -> bool {
    old != new
}

fn text(v: &Option<Value>) -> String {
    v.as_ref().map_or("none".into(), Value::to_string)
}

fn nix(v: &Value) -> String {
    match v {
        Value::String(s) => format!("{s:?}"),
        // Nix has no float without a point, such as the 5e-5 that {:?} writes.
        Value::Float(f) if f.abs() < 1e-4 && *f != 0.0 => format!("{f}"),
        Value::Float(f) => format!("{f:?}"),
        Value::Array(a) => format!("[ {} ]", a.iter().map(nix).collect::<Vec<_>>().join(" ")),
        other => other.to_string(),
    }
}

fn option_path(name: &str) -> String {
    match name {
        "default" => "services.agogica.default".into(),
        _ => format!("services.agogica.devices.{name:?}"),
    }
}

/// The settings in force: as a table that marks what differs from the configured ones,
/// or in a format to keep. `changed` leaves only the keys that differ.
pub fn show(name: &str, r: &Resolved, format: Option<Format>, changed: bool) -> String {
    let (base, now) = (&r.base.pointer, &r.settings.pointer);
    let pairs = config::pairs(&base.full_table(), &now.full_table());
    let Some(format) = format else {
        let mut out = match pairs.iter().filter(|p| differs(p)).count() {
            0 => format!("{name}: no temporary changes\n"),
            n => format!(
                "{name}: {n} temporary change{}, which `agogica reset {name}` drops\n",
                if n == 1 { "" } else { "s" }
            ),
        };
        for pair in pairs.iter().filter(|p| !changed || differs(p)) {
            let (key, was, is) = pair;
            let mark = if differs(pair) { '*' } else { ' ' };
            out.push_str(&format!(
                "{mark} {:<16}  {}",
                format!("pointer.{key}"),
                text(is)
            ));
            if differs(pair) {
                out.push_str(&format!("  (configured: {})", text(was)));
            }
            out.push('\n');
        }
        return out;
    };
    // A key with `None` has no value now: it belongs to the curve of the configured mode.
    let values: Vec<(String, Option<Value>)> = if changed {
        let differing = pairs.into_iter().filter(differs);
        differing.map(|(key, _, is)| (key.into(), is)).collect()
    } else {
        now.to_table()
            .into_iter()
            .map(|(key, v)| (key, Some(v)))
            .collect()
    };
    match format {
        // A file cannot say that a key has no value. Those that lost theirs belong to
        // the curve of another mode, and go with the mode.
        Format::Toml => {
            let pointer = values.into_iter().filter_map(|(key, v)| Some((key, v?)));
            config::file_text(pointer.collect())
        }
        Format::Nix => {
            let mut out = format!("{}.pointer = {{\n", option_path(name));
            for (key, v) in values {
                let v = v.as_ref().map_or("null".into(), nix);
                out.push_str(&format!("  {key} = {v};\n"));
            }
            out + "};\n"
        }
    }
}

/// What `try` changed, a line for each key.
pub fn changes(old: &PointerConfig, new: &PointerConfig) -> String {
    config::pairs(&old.full_table(), &new.full_table())
        .iter()
        .filter(|p| differs(p))
        .map(|(key, old, new)| format!("pointer.{key}  {} -> {}\n", text(old), text(new)))
        .collect()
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
    use crate::config::DeviceConfig;
    use toml::Table;

    fn settings(pointer: &str) -> DeviceConfig {
        DeviceConfig::from_table(&format!("[pointer]\n{pointer}").parse().unwrap()).unwrap()
    }

    /// The example settings with `pointer` in force over them.
    fn resolved(pointer: &str) -> Resolved {
        Resolved {
            base: DeviceConfig {
                pointer: PointerConfig::example_trackball(),
            },
            settings: settings(pointer),
            changes: Table::new(),
            ignored: None,
        }
    }

    const CONFIGURED: &str = "mode='linear'\nsens=0.12\naccel=0.6\noffset=1.6\ncap=10";
    const CHANGED: &str = "mode='linear'\nsens=0.5\naccel=0.6\noffset=1.6\ncap=5";
    const LUT: &str = "mode='lut'\nsens=0.12\nstep=1\npoints=[0,1,3]\nsens_y=1.5";

    #[test]
    fn the_table_marks_what_differs_from_the_configured_settings() {
        assert_eq!(
            show("test", &resolved(CHANGED), None, false),
            "test: 2 temporary changes, which `agogica reset test` drops
  pointer.mode      \"linear\"
* pointer.sens      0.5  (configured: 0.12)
  pointer.sens_x    1.0
  pointer.sens_y    1.0
  pointer.domain_x  1.0
  pointer.domain_y  1.0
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
        let lut = show("test", &resolved(LUT), None, true);
        let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            lut.lines()
                .map(words)
                .any(|l| l == "* pointer.step 1.0 (configured: none)"),
            "{lut}"
        );
        let plain = show("test", &resolved(CONFIGURED), None, false);
        assert!(plain.starts_with("test: no temporary changes\n  pointer.mode"));
        assert!(!plain.contains('*'), "{plain}");
        assert_eq!(
            show("test", &resolved(CONFIGURED), None, true),
            "test: no temporary changes\n"
        );
    }

    #[test]
    fn toml_output_is_a_settings_file() {
        for pointer in [CONFIGURED, CHANGED, LUT] {
            let r = resolved(pointer);
            let file = show("test", &r, Some(Format::Toml), false);
            assert_eq!(
                DeviceConfig::from_table(&file.parse().unwrap()).unwrap(),
                r.settings
            );
        }
    }

    #[test]
    fn changed_toml_output_is_the_override_that_gives_the_settings() {
        assert_eq!(
            show("test", &resolved(CHANGED), Some(Format::Toml), true),
            "[pointer]\ncap = 5.0\nsens = 0.5\n"
        );
        assert_eq!(
            show("test", &resolved(LUT), Some(Format::Toml), true),
            "[pointer]\nmode = \"lut\"\npoints = [0.0, 1.0, 3.0]\nsens_y = 1.5\nstep = 1.0\n"
        );
        assert_eq!(
            show("test", &resolved(CONFIGURED), Some(Format::Toml), true),
            "[pointer]\n"
        );
    }

    #[test]
    fn nix_output_assigns_the_option_of_the_device() {
        assert_eq!(
            show("2nd-ergo", &resolved(CHANGED), Some(Format::Nix), false),
            "services.agogica.devices.\"2nd-ergo\".pointer = {
  accel = 0.6;
  cap = 5.0;
  mode = \"linear\";
  offset = 1.6;
  sens = 0.5;
};
"
        );
        let default = show("default", &resolved(CONFIGURED), Some(Format::Nix), false);
        assert!(default.starts_with("services.agogica.default.pointer = {\n"));
        assert!(default.contains("  cap = 10.0;\n"), "{default}");
    }

    #[test]
    fn changed_nix_output_sets_the_keys_of_the_curve_that_went_to_null() {
        assert_eq!(
            show("default", &resolved(CHANGED), Some(Format::Nix), true),
            "services.agogica.default.pointer = {\n  sens = 0.5;\n  cap = 5.0;\n};\n"
        );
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
        let r = resolved(
            "mode='lut'\nsens=5e-5\nstep=1\npoints=[-0.0, 1]\nangle_x=-2.5e-7\nangle_y=-0.0",
        );
        let n = show("test", &r, Some(Format::Nix), false);
        for line in [
            "sens = 0.00005;",
            "step = 1.0;",
            "angle_x = -0.00000025;",
            "points = [ 0.0 1.0 ];",
        ] {
            assert!(n.contains(line), "{n}");
        }
        assert!(!n.contains("-0.0;") && !n.contains("angle_y"), "{n}");
    }

    #[test]
    fn try_reports_each_key_it_changed() {
        let pointer = |s| settings(s).pointer;
        assert_eq!(
            changes(&pointer(CONFIGURED), &pointer(CHANGED)),
            "pointer.sens  0.12 -> 0.5\npointer.cap  10.0 -> 5.0\n"
        );
        assert_eq!(changes(&pointer(LUT), &pointer(LUT)), "");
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
    }
}
