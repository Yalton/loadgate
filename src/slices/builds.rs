//! The builds slice: one memory limit for every build an agent starts. See
//! docs/design.md section "Builds slice".
//!
//! The meter (`loadgate shell` for Claude Code, `loadgate metered` for the
//! harnesses whose before-tool hook rewrites commands) asks `prepare` before
//! it starts a command. For a build, with `[builds]` switched on, it checks
//! free memory first: it starts at once, waits, or refuses with exit code
//! 75. A build it starts runs in a transient scope inside the builds slice,
//! so the build servers it leaves behind (VBCSCompiler, MSBuild nodes,
//! Gradle daemons) stay in that slice too, under the same limit. When the
//! limit stops a build, the meter says so and names the offload command.
//! `loadgate capped` and `loadgate reserve` ask `prepare_heavy`: every
//! command they run counts as a build.
//!
//! Everything that touches the machine sits behind `Host`. Linux implements
//! it with /proc, cgroup v2 and `systemd-run`; elsewhere there is no host and
//! builds run as before.

use super::shared;
use crate::config::{Builds, Config};
use crate::signature::{self, Analysis, Exempt};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;

/// Exit code of a build refused for lack of memory: the same EX_TEMPFAIL
/// `loadgate reserve` uses when it cannot make room.
pub const REFUSED: u8 = super::reserve::EXIT_REFUSED;

pub(crate) const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Memory as the host sees it now; None where it cannot tell.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Memory {
    /// Bytes available for new work (MemAvailable).
    pub available: Option<u64>,
    /// Share of the last 10 s in which some task waited for memory, percent.
    pub pressure: Option<f64>,
}

/// What was seen of one started build when it ended.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Ended {
    /// The largest memory use seen, in bytes.
    pub peak: Option<u64>,
    /// The kernel stopped the build because the slice reached its limit.
    pub out_of_memory: bool,
}

/// Watches one started build until it ends.
pub trait RunWatch: Send {
    /// Stop watching, once the build's process has exited with `code`.
    fn finish(self: Box<Self>, code: i32) -> Ended;
}

pub struct Scoped {
    pub child: Child,
    pub watch: Box<dyn RunWatch>,
}

/// The machine-specific parts of the builds slice.
pub trait Host {
    fn memory(&self) -> Memory;
    /// True when this process already runs inside `slice`.
    fn in_slice(&self, slice: &str) -> bool;
    /// Make sure the slice carries the configured limits before a build
    /// starts in it.
    fn prepare_slice(&self, builds: &Builds) -> Result<(), String>;
    /// Start `program` (with its arguments) in a new scope in `slice`, the
    /// builds slice or one inside it, with the extra systemd `properties` on the scope. Err: the
    /// scope could not be made and nothing was run.
    fn spawn(&self, slice: &str, program: &[OsString], properties: &[String]) -> Result<Scoped, String>;
}

/// The host of this machine; None where builds are not limited.
pub fn host() -> Option<Box<dyn Host>> {
    #[cfg(target_os = "linux")]
    {
        linux::Linux::new().map(|host| Box::new(host) as Box<dyn Host>)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The slice `name` inside the builds slice `parent`: systemd puts
/// `builds-work.slice` under `builds.slice`.
pub fn inside(parent: &str, name: &str) -> String {
    format!("{}-{name}", parent.trim_end_matches(".slice"))
}

/// The slice inside the builds slice `parent` where builds run.
pub fn work_slice(parent: &str) -> String {
    inside(parent, "work.slice")
}

/// The cgroup directory of slice `name`: `a-b.slice` lies in `a.slice`.
pub fn slice_path(manager: &Path, name: &str) -> PathBuf {
    let dashes = name.match_indices('-').map(|(at, _)| format!("{}.slice", &name[..at]));
    dashes.chain([name.to_string()]).fold(manager.to_path_buf(), |path, part| path.join(part))
}

/// Every process in the cgroup `dir` and below it.
pub fn pids_under(dir: &Path) -> Vec<u32> {
    let mut pids = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if let Ok(text) = std::fs::read_to_string(dir.join("cgroup.procs")) {
            pids.extend(text.lines().filter_map(|line| line.trim().parse::<u32>().ok()));
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            // The file type from the directory entry: no stat per file.
            let folders = entries.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
            pending.extend(folders.map(|entry| entry.path()));
        }
    }
    pids
}

/// The memory limit the cgroup `dir` shows, in GB; None without one.
pub fn limit_shown(dir: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(dir.join("memory.max")).ok()?;
    text.trim().parse::<u64>().ok().map(|bytes| bytes as f64 / GB)
}

/// Keep the configured limits on the builds slice while it exists. Called
/// by the slice watcher every round; does nothing where there is no host.
pub fn keep_slice(builds: &Builds) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux::keep_slice(builds)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = builds;
        None
    }
}

