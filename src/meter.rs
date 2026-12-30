//! The meter: `loadgate shell INVOCATION`, set as Claude Code's
//! `CLAUDE_CODE_SHELL_PREFIX`. See docs/design.md section "The meter".
//!
//! Claude Code starts the prefix with one argument for every Bash tool
//! call, hook command and stdio MCP server. Bash tool calls are run in the
//! user's shell and measured; everything else is handed to `/bin/sh`
//! untouched. Measuring must never change or lose the command: every
//! failure in the bookkeeping is swallowed.

use crate::config::Config;
use crate::ledger::{self, Record};
use crate::signature;
use crate::slices::builds;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// Every Bash tool invocation ends by saving the working directory:
/// `... && eval '<command>' < /dev/null && pwd -P >| /tmp/claude-1a2b-cwd`.
/// A command with a here-document comes without the ` < /dev/null`.
const EVAL_MARKER: &str = " && eval ";
const TAIL_MARKER: &str = " && pwd -P >| ";
const NO_STDIN: &str = " < /dev/null";
const TAIL_END: &str = "-cwd";

const MAX_RECORDED_COMMAND: usize = 2000;

/// The agent's command inside a Bash tool invocation; None when the text is
/// something else (a hook command, an MCP server command line).
pub fn tool_command(invocation: &str) -> Option<String> {
    unquote(&invocation[quoted_command(invocation)?])
}

/// The invocation with another command in the same place.
fn with_command(invocation: &str, command: &str) -> Option<String> {
    let place = quoted_command(invocation)?;
    let quoted = crate::slices::reserve::quote(&[command.to_string()]);
    Some(format!("{}{quoted}{}", &invocation[..place.start], &invocation[place.end..]))
}

/// Where the quoted command is in a Bash tool invocation.
fn quoted_command(invocation: &str) -> Option<std::ops::Range<usize>> {
    if !invocation.ends_with(TAIL_END) {
        return None;
    }
    let tail = invocation.rfind(TAIL_MARKER)?;
    let tail = invocation[..tail].strip_suffix(NO_STDIN).map_or(tail, str::len);
    // The first `eval` and the last tail: the command itself may contain
    // either marker, the text before it does not.
    let eval = invocation[..tail].find(EVAL_MARKER)?;
    Some(eval + EVAL_MARKER.len()..tail)
}

/// Undo shell quoting of one word: `'it'"'"'s'` gives `it's`.
fn unquote(word: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    inner => out.push(inner),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        escaped @ ('"' | '\\' | '$' | '`') => out.push(escaped),
                        '\n' => {}
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    },
                    inner => out.push(inner),
                }
            },
            '\\' => out.push(chars.next()?),
            // An unquoted space would mean more than one word: not the shape
            // Claude Code writes.
            ' ' | '\t' | '\n' => return None,
            other => out.push(other),
        }
    }
    Some(out)
}

/// CPU seconds (user, system) of waited-for children, and the largest
/// resident memory of any one of them in bytes.
pub fn children_usage() -> (f64, f64, u64) {
    // SAFETY: getrusage fills the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) != 0 {
            return (0.0, 0.0, 0);
        }
        usage
    };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    // Linux counts ru_maxrss in kilobytes, macOS in bytes.
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let max_rss = (usage.ru_maxrss.max(0) as u64).saturating_mul(unit);
    (seconds(usage.ru_utime), seconds(usage.ru_stime), max_rss)
}

static CHILD: AtomicI32 = AtomicI32::new(0);
static HUNG_UP: AtomicBool = AtomicBool::new(false);
static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// Pass a signal sent to the wrapper on to the command. A signal from the
/// terminal (Ctrl-C, or a hangup when the terminal goes away) already
/// reaches the whole foreground group, so only signals sent by a process
/// are forwarded.
extern "C" fn forward(signal: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    SIGNALLED.store(true, Ordering::Relaxed);
    if signal == libc::SIGHUP {
        HUNG_UP.store(true, Ordering::Relaxed);
    }
    let child = CHILD.load(Ordering::Relaxed);
    // SAFETY: the kernel passes a valid siginfo; kill is async-signal-safe.
    unsafe {
        if child > 0 && !info.is_null() && (*info).si_code <= 0 {
            libc::kill(child, signal);
        }
    }
}

/// Forward TERM, INT, HUP and QUIT to `child` from now on (see `forward`).
/// Used by `loadgate reserve` as well as the meter.
pub fn forward_signals_to(child: i32) {
    CHILD.store(child, Ordering::Relaxed);
    forward_signals();
}

