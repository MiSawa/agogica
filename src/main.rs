mod accel;
mod config;
mod curve;
mod daemon;
mod show;

use bpaf::{OptionParser, Parser, construct, long, positional, pure};
use show::Format;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Clone, PartialEq)]
enum Command {
    List,
    Show {
        name: String,
        format: Option<Format>,
        changed: bool,
    },
    Curve {
        name: String,
        speeds: Vec<f64>,
    },
    Try {
        name: String,
        assignments: Vec<String>,
    },
    Reset {
        name: String,
        keys: Vec<String>,
    },
    Check {
        file: PathBuf,
    },
    Completions,
    Daemon {
        name: String,
        node: String,
    },
}

type Candidates = Vec<(String, Option<String>)>;

/// The names that have a settings file, sorted.
fn device_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let file = entry.ok()?.file_name();
            let name = file.to_str()?.strip_suffix(".toml")?;
            config::valid_name(name).then(|| name.to_string())
        })
        .collect();
    names.sort();
    names
}

fn candidates(all: impl IntoIterator<Item = String>, prefix: &str) -> Candidates {
    let fitting = all.into_iter().filter(|c| c.starts_with(prefix));
    fitting.map(|c| (c, None)).collect()
}

/// Each settings key as `try` and `reset` take it, with `end` after it.
fn key_candidates(prefix: &str, end: &str) -> Candidates {
    let keys = config::KEYS.iter().map(|key| format!("pointer.{key}{end}"));
    candidates(keys, prefix)
}

fn device(dir: &'static Path) -> impl Parser<String> {
    positional::<String>("NAME")
        .help("device name")
        .complete(move |prefix| candidates(device_names(dir), prefix))
        .parse(|name| {
            if config::valid_name(&name) {
                Ok(name)
            } else {
                Err(format!("invalid device name {name:?}"))
            }
        })
}

