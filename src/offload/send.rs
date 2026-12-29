//! `loadgate offload send`: put by the meter in front of one check command.
//! It runs the command on a free host through the configured offload
//! command, and here when no host is free or the pool fails.

use super::{free_host, remote_words, secret, tree_top};
use crate::config::{Config, Offload};
use crate::meter;
use crate::seed::Rules;
use crate::signature;
use crate::slices::{builds, reserve::quote};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// `send --note FILE -- COMMAND [ARGS...]`. Internal: the meter writes it.
pub fn command(args: &[String]) -> u8 {
    let (note, argv) = match args {
        [flag, note, dashes, argv @ ..] if flag == "--note" && dashes == "--" && !argv.is_empty() => (note, argv),
        _ => {
            eprintln!("loadgate offload send: expected --note FILE -- COMMAND [ARGS...]");
            return 2;
        }
    };
    let config = Config::load().ok();
    let dir = std::env::current_dir().unwrap_or_default();
    let sent = match &config {
        Some(config) => send(argv, &dir, &config.offload, Path::new(note)),
        None => Err("the configuration cannot be read".to_string()),
    };
    match sent {
        Ok(code) => code,
        Err(reason) => {
            write_note(Path::new(note), &Err(reason));
            run_here(argv, &dir, config.as_ref())
        }
    }
}

/// What became of one command: the host it ran on, or why it ran here.
pub type Outcome = Result<String, String>;

fn write_note(note: &Path, outcome: &Outcome) {
    let _ = std::fs::write(note, serde_json::to_string(outcome).unwrap_or_default());
}

pub fn read_note(note: &Path) -> Option<Outcome> {
    let text = std::fs::read_to_string(note).ok()?;
    let _ = std::fs::remove_file(note);
    serde_json::from_str(&text).ok()
}

/// The words for the other host, after the repository's own prefix. The run
/// starts in the same directory of the tree, so a prefix that is a path
/// from the top is written from there.
fn words_with_prefix(argv: &[String], dir: &Path, top: &Path, settings: &Offload) -> Vec<String> {
    let mut words = Rules::load(Some(top)).offload_prefix;
    if let Some(program) = words.first_mut().filter(|program| program.contains('/')) {
        let depth = dir.strip_prefix(top).map_or(0, |below| below.components().count());
        *program = format!("{}{program}", "../".repeat(depth));
    }
    words.extend(remote_words(argv, settings));
    words
}

/// Run the command on a free host. Err: it did not run there to its end, and
/// should run here.
fn send(argv: &[String], dir: &Path, settings: &Offload, note: &Path) -> Result<u8, String> {
    let top = tree_top(dir).ok_or("not in a working tree")?;
    // Looked at when the command was judged, but its earlier parts may have
    // written files since.
    match secret(top, &settings.secret_files) {
        Ok(None) => {}
        _ => return Err("an untracked file may hold a secret".to_string()),
    }
    let host = free_host(settings, dir)?;
    let mut child = start(&settings.command.replace("{host}", &quote(&[host.clone()])), &words_with_prefix(argv, dir, top, settings))
        .map_err(|err| format!("the offload command did not start: {err}"))?;
    meter::forward_signals_to(child.id() as i32);
    // Written before the run ends: if this process is killed, the run must
    // still not count as one measured here.
    write_note(note, &Ok(host.clone()));
    eprintln!(
        "loadgate: running on {host}, not on this machine; its error output comes with its normal output. To run it here: LOADGATE=local {}",
        quote(argv)
    );
    let complained = relay_errors(&mut child, &settings.failure_prefix);
    let status = child.wait().map_err(|err| format!("cannot wait for the offload command: {err}"))?;
    let code = status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1);
    if complained && settings.failure_codes.contains(&code) && !meter::signalled() {
        eprintln!("loadgate: {host} could not run it (exit {code}); running it here from the start.");
        return Err(format!("the pool failed: exit {code}"));
    }
    Ok(code.clamp(0, 255) as u8)
}

/// Start the offload command with the words after it. It is ended when this
/// process dies, however that happens, so that no run is left on the host.
fn start(offload: &str, words: &[String]) -> std::io::Result<Child> {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!("exec {offload} \"$@\"")).arg("sh").args(words);
    command.stdin(Stdio::null()).stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe and touches only the new process.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    command.spawn()
}

/// Pass the offload command's error output on. True when a line starts with
/// `prefix`: the pool speaking, not the command.
fn relay_errors(child: &mut Child, prefix: &str) -> bool {
    let Some(pipe) = child.stderr.take() else { return false };
    let mut lines = BufReader::new(pipe);
    let mut complained = false;
    let mut line = Vec::new();
    while matches!(lines.read_until(b'\n', &mut line), Ok(read) if read > 0) {
        complained |= line.starts_with(prefix.as_bytes());
        let _ = std::io::stderr().write_all(&line);
        line.clear();
    }
    complained
}

/// Run the command here, as it would have been without offloading: a build
/// waits for memory and goes into the builds slice.
fn run_here(argv: &[String], dir: &Path, config: Option<&Config>) -> u8 {
    let text = quote(argv);
    let root: Option<PathBuf> = signature::repository_root(dir);
    if let Some(build) = config.and_then(|config| builds::prepare(&text, config, root.as_deref())) {
        if let Err(code) = build.wait_for_memory(&text) {
            return code;
        }
        let program: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
        match build.spawn(&program, &[]) {
            Ok(mut scoped) => {
                meter::forward_signals_to(scoped.child.id() as i32);
                let code = scoped.child.wait().ok().map_or(1, |status| {
                    status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1)
                });
                build.report_end(&scoped.watch.finish(code), &text);
                return code.clamp(0, 255) as u8;
            }
            Err(reason) => eprintln!("loadgate: running this build outside the builds slice: {reason}"),
        }
    }
    let err = Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("loadgate: cannot run {}: {err}", argv[0]);
    if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
}
