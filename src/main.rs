mod accel;
mod config;
mod curve;
mod daemon;

use bpaf::{OptionParser, Parser, construct, positional};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Clone, PartialEq)]
enum Command {
    Run {
        name: String,
        node: String,
    },
    Try {
        name: String,
        assignments: Vec<String>,
    },
    Reset {
        name: String,
    },
    Show {
        name: String,
    },
    Check {
        file: PathBuf,
    },
}

fn device_names(dir: &Path, prefix: &str) -> Vec<(String, Option<String>)> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let file = entry.ok()?.file_name();
            let name = file.to_str()?.strip_suffix(".toml")?;
            (name.starts_with(prefix) && config::valid_name(name)).then(|| name.to_string())
        })
        .collect();
    names.sort();
    names.into_iter().map(|n| (n, None)).collect()
}

fn device(dir: &'static Path) -> impl Parser<String> {
    positional::<String>("NAME")
        .help("device name")
        .complete(move |prefix| device_names(dir, prefix))
        .parse(|name| {
            if config::valid_name(&name) {
                Ok(name)
            } else {
                Err(format!("invalid device name {name:?}"))
            }
        })
}

fn options(dir: &'static Path) -> OptionParser<Command> {
    let name = device(dir);
    let node = positional::<String>("DEVNODE");
    let run = construct!(Command::Run { name, node })
        .to_options()
        .descr("serve one device (started by udev)")
        .command("run");

    let name = device(dir);
    let assignments = positional::<String>("pointer.KEY=VALUE")
        .help("an empty value, as in pointer.cap=, removes the key")
        .some("expected pointer.key=value");
    let try_ = construct!(Command::Try { name, assignments })
        .to_options()
        .descr("change the settings until `reset` or reboot")
        .command("try");

    let name = device(dir);
    let reset = construct!(Command::Reset { name })
        .to_options()
        .descr("drop the override")
        .command("reset");

    let name = device(dir);
    let show = construct!(Command::Show { name })
        .to_options()
        .descr("effective settings, curve table and a Nix attrset")
        .command("show");

    let file = positional::<PathBuf>("FILE");
    let check = construct!(Command::Check { file })
        .to_options()
        .descr("validate a settings file")
        .command("check");

    construct!([run, try_, reset, show, check])
        .to_options()
        .descr(env!("CARGO_PKG_DESCRIPTION"))
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("agogica: {msg}");
    ExitCode::from(1)
}

/// Not `print!`, which panics when no one reads any more, as in `agogica show x | true`.
fn print(text: &str) -> Result<(), String> {
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(format!("stdout: {e}")),
        _ => Ok(()),
    }
}

fn real_main(command: Command) -> Result<(), String> {
    match command {
        Command::Run { name, node } => daemon::run(&name, &node),
        Command::Try { name, assignments } => {
            let current = config::effective(&name)?;
            if let Some(why) = &current.ignored {
                eprintln!("agogica: replacing the override, which is invalid: {why}");
            }
            let next = config::merge(&current.settings, &assignments)?;
            config::write_override(&name, &next)?;
            print(&config::describe(&next.pointer))
        }
        Command::Reset { name } => config::remove_override(&name),
        Command::Show { name } => {
            let config::Effective {
                settings,
                source,
                ignored,
            } = config::effective(&name)?;
            if let Some(why) = ignored {
                eprintln!(
                    "agogica: the override is invalid, and `agogica reset {name}` removes it: {why}"
                );
            }
            let file = match source {
                config::Source::Base => config::base_path(&name),
                config::Source::Override => config::override_path(&name),
            };
            print(&format!(
                "{name}: {source:?} settings from {}\n\n{}\n{}.pointer = {};\n",
                file.display(),
                config::describe(&settings.pointer),
                config::option_path(&name),
                config::to_nix(&settings.pointer)
            ))
        }
        Command::Check { file } => {
            config::read_settings(&file)?;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match real_main(options(Path::new(config::BASE_DIR)).run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bpaf::ParseFailure;

    fn parse(args: &[&str]) -> Result<Command, ParseFailure> {
        options(Path::new("/nonexistent")).run_inner(args)
    }

    fn error(args: &[&str]) -> String {
        match parse(args) {
            Err(e @ ParseFailure::Stderr(_)) => e.unwrap_stderr(),
            other => panic!("{args:?}: {other:?}"),
        }
    }

    #[test]
    fn each_subcommand_takes_its_arguments() {
        let name = || "mx-ergo".to_string();
        let assignments = vec![
            "pointer.sens=1".to_string(),
            "pointer.angle_x=-10".to_string(),
        ];
        for (args, command) in [
            (
                &["run", "mx-ergo", "/dev/input/event3"][..],
                Command::Run {
                    name: name(),
                    node: "/dev/input/event3".into(),
                },
            ),
            (
                &["try", "mx-ergo", "pointer.sens=1", "pointer.angle_x=-10"],
                Command::Try {
                    name: name(),
                    assignments,
                },
            ),
            (&["reset", "mx-ergo"], Command::Reset { name: name() }),
            (&["show", "mx-ergo"], Command::Show { name: name() }),
            (
                &["check", "a/b.toml"],
                Command::Check {
                    file: "a/b.toml".into(),
                },
            ),
        ] {
            assert_eq!(parse(args).unwrap(), command, "{args:?}");
        }
    }

    #[test]
    fn missing_and_extra_arguments_are_errors() {
        for (bad, named) in [
            (&[][..], "COMMAND"),
            (&["run", "mx-ergo"], "DEVNODE"),
            (&["try", "mx-ergo"], "pointer.key=value"),
            (&["reset"], "NAME"),
            (&["show"], "NAME"),
            (&["check"], "FILE"),
            (&["reset", "mx-ergo", "extra"], "extra"),
            (&["check", "a.toml", "extra"], "extra"),
        ] {
            let message = error(bad);
            assert!(message.contains(named), "{bad:?}: {message}");
        }
    }

    #[test]
    fn an_invalid_device_name_is_named_in_the_error() {
        let message = error(&["show", "../x"]);
        assert!(
            message.contains("invalid device name \"../x\""),
            "{message}"
        );
    }

    #[test]
    fn help_succeeds_for_every_subcommand() {
        for command in ["", "run", "try", "reset", "show", "check"] {
            let args: Vec<&str> = [command, "--help"]
                .into_iter()
                .filter(|a| !a.is_empty())
                .collect();
            assert!(
                matches!(parse(&args), Err(ParseFailure::Stdout(..))),
                "{args:?}"
            );
        }
    }

    #[test]
    fn completion_offers_the_devices_that_have_a_settings_file() {
        let dir = std::env::temp_dir().join(format!("agogica-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["mx-ergo.toml", "default.toml", "a b.toml", "notes.txt"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let dir: &'static Path = dir.leak();
        // Revision 1 is what nix/drv/completion.zsh asks for.
        let offered = |word: &str| -> Vec<String> {
            let args = ["--bpaf-complete-rev=1", "show", word];
            let reply = options(dir)
                .run_inner(&args[..])
                .unwrap_err()
                .unwrap_stdout();
            reply
                .lines()
                .filter_map(|l| l.split('\t').next())
                .filter(|v| !v.is_empty())
                .map(String::from)
                .collect()
        };
        let (all, partial) = (offered(""), offered("mx"));
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(all, ["default", "mx-ergo"]);
        assert_eq!(partial, ["mx-ergo"]);
    }
}
