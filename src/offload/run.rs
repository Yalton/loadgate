//! One program started by an agent's command, through a stand-in or through
//! `loadgate offload run` in front of it. A heavy check that a server could
//! run is refused here with the command that runs it there; one that has to
//! run here says why, and waits for a game to end when it needs the screen.
//! Every other program takes this process's place at once.

use super::costs::Costs;
use super::here::{self, Decision};
use super::judge::{is_listed, is_local, leaves_tree, tree_top, Work};
use super::log::{self, Line};
use super::stand_in;
use crate::config::{Config, STAY_VARIABLE};
use crate::ledger;
use crate::meter::{self, Cost};
use crate::seed::Rules;
use crate::signature;
use crate::slices::{builds, matches, reserve::quote};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

/// `loadgate offload run -- PROGRAM [ARGS...]`. Internal: the meter writes
/// it in front of a program called by its path.
pub fn command(args: Vec<OsString>) -> u8 {
    match args.as_slice() {
        [dashes, program, rest @ ..] if dashes == "--" => Start { program: program.into(), name: program, args: rest, by_name: false }.go(),
        _ => {
            eprintln!("loadgate offload run: expected -- PROGRAM [ARGS...]");
            2
        }
    }
}

/// loadgate was started under the name of another program.
pub fn as_stand_in(name: &OsStr, args: &[OsString]) -> u8 {
    let base = Path::new(name).file_name().unwrap_or(name);
    match stand_in::real_program(base) {
        Some(program) => Start { program, name, args, by_name: true }.go(),
        None => {
            eprintln!("{}: command not found", base.to_string_lossy());
            127
        }
    }
}

/// Whether a heavy job started by a script finds no memory; it has then
/// waited and said why it does not run.
fn held_back(name: &OsStr, args: &[OsString]) -> Option<u8> {
    let words: Vec<String> = std::iter::once(name).chain(args.iter().map(OsString::as_os_str)).map(|word| word.to_string_lossy().into_owned()).collect();
    // Nothing in here may lose the command, not even a panic.
    std::panic::catch_unwind(|| stand_in::under_a_meter().then(|| builds::refuse_started(&words)).flatten()).ok().flatten()
}

struct Start<'a> {
    program: PathBuf,
    /// The name it was called by, its argument zero.
    name: &'a OsStr,
    args: &'a [OsString],
    /// Found through a stand-in, so nobody has looked at the memory yet.
    by_name: bool,
}

impl Start<'_> {
    fn go(self) -> u8 {
        // Nothing in here may lose the command, not even a panic.
        let check = std::panic::catch_unwind(|| self.check()).ok().flatten();
        let decision = check.as_ref().and_then(|check| std::panic::catch_unwind(|| here::decide(check)).ok());
        let refuse = check.as_ref().is_some_and(|check| check.config.offload.refuse);
        if let (Some(check), Some(decision), true) = (&check, &decision, refuse) {
            if let Some(message) = here::stops(check, decision) {
                eprintln!("{message}");
                check.refused(decision);
                return builds::REFUSED;
            }
        }
        if self.by_name && held_back(Path::new(self.name).file_name().unwrap_or(self.name), self.args).is_some() {
            return builds::REFUSED;
        }
        match (check, decision) {
            (Some(check), Some(decision)) => self.watched(check, decision),
            _ => self.replace(),
        }
    }

    fn line(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.arg0(self.name).args(self.args);
        command
    }

    fn replace(&self) -> u8 {
        let err = self.line().exec();
        eprintln!("loadgate: cannot run {}: {err}", self.program.display());
        if err.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 }
    }

    /// The check command this is, if it is one. Cheap steps first: nearly
    /// every program ends here.
    fn check(&self) -> Option<Check> {
        if std::env::var(STAY_VARIABLE).is_ok_and(|value| value == "off") || !stand_in::under_a_meter() {
            return None;
        }
        let config = Config::load().ok().filter(|config| config.offload.record)?;
        let dir = std::env::current_dir().ok()?;
        let tree = tree_top(&dir).map(Path::to_path_buf);
        let in_tree = tree.is_some();
        // Outside a tree only the user's own list of heavy jobs counts.
        let top = tree.or_else(|| (config.offload.refuse && !config.offload.heavy.is_empty()).then(|| dir.clone()))?;
        let args: Vec<String> = self.args.iter().map(|word| word.to_str().map(str::to_string)).collect::<Option<_>>()?;
        let name = self.name.to_str()?;
        let base = name.rsplit('/').next()?;
        let mut words = vec![if name.contains('/') { name } else { base }.to_string()];
        words.extend(args);
        let root = signature::repository_root(&top);
        let options = signature::Options { offload_command: None, extra_trivial: Vec::new(), root };
        let mut segments = signature::analyze(&quote(&words), &options).segments;
        let segment = segments.pop().filter(|_| segments.is_empty())?;
        // Words such as `timeout 60` in front are left to start the rest.
        let place = segment.place.ok().filter(|place| place.at == 0)?;
        let rules = Rules::load(Some(&top));
        is_listed(&segment.signature, Some(&place.argv), &config.offload, &rules).then_some(Check {
            signature: segment.signature,
            argv: place.argv,
            whole: words,
            dir,
            top,
            in_tree,
            rules,
            config,
        })
    }

    fn watched(&self, check: Check, decision: Decision) -> u8 {
        let (t, clock) = (ledger::now(), std::time::Instant::now());
        let (user, sys, _) = meter::children_usage();
        let mut child = match start(self.line().env(STAY_VARIABLE, "off")) {
            Ok(child) => child,
            Err(_) => return self.replace(),
        };
        meter::forward_signals_to(child.id() as i32);
        let status = child.wait();
        let (user_after, sys_after, _) = meter::children_usage();
        let code = status.map_or(1, |status| status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1));
        let cost = Cost { t, wall: clock.elapsed().as_secs_f64(), cpu: user_after + sys_after - user - sys, status: code };
        let _ = std::panic::catch_unwind(|| {
            log::append(&check.line(&decision, cost));
            if !meter::signalled() {
                let mut costs = Costs::load();
                costs.add(&check.work().root(), &check.words(), cost.t, cost.cpu);
                costs.save();
            }
        });
        code as u8
    }
}

