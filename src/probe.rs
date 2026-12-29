//! Run one check command named in the configuration, with a time limit.
//! loadgate knows nothing about what a check looks at (a desktop's idle
//! time, a pool's free hosts): it reads the output and the exit status.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(10);

/// More output than this is cut off; a check answers in a few words.
const MAX_OUTPUT: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// Exit status; None when a signal ended the command.
    pub code: Option<i32>,
    pub stdout: String,
}

/// Run `command` with `/bin/sh -c` in `dir` (None: where this process is), without input and with its error output
/// dropped. Err says why there is no answer: it could not start, or it was
/// still running after `limit` and was killed with everything it started.
pub fn run(command: &str, dir: Option<&Path>, limit: Duration) -> Result<Answer, String> {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(dir.unwrap_or(Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|err| format!("cannot run /bin/sh: {err}"))?;
    let group = child.id() as i32;
    let pipe = child.stdout.take();
    // Read on another thread, so a command that fills the pipe can end and
    // one that never closes it cannot hold the caller.
    let (send, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.by_ref().take(MAX_OUTPUT).read_to_end(&mut bytes);
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        }
        let _ = send.send(bytes);
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(POLL),
            Ok(None) => break Err(format!("no answer within {} s", limit.as_secs_f64())),
            Err(err) => break Err(err.to_string()),
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(reason) => {
            // SAFETY: kill on the process group this function made; the
            // child is not reaped yet, so the number still belongs to it.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            let _ = child.wait();
            return Err(reason);
        }
    };
    let left = limit.saturating_sub(started.elapsed()).max(POLL);
    let bytes = output.recv_timeout(left).map_err(|_| "its output never ended".to_string())?;
    Ok(Answer { code: status.code(), stdout: String::from_utf8_lossy(&bytes).into_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn output_and_exit_status_come_back() {
        let answer = run("echo t 42; echo hidden >&2; exit 3", None, LONG).unwrap();
        assert_eq!(answer, Answer { code: Some(3), stdout: "t 42\n".into() });
        assert_eq!(run("kill -9 $$", None, LONG).unwrap().code, None);
    }

    #[test]
    fn a_hung_command_is_killed_with_its_children() {
        let started = Instant::now();
        let error = run("sleep 30 & sleep 30", None, Duration::from_millis(200)).unwrap_err();
        assert!(error.contains("no answer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn much_output_does_not_block_the_command() {
        let answer = run("head -c 1000000 /dev/zero", None, LONG).unwrap();
        assert_eq!(answer.code, Some(0));
        assert_eq!(answer.stdout.len() as u64, MAX_OUTPUT);
    }
}