fn options(dir: &'static Path) -> OptionParser<Command> {
    let list = pure(Command::List)
        .to_options()
        .descr("the devices that have settings, and which have temporary changes")
        .command("list");

    let format = long("format")
        .help("as a settings file (toml) or as a NixOS option (nix), in place of the table")
        .argument::<String>("FORMAT")
        .complete(|prefix| candidates(["toml".to_string(), "nix".to_string()], prefix))
        .parse(|format| match format.as_str() {
            "toml" => Ok(Format::Toml),
            "nix" => Ok(Format::Nix),
            _ => Err(format!("unknown format {format:?} (toml or nix)")),
        })
        .optional();
    let changed = long("changed")
        .help("only the keys that differ from the configured settings")
        .switch();
    let name = device(dir);
    let show = construct!(Command::Show {
        format,
        changed,
        name
    })
    .to_options()
    .descr("the settings in force, with the temporary changes marked")
    .command("show");

    let name = device(dir);
    let speeds = positional::<f64>("SPEED")
        .help("input speeds in counts/ms, in place of the usual spread")
        .guard(|v| *v > 0.0 && v.is_finite(), "must be a positive number")
        .many();
    let curve = construct!(Command::Curve { name, speeds })
        .to_options()
        .descr("the output speed and multiplier at some input speeds")
        .command("curve");

    let name = device(dir);
    let assignments = positional::<String>("pointer.KEY=VALUE")
        .complete(|prefix| key_candidates(prefix, "="))
        .some("expected pointer.key=value");
    let try_ = construct!(Command::Try { name, assignments })
        .to_options()
        .descr("change settings until `reset` or reboot")
        .command("try");

    let name = device(dir);
    let keys = positional::<String>("pointer.KEY")
        .help("only these keys, and all without any")
        .complete(|prefix| key_candidates(prefix, ""))
        .many();
    let reset = construct!(Command::Reset { name, keys })
        .to_options()
        .descr("drop temporary changes, back to the configured settings")
        .command("reset");

    let file = positional::<PathBuf>("FILE");
    let check = construct!(Command::Check { file })
        .to_options()
        .descr("validate a settings file")
        .command("check");

    let completions = positional::<String>("SHELL")
        .help("zsh")
        .complete(|prefix| candidates(["zsh".to_string()], prefix))
        .guard(|shell| shell == "zsh", "only zsh is supported")
        .map(|_| Command::Completions)
        .to_options()
        .descr("print the completion for a shell")
        .command("completions");

    let name = device(dir);
    let node = positional::<String>("DEVNODE");
    let daemon = construct!(Command::Daemon { name, node })
        .to_options()
        .descr("serve one device (started by udev)")
        .command("daemon");

    construct!([list, show, curve, try_, reset, check, completions, daemon])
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

/// The settings in force, with a warning when temporary changes are passed over.
fn resolve(name: &str) -> Result<config::Resolved, String> {
    let resolved = config::resolve(name)?;
    if let Some(why) = &resolved.ignored {
        eprintln!(
            "agogica: the temporary changes are invalid and not in force, and `agogica reset {name}` removes them: {why}"
        );
    }
    Ok(resolved)
}

/// The zsh completion, which calls this binary by its path as nix/drv/agogica.nix has
/// it call the installed one.
fn completion(exe: &Path) -> Result<String, String> {
    let exe = exe.to_str().ok_or("the path of agogica is not UTF-8")?;
    Ok(include_str!("completion.zsh").replace("@agogica@", &exe.replace('\'', r"'\''")))
}

fn real_main(command: Command) -> Result<(), String> {
    match command {
        Command::List => {
            let names = device_names(Path::new(config::BASE_DIR));
            let line = |name: &String| match config::resolve(name) {
                Ok(r) if r.source() == config::Source::Override => format!("{name}\tchanged\n"),
                _ => format!("{name}\n"),
            };
            print(&names.iter().map(line).collect::<String>())
        }
        Command::Show {
            name,
            format,
            changed,
        } => print(&show::show(&name, &resolve(&name)?, format, changed)),
        Command::Curve { name, speeds } => {
            print(&show::curve(&resolve(&name)?.settings.pointer, &speeds))
        }
        Command::Try { name, assignments } => {
            let current = resolve(&name)?;
            let next = config::assign(&current, &assignments)?;
            config::write_override(&name, &next.changes)?;
            print(&show::changes(
                &current.settings.pointer,
                &next.settings.pointer,
            ))
        }
        Command::Reset { name, keys } if keys.is_empty() => config::remove_override(&name),
        Command::Reset { name, keys } => {
            let next = config::unassign(&resolve(&name)?, &keys)?;
            config::write_override(&name, &next.changes)
        }
        Command::Check { file } => config::read_settings(&file).map(drop),
        Command::Completions => {
            let exe = std::env::current_exe().map_err(|e| format!("the path of agogica: {e}"))?;
            print(&completion(&exe)?)
        }
        Command::Daemon { name, node } => daemon::run(&name, &node),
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

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn each_subcommand_takes_its_arguments() {
        let name = || "mx-ergo".to_string();
        let show = |format, changed| Command::Show {
            name: name(),
            format,
            changed,
        };
        let reset = |keys: &[&str]| Command::Reset {
            name: name(),
            keys: strings(keys),
        };
        let curve = |speeds: &[f64]| Command::Curve {
            name: name(),
            speeds: speeds.to_vec(),
        };
        for (args, command) in [
            (&["list"][..], Command::List),
            (&["show", "mx-ergo"], show(None, false)),
            (
                &["show", "mx-ergo", "--format", "toml"],
                show(Some(Format::Toml), false),
            ),
            (
                &["show", "--changed", "--format=nix", "mx-ergo"],
                show(Some(Format::Nix), true),
            ),
            (&["curve", "mx-ergo"], curve(&[])),
            (&["curve", "mx-ergo", "0.5", "30"], curve(&[0.5, 30.0])),
            (
                &["try", "mx-ergo", "pointer.sens=1", "pointer.angle_x=-10"],
                Command::Try {
                    name: name(),
                    assignments: strings(&["pointer.sens=1", "pointer.angle_x=-10"]),
                },
            ),
            (&["reset", "mx-ergo"], reset(&[])),
            (
                &["reset", "mx-ergo", "pointer.sens", "pointer.cap"],
                reset(&["pointer.sens", "pointer.cap"]),
            ),
            (
                &["check", "a/b.toml"],
                Command::Check {
                    file: "a/b.toml".into(),
                },
            ),
            (&["completions", "zsh"], Command::Completions),
            (
                &["daemon", "mx-ergo", "/dev/input/event3"],
                Command::Daemon {
                    name: name(),
                    node: "/dev/input/event3".into(),
                },
            ),
        ] {
            assert_eq!(parse(args).unwrap(), command, "{args:?}");
        }
    }

    #[test]
    fn missing_extra_and_bad_arguments_are_errors() {
        for (bad, named) in [
            (&[][..], "COMMAND"),
            (&["run", "mx-ergo", "/dev/input/event3"], "run"),
            (&["list", "extra"], "extra"),
            (&["show"], "NAME"),
            (&["show", "mx-ergo", "extra"], "extra"),
            (&["show", "mx-ergo", "--format", "json"], "json"),
            (&["curve"], "NAME"),
            (&["curve", "mx-ergo", "fast"], "fast"),
            (&["curve", "mx-ergo", "0"], "positive"),
            (&["try", "mx-ergo"], "pointer.key=value"),
            (&["reset"], "NAME"),
            (&["check"], "FILE"),
            (&["check", "a.toml", "extra"], "extra"),
            (&["completions"], "SHELL"),
            (&["completions", "fish"], "only zsh"),
            (&["daemon", "mx-ergo"], "DEVNODE"),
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
    fn help_lists_the_commands_with_the_daemon_last() {
        let help = parse(&["--help"]).unwrap_err().unwrap_stdout();
        let commands = [
            "list",
            "show",
            "curve",
            "try",
            "reset",
            "check",
            "completions",
            "daemon",
        ];
        let places = commands.map(|c| help.find(&format!("\n    {c} ")).expect(c));
        assert!(places.is_sorted(), "{help}");
        for command in commands {
            assert!(
                matches!(parse(&[command, "--help"]), Err(ParseFailure::Stdout(..))),
                "{command}"
            );
        }
    }

    #[test]
    fn completion_offers_devices_and_settings_keys() {
        let dir = std::env::temp_dir().join(format!("agogica-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["mx-ergo.toml", "default.toml", "a b.toml", "notes.txt"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let dir: &'static Path = dir.leak();
        // Revision 1 is what completion.zsh asks for.
        let offered = |words: &[&str]| -> Vec<String> {
            let args = [&["--bpaf-complete-rev=1"], words].concat();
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
        let all_keys = config::KEYS.map(|key| format!("pointer.{key}"));
        let replies = [
            offered(&["show", ""]),
            offered(&["curve", "mx"]),
            offered(&["try", "mx-ergo", "pointer.a"]),
            offered(&["try", "mx-ergo", "pointer.sens=1", "pointer.c"]),
            offered(&["reset", "mx-ergo", "pointer.sens_"]),
            offered(&["reset", "mx-ergo", "pointer.cap", ""]),
            offered(&["show", "mx-ergo", "--format", ""]),
            offered(&["completions", ""]),
        ];
        std::fs::remove_dir_all(dir).unwrap();
        let expected: [&[&str]; 8] = [
            &["--format", "--changed", "default", "mx-ergo"],
            &["mx-ergo"],
            &["pointer.angle_x=", "pointer.angle_y=", "pointer.accel="],
            &["pointer.cap="],
            &["pointer.sens_x", "pointer.sens_y"],
            &all_keys.each_ref().map(String::as_str),
            &["toml", "nix"],
            &["zsh"],
        ];
        assert_eq!(
            replies.each_ref().map(Vec::as_slice),
            expected.map(strings).each_ref().map(Vec::as_slice)
        );
    }

    #[test]
    fn the_completion_calls_the_binary_by_its_quoted_path() {
        let script = completion(Path::new("/home/it's me/bin/agogica")).unwrap();
        assert!(script.starts_with("#compdef agogica\n"));
        assert!(
            script.contains(r#""$('/home/it'\''s me/bin/agogica' --bpaf-complete-rev=1 "#),
            "{script}"
        );
        assert!(!script.contains("@agogica@"));
    }
}
