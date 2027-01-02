//! Heavy check commands (tests, lints, format checks) belong on a server.
//! They are refused here with the command that runs them there, unless they
//! have a reason from the settings to run on this machine; each is written
//! to `offload.log`. See docs/design.md section "Offload".
//!
//! Which files mark a repository as set up, which commands count and how a
//! server is reached all come from the `[offload]` table; nothing about a
//! particular pool is known here.
//!
//! This file is the meter's side: it puts loadgate where it sees each
//! program of an agent's command (`run`).

use crate::config::{Config, HERE_VARIABLE};
use crate::meter::Observation;
use crate::seed::Rules;
use crate::signature;
use crate::slices::reserve::quote;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

mod costs;
mod here;
mod judge;
pub mod log;
mod run;
mod stand_in;

pub use run::as_stand_in;

/// `loadgate offload ...`
pub fn command(args: &[String]) -> u8 {
    match args.first().map(String::as_str) {
        // Its words are taken as they were given, text or not.
        Some("run") => run::command(std::env::args_os().skip(3).collect::<Vec<OsString>>()),
        Some("wait-for-game") => here::wait_command(args.get(1)),
        _ => log::command(args),
    }
}

/// The meter's observer: the command with the stand-ins in its PATH, and
/// with loadgate in front of each listed program that is called by its path.
pub fn observe(command: &str, cwd: Option<PathBuf>) -> Observation {
    let instead = Config::load()
        .ok()
        .filter(|config| config.offload.record || config.agent_memory.is_some())
        .and_then(|config| watched_text(command, &cwd.unwrap_or_default(), &config));
    let watched = instead.is_some();
    Observation {
        instead,
        ended: Box::new(move |_| {
            let mark = run::refused_mark(&std::process::id().to_string()).filter(|_| watched);
            // Part of it did not run: its cost says nothing.
            !mark.is_some_and(|mark| std::fs::remove_file(mark).is_ok())
        }),
    }
}

/// The name in the first `LOADGATE_HERE=NAME` of a command's text.
fn named_reason(command: &str) -> Option<&str> {
    let (_, rest) = command.split_once(HERE_VARIABLE)?;
    rest.strip_prefix('=')?.split(|c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c))).next()
}

fn watched_text(command: &str, cwd: &Path, config: &Config) -> Option<String> {
    // After an update the running program's file can be gone.
    let program = std::env::current_exe().ok().filter(|program| program.is_file())?;
    let settings = &config.offload;
    let mut text: Vec<char> = command.chars().collect();
    let options = signature::Options { root: signature::repository_root(cwd), ..Default::default() };
    let rules = Rules::load(judge::tree_top(cwd));
    let front = format!("{} ", quote(&[program.to_string_lossy().into_owned(), "offload".into(), "run".into(), "--".into()]));
    let mut in_front = false;
    // A virtual environment puts its programs before the stand-ins.
    let moved = command.contains("/activate") || command.contains("PATH=");
    // From the last to the first, so the earlier places stay right.
    for call in signature::calls(command, &options).iter().rev() {
        // A program called by its name is left to the stand-ins: only the
        // shell knows whether the name is a function. One under `flock` is
        // looked at together with its lock. An interpreter running a listed
        // module gets no stand-in: a build tool that follows a link named
        // `python3` to its end would take loadgate for the interpreter.
        let interpreter = call.program.starts_with("python") && !settings.stand_ins.contains(&call.program);
        if (call.program.contains('/') || interpreter || moved) && !call.locked && judge::is_listed(&call.signature, None, settings, &rules) {
            text.splice(call.at..call.at, front.chars());
            in_front = true;
        }
    }
    let stand_ins = stand_in::prepare(&settings.stand_ins, &program);
    if stand_ins.is_none() && !in_front {
        return None;
    }
    let path = stand_ins.map(|dir| {
        let shells = stand_in::keep_first(&dir).unwrap_or_default();
        format!("PATH={}:\"$PATH\" {shells}", quote(&[dir.to_string_lossy().into_owned()]))
    });
    let waits = named_reason(command)
        .filter(|name| settings.refuse && settings.reasons.iter().any(|reason| reason.waits_for_game && reason.name == *name))
        .map(|name| format!("{} || exit {}; ", quote(&[program.to_string_lossy().into_owned(), "offload".into(), "wait-for-game".into(), name.into()]), crate::slices::builds::REFUSED));
    Some(format!(
        "export {}LOADGATE_METER={}; {}{}",
        path.unwrap_or_default(),
        std::process::id(),
        waits.unwrap_or_default(),
        text.into_iter().collect::<String>()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loadgate_goes_in_front_of_listed_programs_called_by_path() {
        let config = Config::defaults(16);
        let front = |command: &str| {
            let text = watched_text(command, Path::new("/nowhere"), &config)?;
            let program = std::env::current_exe().unwrap().to_string_lossy().into_owned();
            Some(text.split_once("; ").unwrap().1.replace(&program, "LG"))
        };
        assert_eq!(
            front("cd é && A=1 .venv/bin/pytest -q 2>&1 | tail; ~/.cargo/bin/cargo test").as_deref(),
            Some("cd é && A=1 LG offload run -- .venv/bin/pytest -q 2>&1 | tail; LG offload run -- ~/.cargo/bin/cargo test")
        );
        assert_eq!(
            front("cd app && .venv/bin/python -m unittest discover -p 'test_*.py' && python3 -m unittest a.b").as_deref(),
            Some("cd app && LG offload run -- .venv/bin/python -m unittest discover -p 'test_*.py' && LG offload run -- python3 -m unittest a.b")
        );
        assert_eq!(front(". .venv/bin/activate && pytest -q").as_deref(), Some(". .venv/bin/activate && LG offload run -- pytest -q"));
        for untouched in ["python3 x.py", ".venv/bin/python -c 'import unittest'", "python3 -m http.server", "cargo test", "flock /l .venv/bin/pytest", ".venv/bin/ruby x", "ls .venv/bin/pytest"] {
            assert_eq!(front(untouched), None, "{untouched}");
        }
        assert_eq!(named_reason("cd x && LOADGATE_HERE=display ./shoot"), Some("display"));
        assert_eq!(named_reason("LOADGATE_HERE='$X' ./shoot"), Some(""));
    }
}