/// For the slice watcher: moves build processes running in agent slices
/// into the builds slice, round after round, keeping what it read of /proc
/// between rounds.
#[derive(Default)]
pub struct Mover {
    #[cfg(target_os = "linux")]
    cache: linux::StatCache,
}

impl Mover {
    /// One round: `in_agent_slice` says which cgroups, relative to the user
    /// manager, are agent slices. Returns a line per group, for the log.
    pub fn sweep(&mut self, builds: &Builds, in_agent_slice: &dyn Fn(&str) -> bool) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            if builds.enabled() && builds.move_running {
                return linux::move_builds(builds, in_agent_slice, &mut self.cache);
            }
            Vec::new()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (builds, in_agent_slice);
            Vec::new()
        }
    }
}

/// The build process groups the mover would move now, without moving
/// them; empty where builds are not moved.
pub fn find_builds(builds: &Builds, in_agent_slice: &dyn Fn(&str) -> bool) -> Vec<Move> {
    #[cfg(target_os = "linux")]
    {
        if builds.enabled() && builds.move_running {
            return linux::find_builds(builds, in_agent_slice, &mut linux::StatCache::default());
        }
        Vec::new()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (builds, in_agent_slice);
        Vec::new()
    }
}

/// `loadgate scope-started FD -- PROGRAM ARGS...`: tell the meter that the
/// scope exists by writing to FD, then become PROGRAM. Internal: the meter
/// puts it between `systemd-run` and the build.
pub fn scope_started(args: &[String]) -> u8 {
    #[cfg(target_os = "linux")]
    {
        linux::scope_started(args)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        eprintln!("loadgate scope-started: only used on Linux");
        2
    }
}

/// How a command relates to the builds slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    NotBuild,
    /// A build; `checked` is false when every build segment carries the
    /// `LOADGATE=local` override, which skips the memory check but not the
    /// slice.
    Build { checked: bool },
}

/// True when `signature` is `listed` or a longer signature starting with it.
pub(crate) fn listed_as(signature: &str, listed: &str) -> bool {
    signature == listed || signature.strip_prefix(listed).is_some_and(|rest| rest.starts_with(' '))
}

/// Memory available for new work, in GB; None when it cannot be read.
pub fn free_gb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    let available = std::fs::read_to_string("/proc/meminfo").ok().as_deref().and_then(linux::parse_available);
    #[cfg(not(target_os = "linux"))]
    let available: Option<u64> = None;
    available.map(|bytes| bytes as f64 / GB)
}

/// Whether a command is a build. Segments sent elsewhere (the offload
/// command, ssh) or already run through loadgate are not builds here.
pub fn kind(analysis: &Analysis, signatures: &[String]) -> Kind {
    let mut builds = analysis.segments.iter().filter(|segment| {
        !matches!(segment.exempt, Some(Exempt::Offload | Exempt::Ssh | Exempt::Loadgate))
            && signatures.iter().any(|listed| listed_as(&segment.signature, listed))
    });
    let Some(first) = builds.next() else {
        return Kind::NotBuild;
    };
    let overridden = |exempt: Option<Exempt>| exempt == Some(Exempt::LocalOverride);
    let checked = !(overridden(first.exempt) && builds.all(|segment| overridden(segment.exempt)));
    Kind::Build { checked }
}

/// What the memory check says at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Admit {
    Start,
    Wait,
    Refuse,
}