/// Start a child that is ended when this process dies, however that
/// happens, as it would have ended in this process's place.
fn start(command: &mut Command) -> std::io::Result<Child> {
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

/// A listed command in a working tree.
pub struct Check {
    pub signature: String,
    pub argv: Vec<String>,
    /// All the words this process was started with, with a `flock` or
    /// `timeout` in front.
    whole: Vec<String>,
    pub dir: PathBuf,
    pub top: PathBuf,
    /// Whether `top` is a git working tree.
    pub in_tree: bool,
    pub rules: Rules,
    pub config: Config,
}

impl Check {
    pub fn work(&self) -> Work<'_> {
        Work { signature: &self.signature, argv: &self.argv, dir: &self.dir, top: &self.top, rules: &self.rules }
    }

    fn words(&self) -> String {
        quote(&self.work().remote_words(&self.config.offload))
    }

    /// Note a command that did not run, for the log and for the ledger, which
    /// must not take the cost of the refusal for the command's.
    fn refused(&self, decision: &Decision) {
        let cost = Cost { t: ledger::now(), wall: 0.0, cpu: 0.0, status: builds::REFUSED.into() };
        log::append(&Line { refused: true, ..self.line(decision, cost) });
        if let Some(mark) = refused_mark(&std::env::var("LOADGATE_METER").unwrap_or_default()) {
            let _ = std::fs::write(mark, "");
        }
    }

    /// The variables that go along: what the agent's command set, without
    /// those that only concern this machine.
    pub fn variables(&self) -> Result<Vec<(String, String)>, String> {
        let settings = &self.config.offload;
        let mut carried = Vec::new();
        for (name, value) in stand_in::set_variables(&std::env::var("LOADGATE_METER").unwrap_or_default())? {
            if is_local(&name, settings, &self.rules) {
                continue;
            }
            if settings.secret_files.iter().any(|pattern| matches(pattern, &name.to_lowercase())) || name.ends_with("_KEY") {
                return Err(format!("a variable that may hold a secret: {name}"));
            }
            let value = value.split(':').map(|part| self.work().relative(part)).collect::<Vec<_>>().join(":");
            if value.split(':').any(|part| leaves_tree(part, &self.dir, &self.top)) {
                return Err(format!("a variable with a path outside the working tree: {name}"));
            }
            carried.push((name, value));
        }
        Ok(carried)
    }

    fn line(&self, decision: &Decision, cost: Cost) -> Line {
        let (send, reason) = (matches!(decision, Decision::Server { .. }), decision.why().to_string());
        Line { root: Some(self.work().root()), ..Line::new(&quote(&self.whole), &self.dir, &self.signature, send, reason, cost) }
    }
}

/// Where a refusal is noted for the meter with process id `meter`, so that
/// the ledger does not learn from its command.
pub fn refused_mark(meter: &str) -> Option<PathBuf> {
    let known = !meter.is_empty() && meter.chars().all(|c| c.is_ascii_digit());
    ledger::state_dir().filter(|_| known).map(|dir| dir.join(format!("offload-refused-{meter}")))
}
