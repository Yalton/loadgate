//! One program started by an agent's command, through a stand-in or through
//! `loadgate offload run` in front of it. A check command of a repository
//! that is set up is judged, measured and logged, and in send mode run on a
//! free host. Every other program takes this process's place at once.

use super::costs::Costs;
use super::judge::{free_host, is_listed, is_local, leaves_tree, sends_from, tree_top, Context, Work};
use super::log::{self, Line};
use super::{send, stand_in};
use crate::config::{Config, STAY_VARIABLE};
use crate::ledger;
use crate::meter::{self, Cost};
use crate::seed::Rules;
use crate::signature;
use crate::slices::{builds, load, matches, reserve::quote};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};

/// `loadgate offload run -- PROGRAM [ARGS...]`. Internal: the meter writes
/// it in front of a program called by its path.
pub fn command(args: Vec<OsString>) -> u8 {
    match args.as_slice() {
        [dashes, program, rest @ ..] if dashes == "--" => Start { program: program.into(), name: program, args: rest }.go(),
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
        Some(_) if held_back(base, args).is_some() => builds::REFUSED,
        Some(program) => Start { program, name, args }.go(),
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
}

impl Start<'_> {
    fn go(self) -> u8 {
        // Nothing in here may lose the command, not even a panic.
        match std::panic::catch_unwind(|| self.check()).ok().flatten() {
            Some(check) => self.watched(check),
            None => self.replace(),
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
        let stay = std::env::var(STAY_VARIABLE).ok().filter(|reason| !reason.is_empty());
        if stay.as_deref() == Some("off") || !stand_in::under_a_meter() {
            return None;
        }
        let config = Config::load().ok().filter(|config| config.offload.record)?;
        let dir = std::env::current_dir().ok()?;
        let top = tree_top(&dir).filter(|top| top.join(&config.offload.marker).is_file())?.to_path_buf();
        let args: Vec<String> = self.args.iter().map(|word| word.to_str().map(str::to_string)).collect::<Option<_>>()?;
        let name = self.name.to_str()?;
        let base = name.rsplit('/').next()?;
        let mut whole = vec![if name.contains('/') { name } else { base }.to_string()];
        whole.extend(args.iter().cloned());
        let (lock, words) = match stand_in::under_flock(&args) {
            Some((lock, words)) if base == "flock" => (Some(signature::clean(&dir.join(lock))), words.to_vec()),
            _ => (None, whole.clone()),
        };
        let root = signature::repository_root(&top);
        let options = signature::Options { offload_command: None, extra_trivial: Vec::new(), root };
        let mut segments = signature::analyze(&quote(&words), &options).segments;
        let segment = segments.pop().filter(|_| segments.is_empty())?;
        // Words such as `timeout 60` in front are left to start the rest.
        let place = segment.place.ok().filter(|place| place.at == 0)?;
        let (rules, broken) = match Rules::load_checked(Some(&top)) {
            Ok(rules) => (rules, None),
            Err(reason) => (Rules::seeds(), Some(reason)),
        };
        is_listed(&segment.signature, Some(&place.argv), &config.offload, &rules).then(|| Check {
            signature: segment.signature,
            argv: place.argv,
            whole,
            lock,
            dir,
            top,
            rules,
            stay: broken.or(stay),
            config,
        })
    }

    fn watched(&self, check: Check) -> u8 {
        let (t, clock) = (ledger::now(), std::time::Instant::now());
        let mut findings = Findings::default();
        if check.config.offload.send && sends_from(&check.dir, &check.config.offload) {
            findings = check.judge();
            if let Some((host, variables)) = findings.goes_to() {
                match send::send(&check, &host, &variables) {
                    Ok(code) => {
                        let cost = Cost { t, wall: clock.elapsed().as_secs_f64(), cpu: 0.0, status: code.into() };
                        log::append(&check.line(findings, cost));
                        return code;
                    }
                    Err(reason) => findings.verdict = Some(Err(reason)),
                }
            }
        }
        let (t, clock) = (ledger::now(), std::time::Instant::now());
        let (user, sys, _) = meter::children_usage();
        let mut child = match start(self.line().env(STAY_VARIABLE, "off")) {
            Ok(child) => child,
            Err(_) => return self.replace(),
        };
        meter::forward_signals_to(child.id() as i32);
        let check = Arc::new(check);
        let looked = Arc::new(Mutex::new(findings));
        // Beside the running command, which neither waits for it nor learns
        // of it.
        if looked.lock().is_ok_and(|findings| findings.verdict.is_none()) {
            let (check, looked) = (check.clone(), looked.clone());
            let _ = std::thread::Builder::new().spawn(move || check.look(&looked));
        }
        let status = child.wait();
        let (user_after, sys_after, _) = meter::children_usage();
        let code = status.map_or(1, |status| status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1));
        let cost = Cost { t, wall: clock.elapsed().as_secs_f64(), cpu: user_after + sys_after - user - sys, status: code };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let findings = looked.lock().map(|findings| findings.clone()).unwrap_or_default();
            log::append(&check.line(findings, cost));
            if !meter::signalled() {
                let mut costs = Costs::load();
                costs.add(&check.work().root(), &check.words(), cost.t, cost.cpu);
                costs.save();
            }
        }));
        code as u8
    }
}

