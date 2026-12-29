//! `loadgate capped [--cores N] -- CMD`: run a command locally at low
//! priority on a few cores. See docs/design.md section "The capped runner".
//!
//! loadgate replaces itself with `systemd-run --user --scope`, which in turn
//! replaces itself with the command. So the command keeps this process's
//! id, terminal and standard streams: output streams as it is written,
//! signals reach the command directly, and the exit status is the
//! command's own.
//!
//! With the builds slice switched on (`[builds]`), the command is heavy work
//! by definition, so it runs in that slice under the shared memory limit,
//! after the same free-memory check as a metered build. loadgate then stays
//! as the command's parent, passes signals on and reports when the memory
//! limit stopped it; see docs/design.md section "Builds slice".

use crate::config::Config;
use crate::slices::builds;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

const USAGE: &str = "\
Usage: loadgate capped [--cores N] -- CMD [ARG...]

  --cores N   CPU limit in cores, for example 2 or 1.5
              (default: capped_cores from the configuration, 4)

Runs CMD at nice 19 inside a transient systemd scope whose CPU quota is
N cores. Output, signals and the exit status are the command's own. With
[builds] configured, the scope is in the builds slice, under its memory
limit, and CMD may first wait for free memory or be refused (exit 75).
";

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// None: use the configured default.
    pub cores: Option<f64>,
    pub command: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Request),
    Help,
}

#[derive(Debug)]
pub enum Error {
    Usage(String),
    Config(String),
    Exec(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(message) => write!(f, "{message}\n\n{USAGE}"),
            Error::Config(message) => write!(f, "{message}"),
            Error::Exec(message) => write!(f, "{message}"),
        }
    }
}

fn parse_cores(text: &str) -> Result<f64, Error> {
    match text.parse::<f64>() {
        Ok(cores) if cores.is_finite() && cores >= 0.01 && cores <= 4096.0 => Ok(cores),
        _ => Err(Error::Usage(format!(
            "--cores must be a number of cores such as 2 or 1.5, not '{text}'"
        ))),
    }
}

pub fn parse_args(args: &[String]) -> Result<Parsed, Error> {
    let mut cores = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--" => {
                let command = args[index + 1..].to_vec();
                if command.is_empty() {
                    return Err(Error::Usage("no command given after '--'".to_string()));
                }
                return Ok(Parsed::Run(Request { cores, command }));
            }
            "-h" | "--help" => return Ok(Parsed::Help),
            "--cores" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| Error::Usage("--cores needs a value".to_string()))?;
                cores = Some(parse_cores(value)?);
                index += 2;
            }
            _ if arg.starts_with("--cores=") => {
                cores = Some(parse_cores(&arg["--cores=".len()..])?);
                index += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(Error::Usage(format!("unknown option '{arg}'")));
            }
            _ => {
                return Err(Error::Usage(format!(
                    "put '--' before the command: loadgate capped -- {arg} ..."
                )))
            }
        }
    }
    Err(Error::Usage("no command given; put it after '--'".to_string()))
}

/// systemd's CPUQuota value for a number of cores: 2 cores is `200%`.
fn quota(cores: f64) -> String {
    format!("{}%", (cores * 100.0).round().max(1.0) as u64)
}

/// The full `systemd-run` command line that runs `command` capped.
pub fn capped_command(cores: f64, command: &[String]) -> Vec<String> {
    let mut line: Vec<String> = [
        "systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        // Stay in the caller's slice, so a session in agents.slice keeps
        // that slice's limits as well.
        "--slice-inherit",
        "--property",
    ]
    .iter()
    .map(|word| word.to_string())
    .collect();
    line.push(format!("CPUQuota={}", quota(cores)));
    line.extend(["--", "nice", "-n", "19", "--"].iter().map(|word| word.to_string()));
    line.extend(command.iter().cloned());
    line
}

