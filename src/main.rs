//! loadgate: keep heavy agent commands off a busy workstation.
//! The contract is docs/design.md.

mod backstop;
mod capped;
mod config;
mod gate;
mod hook;
mod install;
mod ledger;
mod meter;
mod offload;
mod probe;
mod seed;
mod signature;
mod slices;

use std::process::ExitCode;

const HELP: &str = "\
loadgate: keep heavy agent commands off a busy workstation

Usage: loadgate <command>

Commands:
  hook pre [--harness NAME] [--meter] [--record-only]
                        Before-command hook (reads JSON on stdin). NAME is
                        claude (default), codex, gemini, antigravity or
                        opencode; --meter rewrites the command to run
                        under `loadgate metered`; --record-only never
                        denies
  hook post             After-command hook (reads JSON on stdin)
  metered [--session ID] COMMAND
                        Run COMMAND and record its CPU use
  ledger                Print measured command costs and their classes
  ledger forget SIGNATURE
                        Remove a signature from the ledger
  ledger report [--since 24h] [--by signature|project|session] [--json]
                        CPU used per group over a time window, from runs.log
  shell INVOCATION      Meter one shell invocation (for CLAUDE_CODE_SHELL_PREFIX;
                        also runs when started under the name loadgate-shell)
  capped [--cores N] -- CMD
                        Run CMD locally at low priority on a few cores
  reserve --cores N [--minutes M] [--json] -- CMD
                        Run CMD with exactly N cores of the shared agent-slice
                        limit for up to M minutes (timed runs, benchmarks)
  offload [report|replay] [--since 24h] [--json]
                        List the heavy check commands that belong on a server
                        ([offload] table): as logged while they ran or were
                        refused, or worked out again from runs.log
  install               Print the hook settings to add to Claude Code
  install-backstop [--cpu-weight N] [--allowed-cpus LIST] [--force]
                        Write the agents.slice unit and print the session wrapper
  slices [status|apply|watch|install]
                        Keep the low CPU weight, and a shared core limit, on
                        agent slices of any name ([agent_slices] patterns)

Options:
  -h, --help            Show this help
  -V, --version         Show the version

Configuration: ~/.config/loadgate/config.toml (a missing file means defaults)
";

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    Shell,
    Metered,
    HookPre,
    HookPost,
    Ledger,
    Capped,
    Reserve,
    Offload,
    Install,
    InstallBackstop,
    Slices,
    ScopeStarted,
}

fn parse(args: &[String]) -> Result<Command, String> {
    let first = match args.first() {
        Some(first) => first.as_str(),
        None => return Err("no command given".to_string()),
    };
    match first {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "hook" => match args.get(1).map(String::as_str) {
            Some("pre") => Ok(Command::HookPre),
            Some("post") => Ok(Command::HookPost),
            Some(other) => Err(format!("unknown hook '{other}' (expected 'pre' or 'post')")),
            None => Err("'hook' needs 'pre' or 'post'".to_string()),
        },
        "ledger" => Ok(Command::Ledger),
        "shell" => Ok(Command::Shell),
        "metered" => Ok(Command::Metered),
        "capped" => Ok(Command::Capped),
        "reserve" => Ok(Command::Reserve),
        "offload" => Ok(Command::Offload),
        "install" => Ok(Command::Install),
        "install-backstop" => Ok(Command::InstallBackstop),
        "slices" => Ok(Command::Slices),
        // Internal: started by the meter inside a build's scope.
        "scope-started" => Ok(Command::ScopeStarted),
        other => Err(format!("unknown command '{other}'")),
    }
}

/// True when the binary was started through a link named `loadgate-shell`,
/// which is how CLAUDE_CODE_SHELL_PREFIX names it: that setting holds the
/// path of one executable.
fn started_as_shell_wrapper() -> bool {
    std::env::args_os()
        .next()
        .and_then(|name| std::path::Path::new(&name).file_name().map(|name| name == "loadgate-shell"))
        .unwrap_or(false)
}

/// The name the binary was started under when that is not one of its own:
/// a stand-in for another program (see `offload`).
fn other_name() -> Option<std::ffi::OsString> {
    let name = std::env::args_os().next()?;
    let base = std::path::Path::new(&name).file_name()?.to_string_lossy().into_owned();
    (!base.starts_with("loadgate")).then_some(name)
}

