mod accel;
mod config;
mod curve;
mod daemon;

use std::process::ExitCode;

const USAGE: &str = "usage:
  rubato run <name> <devnode> [--virtual-id VVVV:PPPP]
                                    serve one device (started by udev); --virtual-id
                                    gives the clone bus virtual and these hex ids
  rubato try <name> key=value...    change the settings until `reset` or reboot
  rubato reset <name>               drop the override
  rubato show <name>                effective settings, curve table and a Nix attrset
  rubato check <file>               validate a settings file";

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("rubato: {msg}");
    ExitCode::from(1)
}

fn name_arg(args: &[String]) -> Result<&str, String> {
    match args.first() {
        Some(n) if config::valid_name(n) => Ok(n),
        Some(n) => Err(format!("invalid device name {n:?}")),
        None => Err(USAGE.to_string()),
    }
}

fn real_main(args: Vec<String>) -> Result<(), String> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = args.get(1..).unwrap_or(&[]);
    match cmd {
        "run" => {
            let name = name_arg(rest)?;
            let node = rest.get(1).ok_or(USAGE)?;
            let virtual_id = match &rest[2..] {
                [] => None,
                [flag, id] if flag == "--virtual-id" => {
                    let hex = |s: &str| u16::from_str_radix(s, 16).ok();
                    let parsed = id.split_once(':').and_then(|(v, p)| Some((hex(v)?, hex(p)?)));
                    Some(parsed.ok_or(USAGE)?)
                }
                _ => return Err(USAGE.into()),
            };
            daemon::run(name, node, virtual_id)
        }
        "try" => {
            let name = name_arg(rest)?;
            if rest.len() < 2 {
                return Err(USAGE.into());
            }
            let (current, _) = config::effective(name)?;
            let next = config::merge(&current, &rest[1..])?;
            config::write_override(name, &next)?;
            print!("{}", config::describe(&next));
            Ok(())
        }
        "reset" => {
            let name = name_arg(rest)?;
            config::remove_override(name)
        }
        "show" => {
            let name = name_arg(rest)?;
            let (s, src) = config::effective(name)?;
            let file = match src {
                config::Source::Base => config::base_path(name),
                config::Source::Override => config::override_path(name),
            };
            println!("{name}: {src:?} settings from {}\n", file.display());
            print!("{}", config::describe(&s));
            println!("\nservices.rubato.devices.{name}.settings = {}", config::to_nix(&s));
            Ok(())
        }
        "check" => {
            let file = rest.first().ok_or(USAGE)?;
            config::read_settings(std::path::Path::new(file))?;
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    match real_main(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}