/// Whether this process has had a SIGHUP since it started forwarding.
pub fn hung_up() -> bool {
    HUNG_UP.load(Ordering::Relaxed)
}

/// Whether this process has had any of the forwarded signals.
pub fn signalled() -> bool {
    SIGNALLED.load(Ordering::Relaxed)
}

fn forward_signals() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        // SAFETY: installs a handler that only calls kill.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = forward as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Replace this process with `/bin/sh -c INVOCATION`. Returns only if that
/// fails, with the exit code to use.
fn pass_through(invocation: &str) -> u8 {
    let err = Command::new("/bin/sh").arg("-c").arg(invocation).exec();
    eprintln!("loadgate shell: cannot run /bin/sh: {err}");
    127
}

/// What one command cost, for an observer.
#[derive(Debug, Clone, Copy)]
pub struct Cost {
    /// Start time, seconds since the epoch.
    pub t: f64,
    pub wall: f64,
    /// CPU seconds, user and system.
    pub cpu: f64,
    pub status: i32,
}

/// Told of every measured command before it starts, with its directory.
pub type Observer = fn(&str, Option<std::path::PathBuf>) -> Observation;

pub struct Observation {
    /// Run this text instead of the command.
    pub instead: Option<String>,
    /// Called when the command has ended. False: the cost is not what the
    /// command takes on this machine, so the ledger must not learn it.
    pub ended: Box<dyn FnOnce(Cost) -> bool>,
}

impl Observation {
    /// The command runs as it is.
    fn none() -> Observation {
        Observation { instead: None, ended: Box::new(|_| true) }
    }
}

/// Whether the shell understands `export NAME=VALUE; `, which an observer
/// may put in front of the command.
fn is_posix(shell: &std::ffi::OsStr) -> bool {
    let name = std::path::Path::new(shell).file_name().unwrap_or_default();
    ["sh", "bash", "zsh", "dash", "ksh"].iter().any(|known| name == *known)
}

struct Measured<'a> {
    command: &'a str,
    cwd: Option<std::path::PathBuf>,
    session: Option<String>,
    start: f64,
    wall: f64,
    user: f64,
    sys: f64,
    status: i32,
    max_rss: Option<u64>,
    memory_peak: Option<u64>,
    /// The cost is the command's own, for the ledger to learn.
    credit: bool,
}

fn record(measured: &Measured) -> Option<()> {
    let dir = ledger::state_dir()?;
    let root = measured.cwd.as_deref().and_then(signature::repository_root);
    let options = signature::Options {
        offload_command: Config::load().ok().and_then(|config| config.offload_command),
        extra_trivial: Vec::new(),
        root: root.clone(),
    };
    let analysis = signature::analyze(measured.command, &options);
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let record = Record {
        t: measured.start,
        session: measured.session.clone(),
        cwd: measured.cwd.as_deref().map(text),
        root: root.as_deref().map(text),
        cmd: measured.command.chars().take(MAX_RECORDED_COMMAND).collect(),
        target: analysis.credit_target().filter(|_| measured.credit).map(str::to_string),
        wall: measured.wall,
        user: measured.user,
        sys: measured.sys,
        status: measured.status,
        max_rss: measured.max_rss,
        memory_peak: measured.memory_peak,
    };
    ledger::append(&dir, &record).ok()
}

/// `loadgate shell INVOCATION`. Returns the exit code for this process.
pub fn shell(invocation: &str, observer: Observer) -> u8 {
    let command = match tool_command(invocation) {
        Some(command) => command,
        None => return pass_through(invocation),
    };
    let shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    measure(&shell, invocation, &command, session, observer)
}

const METERED_USAGE: &str = "\
Usage: loadgate metered [--session ID] [--shell PATH] COMMAND

Run COMMAND (one argument, shell text) and record its CPU use. The
before-tool hooks of Codex, Gemini CLI, Antigravity and OpenCode rewrite
commands into this form.

  --session ID   Session to record the run under
  --shell PATH   Shell that runs COMMAND with -c (default $SHELL, else /bin/sh)
";

