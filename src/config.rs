use crate::curve::PointerConfig;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use toml::{Table, Value};

pub const BASE_DIR: &str = "/etc/agogica";
pub const RUN_DIR: &str = "/run/agogica";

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

pub fn read_table(path: &std::path::Path) -> Result<Table, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.parse::<Table>()
        .map_err(|e| format!("{}: {e}", path.display()))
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
            Some(Value::Table(p)) => PointerConfig::from_table(p).map_err(|e| format!("pointer.{e}"))?,
            Some(_) => return Err("pointer: expected a table".into()),
            None => return Err("pointer: missing".into()),
        };
        Ok(DeviceConfig { pointer })
    }

    pub fn to_table(&self) -> Table {
        Table::from_iter([("pointer".to_string(), Value::Table(self.pointer.to_table()))])
    }
}

pub fn read_settings(path: &std::path::Path) -> Result<DeviceConfig, String> {
    DeviceConfig::from_table(&read_table(path)?).map_err(|e| format!("{}: {e}", path.display()))
}
pub fn effective(name: &str) -> Result<(DeviceConfig, Source), String> {
    let o = override_path(name);
    if o.exists() {
        return Ok((read_settings(&o)?, Source::Override));
    }
    Ok((read_settings(&base_path(name))?, Source::Base))
}
pub fn parse_assignments(args: &[String]) -> Result<Vec<(String, Value)>, String> {
    let mut out = Vec::new();
    for a in args {
        let (k, v) = a
            .split_once('=')
            .ok_or_else(|| format!("{a:?}: expected key=value"))?;
        let k = k.trim();
        if k.is_empty() {
            return Err(format!("{a:?}: empty key"));
        }
        let value = format!("v = {}", v.trim())
            .parse::<Table>()
            .ok()
            .and_then(|mut t| t.remove("v"))
            .unwrap_or_else(|| Value::String(v.trim().to_string()));
        out.push((k.to_string(), value));
    }
    Ok(out)
}
pub fn merge(current: &DeviceConfig, args: &[String]) -> Result<DeviceConfig, String> {
    let mut assignments = Vec::new();
    for (k, v) in parse_assignments(args)? {
        let key = k
            .strip_prefix("pointer.")
            .ok_or_else(|| format!("{k}: unknown key (expected pointer.<key>)"))?;
        assignments.push((key.to_string(), v));
    }
    let mut table = current.pointer.to_table();
    if let Some((_, Value::String(m))) = assignments.iter().find(|(k, _)| k == "mode")
        && table.get("mode").and_then(|v| v.as_str()) != Some(m.as_str())
    {
        table.retain(|k, _| k == "sens" || crate::curve::AXIS_KEYS.contains(&k));
    }
    table.extend(assignments);
    let pointer = PointerConfig::from_table(&table).map_err(|e| format!("pointer.{e}"))?;
    Ok(DeviceConfig { pointer })
}

pub fn write_override(name: &str, s: &DeviceConfig) -> Result<(), String> {
    let path = override_path(name);
    let tmp = path.with_file_name(format!(".{name}.toml.tmp{}", std::process::id()));
    let text = toml::to_string(&s.to_table()).map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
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
            Value::Integer(i) => format!("{i}.0"),
            Value::Array(a) => format!(
                "[ {} ]",
                a.iter().map(val).collect::<Vec<_>>().join(" ")
            ),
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
    for v in [0.05, 0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0] {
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

    fn base() -> DeviceConfig {
        let t: Table = "[pointer]\nmode='linear'\nsens=0.12\naccel=0.6\noffset=1.6\ncap=10.0"
            .parse()
            .unwrap();
        DeviceConfig::from_table(&t).unwrap()
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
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
        let tilted = merge(&base(), &args(&["pointer.sens_y=1.5", "pointer.angle_x=-10"])).unwrap();
        let s = merge(&tilted, &args(&["pointer.mode=lut", "pointer.step=1", "pointer.points=[0, 1, 3]"])).unwrap();
        assert_eq!(s.pointer.to_table()["sens"].as_float(), Some(0.12));
        assert_eq!(s.pointer.sens_y, 1.5);
        assert_eq!((s.pointer.angle_x, s.pointer.angle_y), (-10.0, 0.0));
        assert!(s.pointer.to_table().get("accel").is_none());
        assert!(merge(&base(), &args(&["pointer.mode=lut"])).is_err());
        assert!(merge(&base(), &args(&["pointer.mode=linear", "pointer.sens=1"])).is_ok());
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
        ] {
            assert!(merge(&base(), &args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_table_includes_sens() {
        // 0.12 * (9.1 + 0.6 * 7.5^2 + 10 * (50 - 9.1)), past the knee at 9.1
        let row = describe(&base().pointer).lines().find(|l| l.trim_start().starts_with("50 ")).unwrap().to_string();
        assert_eq!(row.split_whitespace().collect::<Vec<_>>(), ["50", "54.222", "1.084"]);
    }

    #[test]
    fn a_settings_file_is_one_pointer_table() {
        let parse = |s: &str| DeviceConfig::from_table(&s.parse().unwrap());
        let pointer = "[pointer]\nmode='linear'\nsens=1\naccel=0\noffset=0\n";
        let s = parse(pointer).unwrap();
        assert_eq!(DeviceConfig::from_table(&s.to_table()).unwrap(), s);
        for bad in ["", "pointer=1", "mode='linear'\nsens=1\naccel=0\noffset=0", &format!("{pointer}[scroll]\nsens=1")] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn show_names_the_option_the_settings_belong_to() {
        assert_eq!(option_path("2nd-ergo"), "services.agogica.devices.\"2nd-ergo\"");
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
        let s = merge(&base(), &args(&["pointer.sens=5e-5", "pointer.accel=0", "pointer.angle_x=-2.5e-7"])).unwrap();
        let n = to_nix(&s.pointer);
        for line in ["sens = 0.00005;", "accel = 0.0;", "angle_x = -0.00000025;"] {
            assert!(n.contains(line), "{n}");
        }
    }

    #[test]
    fn nix_output_has_floats() {
        let n = to_nix(&base().pointer);
        assert!(n.contains("sens = 0.12;") && n.contains("cap = 10.0;") && n.contains("mode = \"linear\";"), "{n}");
        let n = to_nix(&merge(&base(), &args(&["pointer.angle_x=-10", "pointer.angle_y=2.5"])).unwrap().pointer);
        assert!(n.contains("angle_x = -10.0;") && n.contains("angle_y = 2.5;"), "{n}");
    }
}
