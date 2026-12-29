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

use crate::config::{Builds, Config};
use crate::signature::{self, Analysis, Exempt};
use std::ffi::OsString;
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
    /// Start `program` (with its arguments) in a new scope inside the
    /// slice, with the extra systemd `properties` on the scope. Err: the
    /// scope could not be made and nothing was run.
    fn spawn(&self, builds: &Builds, program: &[OsString], properties: &[String]) -> Result<Scoped, String>;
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
fn listed_as(signature: &str, listed: &str) -> bool {
    signature == listed || signature.strip_prefix(listed).is_some_and(|rest| rest.starts_with(' '))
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        Some(offload) => format!("run it on the compute pool: {offload} {command}"),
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
        "loadgate: build not started: memory is low ({}; a build needs at least {} GB) after waiting {} s. \
         Wait and try again, or {}.",
        describe(memory),
        builds.refuse_free_gb,
        builds.wait_seconds,
        elsewhere(offload, command)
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
    builds: Builds,
    checked: bool,
    offload: Option<String>,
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

/// The build plan for `command`; None when it is not a build, the builds
/// slice is off, there is no host, or this process already runs inside the
/// slice (a build started from a build).
pub fn prepare(command: &str, config: &Config) -> Option<Build> {
    if !config.builds.enabled() {
        return None;
    }
    let options = signature::Options {
        offload_command: config.offload_command.clone(),
        ..signature::Options::default()
    };
    let Kind::Build { checked } = kind(&signature::analyze(command, &options), &signatures(&config.builds)) else {
        return None;
    };
    plan(config, checked)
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
        builds: config.builds.clone(),
        checked,
        offload: config.offload_command.clone(),
    })
}

impl Build {
    /// Wait for memory as `admit` says, telling the agent on stderr that it
    /// waits. Err: refused, with the exit code to use.
    pub fn wait_for_memory(&self, command: &str) -> Result<(), u8> {
        if !self.checked {
            return Ok(());
        }
        let clock = Instant::now();
        let mut told = false;
        loop {
            let memory = self.host.memory();
            match admit(&self.builds, &memory, clock.elapsed().as_secs_f64()) {
                Admit::Start => {
                    if told {
                        eprintln!(
                            "loadgate: starting the build after waiting {:.0} s ({}).",
                            clock.elapsed().as_secs_f64(),
                            describe(&memory)
                        );
                    }
                    return Ok(());
                }
                Admit::Refuse => {
                    eprintln!("{}", refused_message(&self.builds, &memory, self.offload.as_deref(), command));
                    return Err(REFUSED);
                }
                Admit::Wait => {
                    if !told {
                        eprintln!("{}", waiting_message(&self.builds, &memory, self.offload.as_deref(), command));
                        told = true;
                    }
                    let left = (self.builds.wait_seconds - clock.elapsed().as_secs_f64()).max(0.0);
                    std::thread::sleep(Duration::from_secs_f64(self.builds.check_seconds.min(left).max(0.05)));
                }
            }
        }
    }

    /// The slice the build runs in.
    pub fn slice(&self) -> &str {
        &self.builds.slice
    }

    /// Make sure the slice exists with the configured limits.
    pub fn prepare_slice(&self) -> Result<(), String> {
        self.host.prepare_slice(&self.builds)
    }

    /// Start `program` in the slice, with extra systemd `properties` on its
    /// scope. Err: it could not be put there; the caller then runs it as
    /// before, so a broken slice never stops a build.
    pub fn spawn(&self, program: &[OsString], properties: &[String]) -> Result<Scoped, String> {
        self.host.prepare_slice(&self.builds)?;
        self.host.spawn(&self.builds, program, properties)
    }

    /// Say why the build ended when the memory limit stopped it.
    pub fn report_end(&self, ended: &Ended, command: &str) {
        if ended.out_of_memory {
            eprintln!("{}", limit_message(&self.builds, self.offload.as_deref(), command));
        }
    }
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
        let waiting = waiting_message(&b, &memory(11.0, 0.0), None, "cargo build");
        assert!(waiting.starts_with("loadgate: waiting for memory"), "{waiting}");
        assert!(waiting.contains("11.0 GB free") && waiting.contains("60 s"), "{waiting}");
        assert!(waiting.contains("another machine"), "{waiting}");
        let stopped = limit_message(&b, Some("vapula run --"), "cargo build");
        assert!(stopped.contains("30 GB memory limit"), "{stopped}");
        assert!(stopped.contains("vapula run -- cargo build"), "{stopped}");
    }
}