/// The memory check after `waited` seconds. Start with `start_free_gb`
/// available and pressure at most `pressure_limit`; otherwise wait up to
/// `wait_seconds`, then start unless less than `refuse_free_gb` is
/// available. Unknown memory starts the build: the check fails open.
pub fn admit(builds: &Builds, memory: &Memory, waited: f64) -> Admit {
    let Some(available) = memory.available.map(|bytes| bytes as f64 / GB) else {
        return Admit::Start;
    };
    let calm = memory.pressure.is_none_or(|pressure| pressure <= builds.pressure_limit);
    if available >= builds.start_free_gb && calm {
        Admit::Start
    } else if waited < builds.wait_seconds {
        Admit::Wait
    } else if available < builds.refuse_free_gb {
        Admit::Refuse
    } else {
        Admit::Start
    }
}

/// The check against the shared limit: there must be room for a job. After
/// the wait it is refused, never started all the same.
pub fn admit_shared(room: f64, needed: f64, waited: f64, wait_seconds: f64) -> Admit {
    if room >= needed {
        Admit::Start
    } else if waited < wait_seconds {
        Admit::Wait
    } else {
        Admit::Refuse
    }
}

fn describe(memory: &Memory) -> String {
    let free = memory
        .available
        .map_or("unknown".to_string(), |bytes| format!("{:.1} GB", bytes as f64 / GB));
    match memory.pressure {
        Some(pressure) => format!("{free} free, memory pressure {pressure:.1}%"),
        None => format!("{free} free"),
    }
}

fn elsewhere(offload: Option<&str>, command: &str) -> String {
    match offload {
        // A compound command goes whole inside `sh -c`, as the gate
        // suggests it: a prefix alone would send only the first part.
        Some(offload) => {
            let simple = signature::analyze(command, &signature::Options::default()).simple;
            match crate::gate::rewritten(offload, command, simple) {
                Some(line) => format!("run it on the compute pool: {line}"),
                None => format!("run it on the compute pool through: {offload} sh -c '<the command>'"),
            }
        }
        None => "run it on another machine (no offload_command is configured)".to_string(),
    }
}

pub fn waiting_message(builds: &Builds, memory: &Memory, offload: Option<&str>, command: &str) -> String {
    format!(
        "loadgate: waiting for memory before this build starts ({}; it starts at {} GB free and pressure at most {}%). \
         Checking every {} s for up to {} s. To skip the wait, {}.",
        describe(memory),
        builds.start_free_gb,
        builds.pressure_limit,
        builds.check_seconds,
        builds.wait_seconds,
        elsewhere(offload, command)
    )
}

pub fn refused_message(builds: &Builds, memory: &Memory, offload: Option<&str>, command: &str) -> String {
    format!(
        "loadgate: build not started: memory is low ({}; a build needs at least {} GB) after waiting {} s. {}",
        describe(memory),
        builds.refuse_free_gb,
        builds.wait_seconds,
        instead(offload, command)
    )
}

/// What to do with a job that was not started.
fn instead(offload: Option<&str>, command: &str) -> String {
    format!(
        "Do not try again in a loop or start it here in another way; {}. \
         If that is closed or cannot run it, stop and report that this job did not run.",
        elsewhere(offload, command)
    )
}

pub fn shared_waiting_message(look: &shared::Look, needed: f64, wait_seconds: f64, offload: Option<&str>, command: &str) -> String {
    format!(
        "loadgate: this job waits up to {wait_seconds} s for memory: {}, and a job needs {needed} GB. To skip the wait, {}.",
        look.describe(),
        elsewhere(offload, command)
    )
}

pub fn shared_refused_message(look: &shared::Look, needed: f64, wait_seconds: f64, offload: Option<&str>, command: &str) -> String {
    format!(
        "loadgate: job not started after waiting {wait_seconds} s: {}, and a job needs {needed} GB. {}",
        look.describe(),
        instead(offload, command)
    )
}

pub fn limit_message(builds: &Builds, offload: Option<&str>, command: &str) -> String {
    let limit = builds.memory_max_gb.map_or("its".to_string(), |gb| format!("the {gb} GB"));
    format!(
        "loadgate: the build was stopped because the builds slice reached {limit} memory limit, \
         shared by all builds on this machine. Run fewer builds at once or with fewer jobs, or {}",
        elsewhere(offload, command)
    )
}