/// `loadgate metered [--session ID] [--shell PATH] COMMAND`.
pub fn metered(args: &[String], observer: Observer) -> u8 {
    let mut session = None;
    let mut shell: Option<std::ffi::OsString> = None;
    let mut rest = args.iter();
    let mut command = None;
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--session" if command.is_none() => session = rest.next().cloned(),
            "--shell" if command.is_none() => shell = rest.next().map(Into::into),
            "-h" | "--help" if command.is_none() => {
                print!("{METERED_USAGE}");
                return 0;
            }
            _ if command.is_none() => command = Some(arg.clone()),
            _ => {
                eprintln!("loadgate metered: expected one COMMAND argument\n\n{METERED_USAGE}");
                return 2;
            }
        }
    }
    let command = match command {
        Some(command) => command,
        None => {
            eprintln!("loadgate metered: no command given\n\n{METERED_USAGE}");
            return 2;
        }
    };
    let shell = shell
        .or_else(|| std::env::var_os("SHELL").filter(|shell| !shell.is_empty()))
        .unwrap_or_else(|| "/bin/sh".into());
    measure(&shell, &command, &command, session, observer)
}

/// The builds-slice plan for `command`, run in the current directory's
/// repository, if any. Never panics or fails: a broken configuration or
/// host only means no plan.
fn build_plan(command: &str) -> Option<builds::Build> {
    std::panic::catch_unwind(|| {
        let root = std::env::current_dir().ok().as_deref().and_then(signature::repository_root);
        Config::load().ok().and_then(|config| builds::prepare(command, &config, root.as_deref()))
    })
        .ok()
        .flatten()
}

/// Start `SHELL -c script`, in the builds slice when `build` says so. When
/// the slice cannot take it, the command runs as before.
fn start(
    shell: &std::ffi::OsStr,
    script: &str,
    build: Option<&builds::Build>,
) -> std::io::Result<(std::process::Child, Option<Box<dyn builds::RunWatch>>)> {
    if let Some(build) = build {
        let program = [shell.to_os_string(), "-c".into(), script.into()];
        match build.spawn(None, &program, &[]) {
            Ok(scoped) => return Ok((scoped.child, Some(scoped.watch))),
            Err(reason) => eprintln!("loadgate: running this build outside the builds slice: {reason}"),
        }
    }
    Command::new(shell).arg("-c").arg(script).spawn().map(|child| (child, None))
}

