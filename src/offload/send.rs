//! Running one check command on another host through the configured offload
//! command, with this process standing in for it here.

use super::judge::secret;
use super::run::{sent_mark, start, Check};
use crate::config::STAY_VARIABLE;
use crate::meter;
use crate::slices::reserve::quote;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};

/// The words for the other host. The run starts in the same directory of
/// the tree, so a prefix that is a path from the top is written from there.
fn words(check: &Check, variables: &[(String, String)]) -> Vec<String> {
    let mut words = check.rules.travel.prefix.clone();
    if let Some(program) = words.first_mut().filter(|program| program.contains('/')) {
        let depth = check.dir.strip_prefix(&check.top).map_or(0, |below| below.components().count());
        *program = format!("{}{program}", "../".repeat(depth));
    }
    if !variables.is_empty() {
        words.push("env".to_string());
        words.extend(variables.iter().map(|(name, value)| format!("{name}={value}")));
    }
    words.extend(check.work().remote_words(&check.config.offload));
    words
}

/// Run the check on `host`. Err: it did not run there to its end, and should
/// run here.
pub fn send(check: &Check, host: &str, variables: &[(String, String)]) -> Result<u8, String> {
    let settings = &check.config.offload;
    // Judged a moment ago, but asking for a host takes a while.
    match secret(&check.top, &settings.secret_files) {
        Ok(None) => {}
        _ => return Err("an untracked file may hold a secret".to_string()),
    }
    let offload = settings.command.replace("{host}", &quote(&[host.to_string()]));
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!("exec {offload} \"$@\"")).arg("sh").args(words(check, variables));
    // What the offload command starts here is not looked at again.
    command.stdin(Stdio::null()).stderr(Stdio::piped()).env(STAY_VARIABLE, "off");
    // Said before the run starts, whose first output could come sooner.
    eprintln!(
        "loadgate: running on {host}, not on this machine; its error output comes with its normal output. To run it here: LOADGATE=local {}",
        quote(&check.whole)
    );
    let mut child = start(&mut command).map_err(|err| format!("the offload command did not start: {err}"))?;
    meter::forward_signals_to(child.id() as i32);
    // Written before the run ends: if this process is killed, the run must
    // still not count as one measured here.
    if let Some(mark) = sent_mark(&std::env::var("LOADGATE_METER").unwrap_or_default()) {
        let _ = std::fs::write(mark, "");
    }
    let complained = relay_errors(&mut child, &settings.failure_prefix);
    let status = child.wait().map_err(|err| format!("cannot wait for the offload command: {err}"))?;
    let code = status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1);
    if complained && settings.failure_codes.contains(&code) && !meter::signalled() {
        eprintln!("loadgate: {host} could not run it (exit {code}); running it here from the start.");
        return Err(format!("the pool failed: exit {code}"));
    }
    Ok(code.clamp(0, 255) as u8)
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