/// A build about to start, with the host that will run it.
pub struct Build {
    host: Box<dyn Host>,
    config: Config,
    checked: bool,
}

/// The build signatures: the compiled-in list and the configured extras.
fn signatures(builds: &Builds) -> Vec<String> {
    let mut signatures = crate::seed::build_signatures();
    signatures.extend(
        builds
            .signatures
            .iter()
            .map(|listed| listed.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|listed| !listed.is_empty()),
    );
    signatures
}

/// Whether `command`, run in the repository at `root`, is a build. The root
/// makes an absolute path to a repository script (`/repo/tools/validate`)
/// read as the signature the meter records and the gate checks
/// (`tools/validate`), so a configured signature matches it.
fn classify(command: &str, config: &Config, root: Option<&Path>) -> Kind {
    let options = signature::Options {
        offload_command: config.offload_command.clone(),
        root: root.map(Path::to_path_buf),
        ..signature::Options::default()
    };
    kind(&signature::analyze(command, &options), &signatures(&config.builds))
}

/// The build plan for `command`, run in the repository at `root`; None when
/// it is not a build, the builds slice is off, there is no host, or this
/// process already runs inside the slice (a build started from a build).
pub fn prepare(command: &str, config: &Config, root: Option<&Path>) -> Option<Build> {
    if !config.builds.enabled() {
        return None;
    }
    let Kind::Build { checked } = classify(command, config, root) else {
        return None;
    };
    plan(config, checked)
}

/// The memory check for a program that a script of an agent's command
/// starts by name, seen through its stand-in. The meter saw only the script,
/// and the slice watcher moves the build only after it has started. Some:
/// refused, with the exit code. Only with the shared limit.
pub fn refuse_started(words: &[String]) -> Option<u8> {
    let config = Config::load().ok().filter(|config| config.agent_memory.is_some())?;
    let command = super::reserve::quote(words);
    let root = std::env::current_dir().ok().as_deref().and_then(signature::repository_root);
    let mut build = prepare(&command, &config, root.as_deref())?;
    build.checked &= std::env::var("LOADGATE").map_or(true, |value| value != "local");
    build.wait_for_memory(&command).err()
}

/// The plan for a heavy job started through `loadgate capped` or `loadgate
/// reserve`. Those runners are what agents are told to use for their
/// heaviest work, builds or not, so every command they run counts as a
/// build. None as for `prepare`, except that any command qualifies.
pub fn prepare_heavy(config: &Config) -> Option<Build> {
    if !config.builds.enabled() {
        return None;
    }
    plan(config, true)
}

fn plan(config: &Config, checked: bool) -> Option<Build> {
    let host = host()?;
    if host.in_slice(&config.builds.slice) {
        return None;
    }
    Some(Build {
        host,
        config: config.clone(),
        checked,
    })
}

impl Build {
    /// Wait for memory as `admit` and `admit_shared` say, telling the agent
    /// on stderr that it waits. Err: refused, with the exit code to use.
    /// `LOADGATE=local` skips the first check, not the shared limit.
    pub fn wait_for_memory(&self, command: &str) -> Result<(), u8> {
        let builds = &self.config.builds;
        let offload = self.config.offload_command.as_deref();
        let needed = self.config.agent_memory.as_ref().map_or(0.0, |memory| memory.job_start_gb);
        let clock = Instant::now();
        let mut told = false;
        loop {
            let waited = clock.elapsed().as_secs_f64();
            let memory = self.host.memory();
            let machine = if self.checked { admit(builds, &memory, waited) } else { Admit::Start };
            let look = shared::look(&self.config);
            let room = look.as_ref().map_or(Admit::Start, |look| admit_shared(look.room(), needed, waited, builds.wait_seconds));
            // The shared limit explains itself when it is what stops the job.
            let short = look.as_ref().filter(|_| room != Admit::Start);
            match machine.max(room) {
                Admit::Start => {
                    if told {
                        eprintln!("loadgate: starting the build after waiting {waited:.0} s ({}).", describe(&memory));
                    }
                    return Ok(());
                }
                Admit::Refuse => {
                    eprintln!(
                        "{}",
                        match short {
                            Some(look) => shared_refused_message(look, needed, builds.wait_seconds, offload, command),
                            None => refused_message(builds, &memory, offload, command),
                        }
                    );
                    return Err(REFUSED);
                }
                Admit::Wait => {
                    if !told {
                        eprintln!(
                            "{}",
                            match short {
                                Some(look) => shared_waiting_message(look, needed, builds.wait_seconds, offload, command),
                                None => waiting_message(builds, &memory, offload, command),
                            }
                        );
                        told = true;
                    }
                    let left = (builds.wait_seconds - waited).max(0.0);
                    std::thread::sleep(Duration::from_secs_f64(builds.check_seconds.min(left).max(0.05)));
                }
            }
        }
    }