/// Runs the command; returns its exit status, or an error when it could
/// not be started.
pub fn run(args: &[String]) -> Result<u8, Error> {
    let request = match parse_args(args)? {
        Parsed::Help => {
            print!("{USAGE}");
            return Ok(0);
        }
        Parsed::Run(request) => request,
    };
    std::env::set_var(crate::config::STAY_VARIABLE, "it runs under loadgate capped");
    let config = Config::load();
    let cores = match (request.cores, &config) {
        (Some(cores), _) => cores,
        (None, Ok(config)) => config.capped_cores as f64,
        (None, Err(err)) => return Err(Error::Config(err.to_string())),
    };
    let build = config.ok().and_then(|config| builds::prepare_heavy(&config));
    if let Some(build) = build {
        if let Some(code) = run_in_builds_slice(&build, cores, &request.command)? {
            return Ok(code);
        }
    }
    let line = capped_command(cores, &request.command);
    let err = Command::new(&line[0]).args(&line[1..]).exec();
    Err(Error::Exec(format!("cannot start systemd-run: {err}")))
}

/// Run the command capped in the builds slice and wait for it. Ok(None):
/// the slice could not take it, so the caller runs it as before.
fn run_in_builds_slice(build: &builds::Build, cores: f64, command: &[String]) -> Result<Option<u8>, Error> {
    let text = crate::slices::reserve::quote(command);
    if let Err(code) = build.wait_for_memory(&text) {
        return Ok(Some(code));
    }
    let mut program: Vec<OsString> = ["nice", "-n", "19", "--"].iter().map(Into::into).collect();
    program.extend(command.iter().map(Into::into));
    let scoped = match build.spawn(&program, &[format!("CPUQuota={}", quota(cores))]) {
        Ok(scoped) => scoped,
        Err(reason) => {
            eprintln!("loadgate capped: running this command outside the builds slice: {reason}");
            return Ok(None);
        }
    };
    let mut child = scoped.child;
    crate::meter::forward_signals_to(child.id() as i32);
    let status = child.wait().map_err(|err| Error::Exec(format!("cannot wait for the command: {err}")))?;
    let code = status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1);
    build.report_end(&scoped.watch.finish(code), &text);
    Ok(Some(code.clamp(0, 255) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    fn request(words: &[&str]) -> Request {
        match parse_args(&args(words)).unwrap() {
            Parsed::Run(request) => request,
            Parsed::Help => panic!("unexpected help"),
        }
    }

    #[test]
    fn capped_command_after_separator_is_kept_verbatim() {
        let parsed = request(&["--", "sh", "-c", "exit 7"]);
        assert_eq!(parsed.cores, None);
        assert_eq!(parsed.command, args(&["sh", "-c", "exit 7"]));
    }

    #[test]
    fn capped_cores_parse_in_both_forms_and_as_decimals() {
        assert_eq!(request(&["--cores", "2", "--", "true"]).cores, Some(2.0));
        assert_eq!(request(&["--cores=1.5", "--", "true"]).cores, Some(1.5));
    }

    #[test]
    fn capped_options_after_separator_belong_to_the_command() {
        let parsed = request(&["--", "stress-ng", "--cores", "9", "--help"]);
        assert_eq!(parsed.cores, None);
        assert_eq!(parsed.command.len(), 4);
    }

    #[test]
    fn capped_bad_arguments_are_rejected() {
        for bad in [
            &[][..],
            &["--"],
            &["--cores", "2"],
            &["--cores"],
            &["--cores", "0", "--", "true"],
            &["--cores", "-1", "--", "true"],
            &["--cores", "many", "--", "true"],
            &["--cores", "nan", "--", "true"],
            &["--bogus", "--", "true"],
            &["dotnet", "test"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn capped_help_flag_is_recognised_only_before_the_separator() {
        assert_eq!(parse_args(&args(&["--help"])).unwrap(), Parsed::Help);
        assert!(matches!(parse_args(&args(&["--", "x", "--help"])).unwrap(), Parsed::Run(_)));
    }

    #[test]
    fn capped_quota_is_cores_times_one_hundred_percent() {
        assert_eq!(quota(4.0), "400%");
        assert_eq!(quota(1.5), "150%");
        assert_eq!(quota(0.01), "1%");
    }

    #[test]
    fn capped_command_line_caps_and_lowers_priority() {
        let line = capped_command(2.0, &args(&["stress-ng", "--cpu", "16"]));
        assert_eq!(
            line,
            args(&[
                "systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice-inherit",
                "--property", "CPUQuota=200%", "--", "nice", "-n", "19", "--", "stress-ng", "--cpu", "16",
            ])
        );
    }
}