/// Start a child that is ended when this process dies, however that
/// happens, as it would have ended in this process's place.
pub fn start(command: &mut Command) -> std::io::Result<Child> {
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

/// A check command of a repository that is set up for offloading.
pub struct Check {
    pub signature: String,
    pub argv: Vec<String>,
    /// All the words this process was started with; more than `argv` when a
    /// `flock` stands in front.
    pub whole: Vec<String>,
    pub lock: Option<PathBuf>,
    pub dir: PathBuf,
    pub top: PathBuf,
    pub rules: Rules,
    /// Why it stays here, known from the start.
    stay: Option<String>,
    pub config: Config,
}

/// What was found out about a check so far.
#[derive(Debug, Clone, Default)]
struct Findings {
    /// None: it ended before it was judged.
    verdict: Option<Result<String, String>>,
    host: Option<String>,
    variables: Vec<(String, String)>,
    load: Option<load::Load>,
}

impl Findings {
    fn goes_to(&self) -> Option<(String, Vec<(String, String)>)> {
        self.host.clone().filter(|_| matches!(self.verdict, Some(Ok(_)))).map(|host| (host, self.variables.clone()))
    }
}

impl Check {
    pub fn work(&self) -> Work<'_> {
        Work { signature: &self.signature, argv: &self.argv, dir: &self.dir, top: &self.top, rules: &self.rules }
    }

    fn words(&self) -> String {
        quote(&self.work().remote_words(&self.config.offload))
    }

    fn judge(&self) -> Findings {
        let looked = Mutex::default();
        self.look(&looked);
        looked.into_inner().unwrap_or_default()
    }

    /// Fill in `looked`, the slow answer about a host last.
    fn look(&self, looked: &Mutex<Findings>) {
        let settings = &self.config.offload;
        let load = load::current();
        let mut variables = Vec::new();
        let verdict = self.stays_or_fits(&mut variables).and_then(|why| {
            if settings.busy.required && !load.is_some_and(|load| load.busy) {
                Err("this machine is not busy".to_string())
            } else {
                Ok(why)
            }
        });
        let ask = verdict.is_ok();
        if let Ok(mut findings) = looked.lock() {
            *findings = Findings { verdict: Some(verdict), host: None, variables, load };
        }
        if !ask {
            return;
        }
        let host = free_host(settings, &self.dir);
        if let Ok(mut findings) = looked.lock() {
            match host {
                Ok(host) => findings.host = Some(host),
                Err(reason) => findings.verdict = Some(Err(reason)),
            }
        }
    }

    /// What the command itself says first, then how it was started: the log
    /// then names the last obstacle of a command that is worth sending.
    fn stays_or_fits(&self, variables: &mut Vec<(String, String)>) -> Result<String, String> {
        let settings = &self.config.offload;
        if std::env::var("LOADGATE").is_ok_and(|value| value == "local") {
            return Err("LOADGATE=local".to_string());
        }
        let why = self.work().fit(&Context { config: &self.config, costs: &Costs::load() })?;
        if let Some(reason) = &self.stay {
            return Err(reason.clone());
        }
        *variables = self.variables()?;
        if let Some(reason) = stand_in::streams_differ() {
            return Err(reason.to_string());
        }
        // SAFETY: getppid has no failure mode.
        let parent = std::fs::read_to_string(format!("/proc/{}/comm", unsafe { libc::getppid() })).unwrap_or_default();
        if settings.timing_words.iter().any(|word| word == parent.trim()) {
            return Err("it is being timed".to_string());
        }
        if let Some(lock) = stand_in::held_lock() {
            return Err(format!("it runs under a lock: {}", lock.display()));
        }
        match &self.lock {
            Some(lock) if !settings.skip_locks.iter().any(|pattern| matches(pattern, &lock.to_string_lossy())) => {
                Err(format!("it takes a lock that must be kept: {}", lock.display()))
            }
            _ => Ok(why),
        }
    }

    /// The variables that go along: what the agent's command set, without
    /// those that only concern this machine.
    fn variables(&self) -> Result<Vec<(String, String)>, String> {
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

    fn line(&self, findings: Findings, cost: Cost) -> Line {
        let (send, reason) = match findings.verdict {
            Some(Ok(why)) => (true, why),
            Some(Err(reason)) => (false, reason),
            None => (false, "it ended before it was judged".to_string()),
        };
        Line {
            root: Some(self.work().root()),
            lock: self.lock.as_ref().map(|lock| lock.to_string_lossy().into_owned()),
            load: findings.load,
            host: findings.host,
            ..Line::new(&quote(&self.whole), &self.dir, &self.signature, send, reason, cost)
        }
    }
}

/// Where a run on another host is noted for the meter with process id
/// `meter`, so that the ledger does not learn from its command.
pub fn sent_mark(meter: &str) -> Option<PathBuf> {
    let known = !meter.is_empty() && meter.chars().all(|c| c.is_ascii_digit());
    ledger::state_dir().filter(|_| known).map(|dir| dir.join(format!("offload-sent-{meter}")))
}