    /// The limits the builds slice should have now. With the shared limit
    /// the watcher's value stands while a watcher runs; else it is worked out
    /// here.
    fn limits(&self) -> Builds {
        let mut builds = self.config.builds.clone();
        if let (Some(look), Some(most), Ok(dir)) = (shared::look(&self.config), builds.memory_max_gb, super::locate()) {
            let shown = limit_shown(&dir.join(&builds.slice)).filter(|shown| *shown <= most);
            builds.memory_max_gb = Some(match shown {
                Some(shown) if shared::watched_limit().is_some() => shown,
                _ => shared::jobs_limit(look.limit.gb, most, &look, shown),
            });
        }
        builds
    }

    /// The slice around all builds, which has their memory limit.
    pub fn slice(&self) -> &str {
        &self.config.builds.slice
    }

    /// Make sure the slice exists with the configured limits.
    pub fn prepare_slice(&self) -> Result<(), String> {
        self.host.prepare_slice(&self.limits())
    }

    /// Start `program` among the builds, or in `own`, a slice of its own
    /// inside the builds slice, with extra systemd `properties` on its
    /// scope. Err: it could not be put there; the caller then runs it as
    /// before, so a broken slice never stops a build.
    pub fn spawn(&self, own: Option<&str>, program: &[OsString], properties: &[String]) -> Result<Scoped, String> {
        self.host.prepare_slice(&self.limits())?;
        let slice = own.map_or_else(|| work_slice(&self.config.builds.slice), str::to_string);
        self.host.spawn(&slice, program, properties)
    }

    /// Say why the build ended when the memory limit stopped it.
    pub fn report_end(&self, ended: &Ended, command: &str) {
        if ended.out_of_memory {
            eprintln!("{}", limit_message(&self.config.builds, self.config.offload_command.as_deref(), command));
            if let Some(look) = shared::look(&self.config) {
                eprintln!("loadgate: that limit is what the sessions leave: {}.", look.describe());
            }
        }
    }
}

/// One process as the slice watcher sees it when it looks for builds to
/// move: the parts of /proc it needs, read lazily through `Procs`.
pub trait Procs {
    /// The processes to look at: those in the agent slices.
    fn pids(&self) -> Vec<u32>;
    fn parent(&self, pid: u32) -> Option<u32>;
    /// The kernel's short name (`comm`): the executable or script name, cut
    /// to 15 bytes.
    fn name(&self, pid: u32) -> Option<String>;
    fn args(&self, pid: u32) -> Vec<String>;
    /// The process's cgroup path under the user manager.
    fn cgroup(&self, pid: u32) -> Option<String>;
}

/// One group of processes to move: a build process and the processes under
/// it that are still outside the builds slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub root: u32,
    pub root_name: String,
    pub pids: Vec<u32>,
}