/// The single invocation argument, kept as given even if it is not UTF-8.
fn shell_wrapper(arguments: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let invocation: Vec<String> = arguments.map(|argument| argument.to_string_lossy().into_owned()).collect();
    match invocation.as_slice() {
        [single] => ExitCode::from(meter::shell(single, offload::observe)),
        _ => {
            eprintln!("loadgate shell: expected exactly one argument, the shell invocation");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    if started_as_shell_wrapper() {
        return shell_wrapper(std::env::args_os().skip(1));
    }
    if let Some(name) = other_name() {
        let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        return ExitCode::from(offload::as_stand_in(&name, &arguments));
    }
    let args: Vec<String> = std::env::args_os().skip(1).map(|word| word.to_string_lossy().into_owned()).collect();
    match parse(&args) {
        Ok(Command::Help) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            println!("loadgate {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Command::Shell) => shell_wrapper(std::env::args_os().skip(2)),
        Ok(Command::Metered) => ExitCode::from(meter::metered(&args[1..], offload::observe)),
        // The hooks fail open and stay silent: they print nothing and exit
        // 0 whatever happens, so a registered hook can never block work.
        Ok(Command::HookPre) => {
            let (harness, meter, record_only) = hook::options(&args[2..]);
            hook::pre(harness, meter, record_only);
            ExitCode::SUCCESS
        }
        Ok(Command::HookPost) => {
            hook::post();
            ExitCode::SUCCESS
        }
        Ok(Command::Ledger) => ExitCode::from(ledger::command(&args[1..])),
        Ok(Command::Capped) => match capped::run(&args[1..]) {
            Ok(code) => ExitCode::from(code),
            Err(err) => {
                eprintln!("loadgate capped: {err}");
                match err {
                    capped::Error::Usage(_) => ExitCode::from(2),
                    // 126: the command could not be started, as a shell reports it.
                    _ => ExitCode::from(126),
                }
            }
        },
        Ok(Command::Reserve) => ExitCode::from(slices::reserve::command(&args[1..])),
        Ok(Command::Offload) => ExitCode::from(offload::command(&args[1..])),
        Ok(Command::Install) => ExitCode::from(install::command(&args[1..])),
        Ok(Command::Slices) => ExitCode::from(slices::command(&args[1..])),
        Ok(Command::ScopeStarted) => ExitCode::from(slices::builds::scope_started(&args[1..])),
        Ok(Command::InstallBackstop) => match backstop::run(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("loadgate install-backstop: {err}");
                match err {
                    backstop::Error::Usage(_) => ExitCode::from(2),
                    _ => ExitCode::from(1),
                }
            }
        },
        Err(message) => {
            eprintln!("loadgate: {message}\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn every_subcommand_parses() {
        assert_eq!(parse(&args(&["hook", "pre"])), Ok(Command::HookPre));
        assert_eq!(parse(&args(&["hook", "post"])), Ok(Command::HookPost));
        assert_eq!(parse(&args(&["ledger"])), Ok(Command::Ledger));
        assert_eq!(parse(&args(&["shell", "true"])), Ok(Command::Shell));
        assert_eq!(parse(&args(&["capped", "--", "true"])), Ok(Command::Capped));
        assert_eq!(parse(&args(&["reserve", "--cores", "2", "--", "true"])), Ok(Command::Reserve));
        assert_eq!(parse(&args(&["install"])), Ok(Command::Install));
        assert_eq!(parse(&args(&["install-backstop"])), Ok(Command::InstallBackstop));
        assert_eq!(parse(&args(&["slices", "watch"])), Ok(Command::Slices));
    }

    #[test]
    fn help_and_version_flags_parse() {
        assert_eq!(parse(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["-h"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["--version"])), Ok(Command::Version));
    }

    #[test]
    fn bad_input_is_an_error() {
        assert!(parse(&args(&[])).is_err());
        assert!(parse(&args(&["hook"])).is_err());
        assert!(parse(&args(&["hook", "sideways"])).is_err());
        assert!(parse(&args(&["frobnicate"])).is_err());
    }

    #[test]
    fn help_lists_every_subcommand() {
        for name in ["hook pre", "hook post", "ledger", "capped", "reserve", "offload", "install", "install-backstop", "slices"] {
            assert!(HELP.contains(name), "help is missing '{name}'");
        }
    }
}