/// Run `SHELL -c script`, record it as `command`, return the exit code. A
/// build may first wait for memory, or be refused with `builds::REFUSED`.
fn measure(
    shell: &std::ffi::OsStr,
    script: &str,
    command: &str,
    session: Option<String>,
    observer: Observer,
) -> u8 {
    let cwd = std::env::current_dir().ok();
    // Nothing in here may lose the command, not even a panic.
    let observation = std::panic::catch_unwind(|| if is_posix(shell) { observer(command, cwd.clone()) } else { Observation::none() })
        .unwrap_or_else(|_| Observation::none());
    let instead = observation.instead.as_deref().and_then(|text| {
        if script == command { Some(text.to_string()) } else { with_command(script, text) }
    });
    let script = instead.as_deref().unwrap_or(script);
    let build = build_plan(command);
    if let Some(build) = &build {
        if let Err(code) = build.wait_for_memory(command) {
            return code;
        }
    }
    let start_time = ledger::now();
    let clock = std::time::Instant::now();
    let (user_before, sys_before, _) = children_usage();

    let (mut child, watch) = match start(shell, script, build.as_ref()) {
        Ok(started) => started,
        Err(_) => return pass_through(script),
    };
    CHILD.store(child.id() as i32, Ordering::Relaxed);
    forward_signals();
    let status = child.wait();
    CHILD.store(0, Ordering::Relaxed);

    let wall = clock.elapsed().as_secs_f64();
    let (user_after, sys_after, max_rss) = children_usage();
    let code = match &status {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1),
        Err(_) => 1,
    };
    let ended = watch.map(|watch| watch.finish(code)).unwrap_or_default();
    if let Some(build) = &build {
        build.report_end(&ended, command);
    }
    let memory_peak = ended.peak;
    let mut measured = Measured {
        command,
        cwd,
        session,
        start: start_time,
        wall,
        user: user_after - user_before,
        sys: sys_after - sys_before,
        status: code,
        max_rss: Some(max_rss).filter(|&bytes| bytes > 0),
        memory_peak,
        credit: true,
    };
    let cost = Cost { t: start_time, wall, cpu: measured.user + measured.sys, status: code };
    let ended = std::panic::AssertUnwindSafe(|| (observation.ended)(cost));
    measured.credit = std::panic::catch_unwind(ended).unwrap_or(true);
    // Bookkeeping must not change the command's result, even if it panics.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| record(&measured)));
    code as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    // Copied from a Claude Code 2.1.325 session with zsh (spike lg-dr6.3).
    const PREAMBLE: &str = "source /home/u/.claude/shell-snapshots/snapshot-zsh-1794621324911-l6d5pb.sh 2>/dev/null || true && { \\builtin shopt -u extglob || \\builtin setopt NO_EXTENDED_GLOB NO_BARE_GLOB_QUAL NO_BRACE_CCL NO_MAGIC_EQUAL_SUBST; } >/dev/null 2>&1 || true && { \\builtin unalias -- 'which'; \\builtin unset -f -- 'which'; } >/dev/null 2>&1 || true";

    fn invocation(quoted: &str) -> String {
        format!("{PREAMBLE} && eval {quoted} < /dev/null && pwd -P >| /data/fast/state/tmp/claude-87ad-cwd")
    }

    #[test]
    fn meter_extracts_the_command_from_real_invocations() {
        assert_eq!(tool_command(&invocation("pwd")).as_deref(), Some("pwd"));
        assert_eq!(
            tool_command(&invocation("'cd /tmp && echo one'")).as_deref(),
            Some("cd /tmp && echo one")
        );
        assert_eq!(
            tool_command(&invocation("'sh -c \"exit 5\"'")).as_deref(),
            Some("sh -c \"exit 5\"")
        );
        assert_eq!(
            tool_command(&invocation(
                "'for i in 1 2; do timeout 1 sh -c \"while :; do :; done\" & done; wait; echo burned'"
            ))
            .as_deref(),
            Some("for i in 1 2; do timeout 1 sh -c \"while :; do :; done\" & done; wait; echo burned")
        );
    }

    #[test]
    fn meter_extracts_a_here_document_command_that_keeps_its_stdin() {
        let heredoc = format!(
            "{PREAMBLE} && eval 'cat <<'\"'\"'EOF'\"'\"' > /dev/null\nx\nEOF\ncargo build' && pwd -P >| /tmp/claude-6465-cwd"
        );
        assert_eq!(tool_command(&heredoc).as_deref(), Some("cat <<'EOF' > /dev/null\nx\nEOF\ncargo build"));
    }

    #[test]
    fn meter_unquotes_embedded_single_quotes_both_ways() {
        assert_eq!(tool_command(&invocation("'echo '\"'\"'hi'\"'\"''")).as_deref(), Some("echo 'hi'"));
        assert_eq!(tool_command(&invocation("'echo '\\''hi'\\'''")).as_deref(), Some("echo 'hi'"));
        assert_eq!(tool_command(&invocation("\"echo \\$HOME \\\"x\\\"\"")).as_deref(), Some("echo $HOME \"x\""));
        assert_eq!(tool_command(&invocation("'line one\nline two'")).as_deref(), Some("line one\nline two"));
    }

    #[test]
    fn meter_a_command_that_mentions_the_markers_is_still_extracted_whole() {
        let tricky = "echo a && eval b < /dev/null && pwd -P >| x-cwd";
        let quoted = format!("'{tricky}'");
        assert_eq!(tool_command(&invocation(&quoted)).as_deref(), Some(tricky));
    }

    #[test]
    fn meter_puts_another_command_in_the_same_place() {
        let changed = with_command(&invocation("'cargo test'"), "it's \"$X\"; done").unwrap();
        assert_eq!(tool_command(&changed).as_deref(), Some("it's \"$X\"; done"));
        assert!(changed.starts_with(PREAMBLE) && changed.ends_with("< /dev/null && pwd -P >| /data/fast/state/tmp/claude-87ad-cwd"));
        assert_eq!(with_command("loadgate hook pre", "x"), None);
    }

    #[test]
    fn meter_other_command_lines_are_not_tool_calls() {
        for other in [
            "/home/u/hooks/pre.sh",
            "python3 /home/u/mcp_ping.py",
            "loadgate hook pre",
            "",
            "eval 'x' < /dev/null && pwd -P >| /tmp/claude-1-cwd", // no ` && eval `
            "true && eval 'unterminated < /dev/null && pwd -P >| /tmp/claude-1-cwd",
            "true && eval two words < /dev/null && pwd -P >| /tmp/claude-1-cwd",
            "true && eval 'x' < /dev/null && pwd -P >| /tmp/claude-1-cwd; echo more",
        ] {
            assert_eq!(tool_command(other), None, "{other}");
        }
    }
}