/// The kernel keeps 15 bytes of a program name.
fn short(name: &str) -> &str {
    let mut end = name.len().min(15);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Whether the process matches one `processes` entry: the program name,
/// then, when the entry has one, an argument equal to it or a path ending
/// in it.
fn matches_entry(entry: &str, name: &str, args: &dyn Fn() -> Vec<String>) -> bool {
    let mut words = entry.split_whitespace();
    let Some(program) = words.next() else { return false };
    if short(program) != name {
        return false;
    }
    match words.next() {
        None => true,
        Some(wanted) => args()
            .iter()
            .skip(1)
            .any(|arg| arg == wanted || arg.rsplit('/').next() == Some(wanted)),
    }
}

/// The deepest chain the watcher follows up from a process.
const MAX_DEPTH: usize = 64;

/// What to move this round: every process in an agent slice (`in_agent_slice`
/// says which cgroups count) that is a build process from `processes` or
/// runs under one, and has no `never_move` program at or above it. Each
/// group is keyed by its topmost build process. Processes already in the
/// builds slice are left alone.
pub fn plan_moves(procs: &dyn Procs, builds: &Builds, in_agent_slice: &dyn Fn(&str) -> bool) -> Vec<Move> {
    let never = |name: &str| builds.never_move.iter().any(|listed| short(listed) == name);
    let mut is_build = std::collections::HashMap::new();
    let mut groups: std::collections::BTreeMap<u32, Move> = std::collections::BTreeMap::new();
    let mut pids = procs.pids();
    pids.sort_unstable();
    pids.dedup();
    for pid in pids {
        let mut root = None;
        let mut kept = false;
        let mut current = Some(pid);
        for _ in 0..MAX_DEPTH {
            let Some(at) = current else { break };
            let Some(name) = procs.name(at) else { break };
            if never(&name) {
                kept = true;
                break;
            }
            let build = *is_build.entry(at).or_insert_with(|| {
                builds.processes.iter().any(|entry| matches_entry(entry, &name, &|| procs.args(at)))
            });
            if build {
                root = Some(at);
            }
            current = procs.parent(at).filter(|&parent| parent > 1 && parent != at);
        }
        let Some(root) = root.filter(|_| !kept) else { continue };
        let Some(cgroup) = procs.cgroup(pid) else { continue };
        let in_builds = cgroup.split('/').any(|part| part == builds.slice);
        if in_builds || !in_agent_slice(&cgroup) {
            continue;
        }
        groups
            .entry(root)
            .or_insert_with(|| Move { root, root_name: procs.name(root).unwrap_or_default(), pids: Vec::new() })
            .pids
            .push(pid);
    }
    groups.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builds() -> Builds {
        Builds { memory_max_gb: Some(30.0), ..Builds::default() }
    }

    fn memory(free_gb: f64, pressure: f64) -> Memory {
        Memory { available: Some((free_gb * GB) as u64), pressure: Some(pressure) }
    }

    fn kind_of(command: &str) -> Kind {
        let options = signature::Options {
            offload_command: Some("vapula run --".to_string()),
            ..signature::Options::default()
        };
        kind(&signature::analyze(command, &options), &signatures(&builds()))
    }

    #[test]
    fn builds_are_found_through_wrappers_and_compound_commands() {
        for build in [
            "cargo build --release",
            "cargo test",
            "CARGO_BUILD_JOBS=1 nice -n 15 cargo test --release && ./target/release/app",
            "cd /repo && dotnet build -c Release",
            "make -j8 all",
            "./gradlew assembleDebug",
            "cmake --build build -j 8",
            "msbuild Foo.sln /m",
            "timeout 600 cargo nextest run",
        ] {
            assert_eq!(kind_of(build), Kind::Build { checked: true }, "{build}");
        }
    }

    #[test]
    fn other_commands_and_builds_sent_elsewhere_are_not_builds() {
        for other in [
            "ls -la",
            "cargo fmt",
            "git status",
            "makeself foo",
            "vapula run -- cargo build",
            "ssh host 'cargo build'",
            "loadgate capped -- cargo build",
            "echo cargo build",
        ] {
            assert_eq!(kind_of(other), Kind::NotBuild, "{other}");
        }
    }

    #[test]
    fn configured_signatures_extend_the_compiled_in_list() {
        let extra = Builds { signatures: vec!["just  build".to_string(), " ".to_string()], ..builds() };
        let listed = signatures(&extra);
        assert!(listed.iter().any(|listed| listed == "just build"));
        assert!(!listed.iter().any(String::is_empty));
    }

    #[test]
    fn the_local_override_skips_the_memory_check_but_not_the_slice() {
        assert_eq!(kind_of("LOADGATE=local cargo build"), Kind::Build { checked: false });
        assert_eq!(kind_of("LOADGATE=local cargo build && cargo test"), Kind::Build { checked: true });
    }

    #[test]
    fn plenty_of_calm_memory_starts_at_once() {
        assert_eq!(admit(&builds(), &memory(20.0, 0.0), 0.0), Admit::Start);
        assert_eq!(admit(&builds(), &memory(16.0, 10.0), 0.0), Admit::Start);
    }

    #[test]
    fn little_memory_or_pressure_waits_then_starts_or_refuses() {
        let b = builds();
        assert_eq!(admit(&b, &memory(12.0, 0.0), 0.0), Admit::Wait);
        assert_eq!(admit(&b, &memory(30.0, 25.0), 30.0), Admit::Wait);
        assert_eq!(admit(&b, &memory(4.0, 0.0), 59.0), Admit::Wait);
        assert_eq!(admit(&b, &memory(12.0, 0.0), 60.0), Admit::Start);
        assert_eq!(admit(&b, &memory(30.0, 25.0), 60.0), Admit::Start);
        assert_eq!(admit(&b, &memory(7.9, 0.0), 60.0), Admit::Refuse);
    }

    #[test]
    fn unknown_memory_fails_open() {
        assert_eq!(admit(&builds(), &Memory::default(), 0.0), Admit::Start);
        let no_pressure = Memory { available: Some((20.0 * GB) as u64), pressure: None };
        assert_eq!(admit(&builds(), &no_pressure, 0.0), Admit::Start);
    }

    #[test]
    fn messages_name_the_free_memory_and_the_compute_pool() {
        let b = builds();
        let refused = refused_message(&b, &memory(5.25, 30.0), Some("vapula run --"), "cargo build");
        assert!(refused.contains("5.2 GB free"), "{refused}");
        assert!(refused.contains("vapula run -- cargo build"), "{refused}");
        assert!(refused.contains("Do not try again in a loop") && refused.contains("stop and report"), "{refused}");
        let waiting = waiting_message(&b, &memory(11.0, 0.0), None, "cargo build");
        assert!(waiting.starts_with("loadgate: waiting for memory"), "{waiting}");
        assert!(waiting.contains("11.0 GB free") && waiting.contains("60 s"), "{waiting}");
        assert!(waiting.contains("another machine"), "{waiting}");
        let stopped = limit_message(&b, Some("vapula run --"), "cargo build");
        assert!(stopped.contains("30 GB memory limit"), "{stopped}");
        assert!(stopped.contains("vapula run -- cargo build"), "{stopped}");
    }

    #[test]
    fn a_job_needs_room_under_the_shared_limit_and_never_starts_without_it() {
        assert_eq!(admit_shared(4.0, 4.0, 0.0, 60.0), Admit::Start);
        assert_eq!(admit_shared(3.9, 4.0, 59.0, 60.0), Admit::Wait);
        assert_eq!(admit_shared(3.9, 4.0, 60.0, 60.0), Admit::Refuse);
        assert_eq!(admit_shared(-2.0, 4.0, 60.0, 60.0), Admit::Refuse);
        assert_eq!(Admit::Start.max(Admit::Refuse), Admit::Refuse);
        let limit = shared::Limit { gb: 20.0, reason: "a game runs".into() };
        let look = shared::Look { limit, sessions: 15.5, jobs: 2.25 };
        let refused = shared_refused_message(&look, 4.0, 60.0, Some("vapula run --"), "make");
        for part in ["20 GB while a game runs", "hold 15.5 GB", "jobs 2.2 GB", "needs 4 GB", "vapula run -- make", "did not run"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }

    #[test]
    fn a_compound_command_goes_to_the_pool_whole() {
        let b = builds();
        let refused = refused_message(&b, &memory(5.0, 0.0), Some("vapula run --"), "touch ran && cargo build");
        assert!(refused.contains("vapula run -- sh -c 'touch ran && cargo build'"), "{refused}");
        let quoted = limit_message(&b, Some("vapula run --"), "echo 'a b' ; make");
        assert!(quoted.contains(r"vapula run -- sh -c 'echo '\''a b'\'' ; make'"), "{quoted}");
        let long = limit_message(&b, Some("vapula run --"), "make\nmake install");
        assert!(long.contains("through: vapula run -- sh -c '<the command>'"), "{long}");
    }

    #[test]
    fn an_absolute_path_to_a_repository_script_matches_its_signature() {
        let mut config = Config::defaults(16);
        config.builds = Builds { signatures: vec!["tools/validate".to_string()], ..builds() };
        let root = Path::new("/repo");
        for command in ["/repo/tools/validate", "./tools/validate --fast", "tools/validate"] {
            assert_eq!(classify(command, &config, Some(root)), Kind::Build { checked: true }, "{command}");
        }
        assert_eq!(classify("/elsewhere/tools/validate", &config, Some(root)), Kind::NotBuild);
    }

    struct Fake(Vec<(u32, u32, &'static str, &'static str, &'static str)>);

    impl Procs for Fake {
        fn pids(&self) -> Vec<u32> {
            self.0.iter().map(|p| p.0).collect()
        }
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.iter().find(|p| p.0 == pid).map(|p| p.1)
        }
        fn name(&self, pid: u32) -> Option<String> {
            self.0.iter().find(|p| p.0 == pid).map(|p| p.2.to_string())
        }
        fn args(&self, pid: u32) -> Vec<String> {
            self.0.iter().find(|p| p.0 == pid).map(|p| p.3.split(' ').map(String::from).collect()).unwrap_or_default()
        }
        fn cgroup(&self, pid: u32) -> Option<String> {
            self.0.iter().find(|p| p.0 == pid).map(|p| p.4.to_string())
        }
    }

    const AGENT: &str = "/orca_ptys_x.slice/session.scope";

    fn agent(cgroup: &str) -> bool {
        cgroup.starts_with("/orca_ptys_") || cgroup.starts_with("/agents.slice")
    }

    #[test]
    fn a_build_started_by_a_script_moves_with_its_children_but_not_the_script() {
        let procs = Fake(vec![
            (10, 1, "claude", "claude", AGENT),
            (11, 10, "zsh", "zsh -c ./chk.sh", AGENT),
            (12, 11, "chk.sh", "bash ./chk.sh", AGENT),
            (13, 12, "flock", "flock /tmp/l bash -c cargo", AGENT),
            (14, 13, "bash", "bash -c cargo test", AGENT),
            (15, 14, "cargo", "cargo test -p lithium", AGENT),
            (16, 15, "rustc", "rustc --crate-name a", AGENT),
            (17, 15, "lithium-1234", "target/debug/deps/lithium-1234", AGENT),
        ]);
        let moves = plan_moves(&procs, &builds(), &agent);
        assert_eq!(moves, [Move { root: 15, root_name: "cargo".into(), pids: vec![15, 16, 17] }]);
    }

    #[test]
    fn build_servers_match_by_argument_and_long_names_by_their_first_15_bytes() {
        let procs = Fake(vec![
            (20, 1, "dotnet", "dotnet /usr/lib/dotnet/sdk/8/Roslyn/bincore/VBCSCompiler.dll -pipename:x", AGENT),
            (21, 1, "dotnet", "dotnet run --project Game", AGENT),
            (22, 1, "java", "java -cp g.jar org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.5", AGENT),
            (23, 1, "VBCSCompiler", "VBCSCompiler", AGENT),
        ]);
        let roots: Vec<u32> = plan_moves(&procs, &builds(), &agent).iter().map(|m| m.root).collect();
        assert_eq!(roots, [20, 22, 23]);
    }

    #[test]
    fn language_servers_owner_programs_and_other_slices_are_never_moved() {
        let procs = Fake(vec![
            (30, 1, "rust-analyzer", "rust-analyzer", AGENT),
            (31, 30, "cargo", "cargo check --workspace", AGENT),
            (32, 31, "rustc", "rustc", AGENT),
            (40, 1, "godot", "godot --headless", AGENT),
            (41, 40, "dotnet", "dotnet build Game.csproj", AGENT),
            (50, 1, "cargo", "cargo build", "/app.slice/app-ptyxis.scope"),
            (60, 1, "cargo", "cargo build", "/builds.slice/loadgate-build-1.scope"),
            (61, 60, "rustc", "rustc", "/builds.slice/loadgate-build-1.scope"),
            (62, 60, "rustc", "rustc", AGENT),
        ]);
        let moves = plan_moves(&procs, &builds(), &agent);
        assert_eq!(moves, [Move { root: 60, root_name: "cargo".into(), pids: vec![62] }], "{moves:?}");
    }
}
