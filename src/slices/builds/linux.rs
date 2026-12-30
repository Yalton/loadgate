//! The Linux host of the builds slice: free memory from /proc, limits on a
//! systemd user slice, and a transient scope per build started with
//! `systemd-run --user --scope`.

use super::{Ended, Host, Memory, RunWatch, Scoped};
use crate::config::Builds;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::{slice_path, work_slice, GB};
const PAGE: u64 = 4096;
const SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// `MemAvailable` from /proc/meminfo, in bytes.
pub fn parse_available(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|line| line.starts_with("MemAvailable:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// `some avg10` from /proc/pressure/memory, in percent.
pub fn parse_pressure(pressure: &str) -> Option<f64> {
    let line = pressure.lines().find(|line| line.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// True when the cgroup in /proc/self/cgroup lies inside `slice`.
pub fn cgroup_in_slice(proc_self_cgroup: &str, slice: &str) -> bool {
    proc_self_cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .any(|path| path.split('/').any(|part| part == slice))
}

/// Bytes for a size in GB, rounded down to whole pages as the kernel keeps
/// them, so a value read back compares equal.
fn bytes(gb: f64) -> u64 {
    ((gb * GB) as u64 / PAGE) * PAGE
}

/// The (cgroup file, systemd property, wanted value) triples for the limits;
/// None means no limit (`max` in the file, `infinity` for systemd). There is
/// never a MemoryHigh: below MemoryMax the kernel would throttle a build
/// instead of stopping it, and with little swap it crawls for hours. It is
/// kept here so a MemoryHigh left from an older setup is taken off.
fn wanted(builds: &Builds) -> [(&'static str, &'static str, Option<u64>); 3] {
    [
        ("memory.max", "MemoryMax", builds.memory_max_gb.map(bytes)),
        ("memory.high", "MemoryHigh", None),
        ("memory.swap.max", "MemorySwapMax", builds.swap_max_gb.map(bytes)),
    ]
}

fn read_limit(text: &str) -> Option<Option<u64>> {
    match text.trim() {
        "max" => Some(None),
        number => number.parse().ok().map(Some),
    }
}

/// The `Property=value` assignments that differ from what `dir` shows.
/// With no directory (the slice is not running) every limit is set.
pub fn assignments(dir: Option<&Path>, builds: &Builds) -> Vec<String> {
    wanted(builds)
        .into_iter()
        .filter(|(file, _, value)| {
            let current = dir.and_then(|dir| std::fs::read_to_string(dir.join(file)).ok());
            current.as_deref().and_then(read_limit) != Some(*value)
        })
        .map(|(_, property, value)| match value {
            Some(bytes) => format!("{property}={bytes}"),
            None => format!("{property}=infinity"),
        })
        .collect()
}

/// Why the kernel does not show the memory limit on `dir`, after systemd
/// accepted it; None when memory.max reads the configured value. systemd
/// takes MemoryMax even where the user manager has no memory controller,
/// and then nothing enforces it, so success is read back from the cgroup.
pub fn limit_missing(dir: &Path, builds: &Builds) -> Option<String> {
    let wanted = builds.memory_max_gb.map(bytes);
    let file = dir.join("memory.max");
    match std::fs::read_to_string(&file) {
        Ok(text) if read_limit(&text) == Some(wanted) => None,
        Ok(text) => Some(format!("{} reads {} after setting MemoryMax", file.display(), text.trim())),
        Err(_) => Some(format!(
            "{} does not exist, so no memory limit applies; the systemd user manager has no memory controller (see docs/design.md section \"Builds slice\")",
            file.display()
        )),
    }
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|err| format!("cannot run systemctl: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("systemctl {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim()))
    }
}

fn set_properties(slice: &str, assignments: &[String]) -> Result<(), String> {
    if assignments.is_empty() {
        return Ok(());
    }
    let mut args = vec!["set-property", "--runtime", slice];
    args.extend(assignments.iter().map(String::as_str));
    systemctl(&args)
}

/// For the slice watcher: put back limits that differ on a running builds
/// slice. Returns what it did, for the watcher's log.
pub fn keep_slice(builds: &Builds) -> Option<String> {
    if !builds.enabled() {
        return None;
    }
    let dir = crate::slices::locate().ok()?.join(&builds.slice);
    if !dir.is_dir() {
        return None;
    }
    let changes = assignments(Some(&dir), builds);
    if changes.is_empty() {
        return None;
    }
    Some(match set_properties(&builds.slice, &changes) {
        Err(err) => format!("{}: {} failed: {err}", builds.slice, changes.join(" ")),
        Ok(()) => match limit_missing(&dir, builds) {
            None => format!("{}: {}", builds.slice, changes.join(" ")),
            Some(missing) => format!("{}: {} failed: {missing}", builds.slice, changes.join(" ")),
        },
    })
}

pub struct Linux {
    /// The user manager's cgroup directory; None without cgroup v2 and a
    /// systemd user manager, where only the memory check applies.
    manager: Option<PathBuf>,
}

impl Linux {
    pub fn new() -> Option<Linux> {
        Some(Linux { manager: crate::slices::locate().ok() })
    }

    fn manager(&self) -> Result<&Path, String> {
        self.manager
            .as_deref()
            .ok_or_else(|| "no systemd user manager with cgroup v2 was found".to_string())
    }
}

fn micros() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros())
        .unwrap_or(0)
}

/// A unit name nobody else uses: this process and the time.
fn unit_name() -> String {
    format!("loadgate-build-{}-{}.scope", std::process::id(), micros())
}

/// A pipe whose write end the child inherits and whose read end it does not.
fn start_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills two descriptors on success; each is then owned once.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// The `systemd-run` command line that runs `program` in `unit` inside
/// `slice`, through `loadgate scope-started FD`. systemd 254 and later
/// expand `$VAR` in the command line unless told not to, which would change
/// the command; an older systemd rejects the option and the build runs
/// outside the slice. There is no `--collect`: a scope the kernel stopped for
/// memory stays as failed with result `oom-kill` until `RunWatch::finish`
/// has read it and reset it.
fn scope_command(slice: &str, unit: &str, exe: &Path, fd: i32, program: &[OsString], properties: &[String]) -> Vec<OsString> {
    let mut line: Vec<OsString> = ["systemd-run", "--user", "--scope", "--quiet", "--expand-environment=no"]
        .iter()
        .map(Into::into)
        .collect();
    line.push(format!("--slice={slice}").into());
    line.push(format!("--unit={unit}").into());
    line.extend(properties.iter().map(|property| format!("--property={property}").into()));
    line.push("--".into());
    line.push(exe.into());
    line.extend(["scope-started".into(), fd.to_string().into(), "--".into()]);
    line.extend(program.iter().cloned());
    line
}

impl Host for Linux {
    fn memory(&self) -> Memory {
        Memory {
            available: std::fs::read_to_string("/proc/meminfo").ok().as_deref().and_then(parse_available),
            pressure: std::fs::read_to_string("/proc/pressure/memory").ok().as_deref().and_then(parse_pressure),
        }
    }

    fn in_slice(&self, slice: &str) -> bool {
        std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|text| cgroup_in_slice(&text, slice))
    }

    fn prepare_slice(&self, builds: &Builds) -> Result<(), String> {
        let dir = self.manager()?.join(&builds.slice);
        let running = dir.is_dir();
        set_properties(&builds.slice, &assignments(running.then_some(dir.as_path()), builds))?;
        let work = work_slice(&builds.slice);
        if !slice_path(self.manager()?, &work).is_dir() {
            // Start it empty, and the slice around it with it, so the slice
            // watcher sees it before the first build: `loadgate reserve`
            // waits for its quota.
            systemctl(&["start", &work])?;
        }
        match limit_missing(&dir, builds) {
            None => Ok(()),
            Some(missing) => Err(format!("the builds slice has no memory limit: {missing}")),
        }
    }

    fn spawn(&self, slice: &str, program: &[OsString], properties: &[String]) -> Result<Scoped, String> {
        use std::os::fd::AsRawFd;
        let manager = self.manager()?.to_path_buf();
        let exe = std::env::current_exe().map_err(|err| format!("cannot find loadgate itself: {err}"))?;
        let (read, write) = start_pipe().ok_or("cannot make a pipe")?;
        let unit = unit_name();
        let line = scope_command(slice, &unit, &exe, write.as_raw_fd(), program, properties);
        let mut command = Command::new(&line[0]);
        command.args(&line[1..]);
        let mut child = command.spawn().map_err(|err| format!("cannot start systemd-run: {err}"))?;
        // Only the child may hold the write end, so the read below ends
        // when the child writes or exits without writing.
        drop(write);
        let mut byte = [0u8; 1];
        let started = std::fs::File::from(read).read(&mut byte).is_ok_and(|count| count == 1);
        if !started {
            let status = child.wait().map(|status| status.to_string()).unwrap_or_default();
            return Err(format!("systemd-run did not start the scope ({status})"));
        }
        let dir = slice_path(&manager, slice).join(&unit);
        Ok(Scoped {
            child,
            watch: Box::new(Sampler::start(dir, unit)),
        })
    }
}

/// Samples the scope's memory peak, and whether the kernel killed a process
/// in it for memory, while the build runs. The scope goes away soon after
/// its last process, so the values are read while it lives.
struct Sampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    oom: Arc<AtomicBool>,
    dir: PathBuf,
    unit: String,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn read_peak(dir: &Path) -> Option<u64> {
    ["memory.peak", "memory.current"]
        .iter()
        .find_map(|file| std::fs::read_to_string(dir.join(file)).ok())
        .and_then(|text| text.trim().parse().ok())
}

/// `oom_kill` from a cgroup's memory.events.
pub fn parse_oom_kills(events: &str) -> Option<u64> {
    let line = events.lines().find(|line| line.starts_with("oom_kill "))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn read_oom(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("memory.events"))
        .ok()
        .as_deref()
        .and_then(parse_oom_kills)
        .is_some_and(|kills| kills > 0)
}

/// Whether systemd ended `unit` with result `oom-kill`. A killed build's
/// process can exit a moment before systemd has handled the kernel's
/// event, so this waits up to two seconds for the unit to stop. A failed
/// unit is reset so it does not stay listed.
fn unit_was_oom_killed(unit: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let shown = Command::new("systemctl")
            .args(["--user", "show", "--property=ActiveState,Result", unit])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let value = |key: &str| shown.lines().find_map(|line| line.strip_prefix(key)).unwrap_or("").to_string();
        let (state, result) = (value("ActiveState="), value("Result="));
        if state == "failed" {
            let _ = systemctl(&["reset-failed", unit]);
            return result == "oom-kill";
        }
        if state == "inactive" || state.is_empty() || std::time::Instant::now() >= deadline {
            return result == "oom-kill";
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Sampler {
    fn start(dir: PathBuf, unit: String) -> Sampler {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let oom = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, peak, oom, dir) = (stop.clone(), peak.clone(), oom.clone(), dir.clone());
            std::thread::Builder::new()
                .name("loadgate-peak".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(bytes) = read_peak(&dir) {
                            peak.fetch_max(bytes, Ordering::Relaxed);
                        }
                        if read_oom(&dir) {
                            oom.store(true, Ordering::Relaxed);
                        }
                        std::thread::sleep(SAMPLE_EVERY);
                    }
                })
                .ok()
        };
        Sampler { stop, peak, oom, dir, unit, thread }
    }
}

impl RunWatch for Sampler {
    fn finish(mut self: Box<Self>, code: i32) -> Ended {
        if let Some(bytes) = read_peak(&self.dir) {
            self.peak.fetch_max(bytes, Ordering::Relaxed);
        }
        if read_oom(&self.dir) {
            self.oom.store(true, Ordering::Relaxed);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // A build that exited normally needs no second look; one ended by a
        // signal (exit code above 128) may be one the sampler missed.
        let out_of_memory = self.oom.load(Ordering::Relaxed) || (code > 128 && unit_was_oom_killed(&self.unit));
        if out_of_memory {
            // Clear the failed unit even when the sampler saw the kill.
            let _ = systemctl(&["reset-failed", &self.unit]);
        }
        Ended {
            peak: Some(self.peak.load(Ordering::Relaxed)).filter(|&bytes| bytes > 0),
            out_of_memory,
        }
    }
}

/// The processes in the agent slices, listed from their cgroups once per
/// round, so the cost follows the agents' processes rather than all of
/// /proc; names and parents (of any process) and cgroups are read from
/// /proc when first asked for.
pub struct ProcFs {
    /// The user manager's cgroup directory.
    dir: PathBuf,
    /// The agent slices directly under it.
    agent_slices: Vec<String>,
    /// The user manager's cgroup path as /proc/PID/cgroup shows it.
    manager: String,
    stats: std::cell::RefCell<StatCache>,
}

/// How long a process counts as new: its name and parent are read again
/// every round until then, since a new process usually execs its program
/// (a shell becoming cargo) a moment after it starts. Older processes are
/// read again this often only, which keeps a round cheap with hundreds of
/// agent processes. A process that execs into a build later is caught
/// within this time; exec has freed what it used before.
const SETTLED: Duration = Duration::from_secs(5);
/// Entries not used for this long are dropped.
const FORGET: Duration = Duration::from_secs(60);

struct Seen {
    stat: Option<(u32, String)>,
    first: std::time::Instant,
    read: std::time::Instant,
    used: std::time::Instant,
}

/// Names and parents read from /proc/PID/stat, kept from round to round.
#[derive(Default)]
pub struct StatCache {
    seen: std::collections::HashMap<u32, Seen>,
}

impl StatCache {
    fn get(&mut self, pid: u32) -> Option<(u32, String)> {
        let now = std::time::Instant::now();
        let read = || std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().as_deref().and_then(parse_stat);
        let seen = self.seen.entry(pid).or_insert_with(|| Seen { stat: read(), first: now, read: now, used: now });
        let new = now.duration_since(seen.first) < SETTLED;
        if (new || now.duration_since(seen.read) >= SETTLED) && seen.read != now {
            seen.stat = read();
            seen.read = now;
        }
        seen.used = now;
        seen.stat.clone()
    }

    fn forget_old(&mut self) {
        let now = std::time::Instant::now();
        self.seen.retain(|_, seen| now.duration_since(seen.used) < FORGET && seen.stat.is_some());
    }
}

/// Parent and name from /proc/PID/stat: `PID (NAME) STATE PPID ...`. The
/// name may hold spaces and parentheses, so it ends at the last `)`.
pub fn parse_stat(stat: &str) -> Option<(u32, String)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat.get(open + 1..close)?.to_string();
    let mut rest = stat.get(close + 1..)?.split_whitespace();
    let _state = rest.next()?;
    Some((rest.next()?.parse().ok()?, name))
}

impl ProcFs {
    pub fn new(dir: &Path, in_agent_slice: &dyn Fn(&str) -> bool, cache: StatCache) -> Option<ProcFs> {
        let manager = dir.strip_prefix("/sys/fs/cgroup").ok()?.to_str()?;
        let agent_slices = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| in_agent_slice(&format!("/{name}")))
            .collect();
        Some(ProcFs {
            dir: dir.to_path_buf(),
            agent_slices,
            manager: format!("/{}", manager.trim_start_matches('/')),
            stats: std::cell::RefCell::new(cache),
        })
    }

    /// The cache, to keep for the next round.
    pub fn into_cache(self) -> StatCache {
        let mut cache = self.stats.into_inner();
        cache.forget_old();
        cache
    }

    fn stat(&self, pid: u32) -> Option<(u32, String)> {
        self.stats.borrow_mut().get(pid)
    }
}

impl super::Procs for ProcFs {
    fn pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        let mut pending: Vec<PathBuf> = self.agent_slices.iter().map(|name| self.dir.join(name)).collect();
        while let Some(dir) = pending.pop() {
            if let Ok(text) = std::fs::read_to_string(dir.join("cgroup.procs")) {
                pids.extend(text.lines().filter_map(|line| line.trim().parse::<u32>().ok()));
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                // The file type from the directory entry: no stat per file.
                pending.extend(
                    entries
                        .flatten()
                        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                        .map(|entry| entry.path()),
                );
            }
        }
        pids
    }

    fn parent(&self, pid: u32) -> Option<u32> {
        self.stat(pid).map(|(parent, _)| parent)
    }

    fn name(&self, pid: u32) -> Option<String> {
        self.stat(pid).map(|(_, name)| name)
    }

    fn args(&self, pid: u32) -> Vec<String> {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|bytes| {
                bytes
                    .split(|&byte| byte == 0)
                    .filter(|arg| !arg.is_empty())
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn cgroup(&self, pid: u32) -> Option<String> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
        let inside = path.strip_prefix(&self.manager)?;
        inside.starts_with('/').then(|| inside.to_string())
    }
}

/// The `busctl` call that makes a scope named `unit` in `slice` and moves
/// `pids` into it: systemd's StartTransientUnit with a PIDs property, so
/// systemd owns the move and the new scope, as for `systemd-run --scope`.
/// The scope is collected even when it failed: nobody waits to read it.
pub fn move_command(unit: &str, slice: &str, description: &str, pids: &[u32]) -> Vec<String> {
    let mut line: Vec<String> = [
        "busctl",
        "--user",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
    ]
    .iter()
    .map(|word| word.to_string())
    .collect();
    line.extend([unit.to_string(), "fail".to_string(), "4".to_string()]);
    line.extend(["Slice", "s", slice].iter().map(|word| word.to_string()));
    line.extend(["Description", "s", description].iter().map(|word| word.to_string()));
    line.extend(["CollectMode", "s", "inactive-or-failed"].iter().map(|word| word.to_string()));
    line.extend(["PIDs".to_string(), "au".to_string(), pids.len().to_string()]);
    line.extend(pids.iter().map(u32::to_string));
    line.push("0".to_string());
    line
}

fn run_move(unit: &str, slice: &str, description: &str, pids: &[u32]) -> Result<(), String> {
    let line = move_command(unit, slice, description, pids);
    let output = Command::new(&line[0])
        .args(&line[1..])
        .output()
        .map_err(|err| format!("cannot run busctl: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// The groups `move_builds` would move now, reading /proc through `cache`.
pub fn find_builds(builds: &Builds, in_agent_slice: &dyn Fn(&str) -> bool, cache: &mut StatCache) -> Vec<super::Move> {
    let Ok(manager) = crate::slices::locate() else { return Vec::new() };
    let Some(procs) = ProcFs::new(&manager, in_agent_slice, std::mem::take(cache)) else { return Vec::new() };
    let moves = super::plan_moves(&procs, builds, in_agent_slice);
    *cache = procs.into_cache();
    moves
}

/// One round of moving: find build processes in agent slices and move each
/// group into a new scope in the builds slice. A process that ended in the
/// meantime makes systemd refuse the whole group, so a refused group is
/// tried again with the processes still alive. Returns a line per group.
pub fn move_builds(builds: &Builds, in_agent_slice: &dyn Fn(&str) -> bool, cache: &mut StatCache) -> Vec<String> {
    let mut lines = Vec::new();
    let work = work_slice(&builds.slice);
    for group in find_builds(builds, in_agent_slice, cache) {
        let unit = format!("loadgate-moved-{}-{}.scope", group.root, micros());
        let description = format!("Build moved by loadgate: {} ({})", group.root_name, group.root);
        let mut result = run_move(&unit, &work, &description, &group.pids);
        if result.is_err() {
            let alive: Vec<u32> = group.pids.iter().copied().filter(|pid| Path::new(&format!("/proc/{pid}")).exists()).collect();
            if !alive.is_empty() && alive != group.pids {
                result = run_move(&unit, &work, &description, &alive);
            }
        }
        lines.push(match result {
            Ok(()) => format!(
                "moved {} ({}) and {} more into {}",
                group.root_name,
                group.root,
                group.pids.len().saturating_sub(1),
                work
            ),
            Err(err) => format!("could not move {} ({}): {err}", group.root_name, group.root),
        });
    }
    lines
}

/// `loadgate scope-started FD -- PROGRAM ARGS...`, see `super::scope_started`.
pub fn scope_started(args: &[String]) -> u8 {
    let (fd, program) = match args {
        [fd, separator, program @ ..] if separator == "--" && !program.is_empty() => (fd, program),
        _ => {
            eprintln!("loadgate scope-started: expected FD -- PROGRAM [ARG...]");
            return 2;
        }
    };
    if let Ok(fd) = fd.parse::<i32>() {
        if fd > 2 {
            // SAFETY: the meter passed this descriptor for this one write.
            let mut pipe = unsafe { std::fs::File::from_raw_fd(fd) };
            let _ = pipe.write_all(b"1");
        }
    }
    let err = Command::new(&program[0]).args(&program[1..]).exec();
    eprintln!("loadgate scope-started: cannot run {}: {err}", program[0]);
    127
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_host_reads_available_memory_and_pressure() {
        let meminfo = "MemTotal:       65536000 kB\nMemFree:  100 kB\nMemAvailable:   12582912 kB\n";
        assert_eq!(parse_available(meminfo), Some(12 * 1024 * 1024 * 1024));
        assert_eq!(parse_available("MemTotal: 1 kB\n"), None);
        let pressure = "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\nfull avg10=1.00 avg60=0.00 avg300=0.00 total=1\n";
        assert_eq!(parse_pressure(pressure), Some(12.5));
        assert_eq!(parse_pressure(""), None);
    }

    #[test]
    fn builds_host_knows_when_it_already_runs_in_the_slice() {
        let inside = "0::/user.slice/user-1000.slice/user@1000.service/builds.slice/loadgate-build-1-2.scope\n";
        let outside = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/run-1.scope\n";
        assert!(cgroup_in_slice(inside, "builds.slice"));
        assert!(!cgroup_in_slice(outside, "builds.slice"));
        assert!(!cgroup_in_slice("0::/user.slice/xbuilds.slice/a.scope\n", "builds.slice"));
    }

    #[test]
    fn builds_host_sets_only_the_limits_that_differ() {
        let builds = Builds {
            memory_max_gb: Some(30.0),
            swap_max_gb: Some(2.0),
            ..Builds::default()
        };
        assert_eq!(
            assignments(None, &builds),
            ["MemoryMax=32212254720", "MemoryHigh=infinity", "MemorySwapMax=2147483648"]
        );
        let dir = std::env::temp_dir().join(format!("loadgate-builds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.max"), "32212254720\n").unwrap();
        // A MemoryHigh left from an older setup is taken off.
        std::fs::write(dir.join("memory.high"), "25769803776\n").unwrap();
        std::fs::write(dir.join("memory.swap.max"), "2147483648\n").unwrap();
        assert_eq!(assignments(Some(&dir), &builds), ["MemoryHigh=infinity"]);
        std::fs::write(dir.join("memory.high"), "max\n").unwrap();
        let unlimited = Builds { swap_max_gb: None, ..builds };
        assert_eq!(assignments(Some(&dir), &unlimited), ["MemorySwapMax=infinity"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_host_reports_a_limit_the_kernel_does_not_show() {
        let builds = Builds { memory_max_gb: Some(30.0), ..Builds::default() };
        let dir = std::env::temp_dir().join(format!("loadgate-builds-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // No memory controller: systemd took MemoryMax, but there is no file.
        let missing = limit_missing(&dir, &builds).expect("a missing memory.max is a failure");
        assert!(missing.contains("does not exist") && missing.contains("memory controller"), "{missing}");
        std::fs::write(dir.join("memory.max"), "max\n").unwrap();
        assert!(limit_missing(&dir, &builds).unwrap().contains("reads max"));
        std::fs::write(dir.join("memory.max"), "32212254720\n").unwrap();
        assert_eq!(limit_missing(&dir, &builds), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_host_scope_command_keeps_the_script_unexpanded() {
        let script = "echo \"$ORIGIN\" ${HOME:+x}";
        let program: Vec<OsString> = ["/bin/sh", "-c", script].iter().map(Into::into).collect();
        let properties = ["CPUQuota=400%".to_string()];
        let line = scope_command("builds-work.slice", "u.scope", Path::new("/bin/loadgate"), 5, &program, &properties);
        let words: Vec<String> = line.iter().map(|word| word.to_string_lossy().into_owned()).collect();
        assert!(words.contains(&"--expand-environment=no".to_string()));
        assert!(words.contains(&"--slice=builds-work.slice".to_string()) && words.contains(&"--unit=u.scope".to_string()));
        assert!(words.contains(&"--property=CPUQuota=400%".to_string()), "{words:?}");
        assert!(!words.contains(&"--collect".to_string()), "the oom-kill result must outlive the scope");
        assert_eq!(&words[words.len() - 7..], ["/bin/loadgate", "scope-started", "5", "--", "/bin/sh", "-c", script]);
    }

    #[test]
    fn builds_host_reads_the_oom_kill_count() {
        let events = "low 0\nhigh 0\nmax 12\noom 1\noom_kill 1\noom_group_kill 0\n";
        assert_eq!(parse_oom_kills(events), Some(1));
        assert_eq!(parse_oom_kills("low 0\n"), None);
    }

    #[test]
    fn builds_host_sizes_are_whole_pages() {
        assert_eq!(bytes(0.1) % PAGE, 0);
        assert_eq!(bytes(30.0), 30 * 1024 * 1024 * 1024);
    }

    #[test]
    fn builds_host_reads_parent_and_name_from_stat() {
        assert_eq!(parse_stat("42 (cargo) S 7 42 7 0"), Some((7, "cargo".to_string())));
        assert_eq!(parse_stat("43 (a b) (c)) R 9 1"), Some((9, "a b) (c)".to_string())));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn builds_host_keeps_names_between_rounds_and_forgets_ended_processes() {
        let mut cache = StatCache::default();
        let me = std::process::id();
        let (parent, name) = cache.get(me).expect("this process");
        assert_eq!(parent, std::os::unix::process::parent_id());
        assert!(!name.is_empty());
        assert_eq!(cache.get(u32::MAX - 1), None);
        cache.forget_old();
        assert!(cache.seen.contains_key(&me) && !cache.seen.contains_key(&(u32::MAX - 1)));
    }

    #[test]
    fn builds_host_moves_a_group_through_start_transient_unit() {
        let line = move_command("u.scope", "builds.slice", "Build moved", &[15, 16]);
        assert_eq!(&line[6..11], ["StartTransientUnit", "ssa(sv)a(sa(sv))", "u.scope", "fail", "4"]);
        assert_eq!(&line[line.len() - 6..], ["PIDs", "au", "2", "15", "16", "0"]);
        assert!(line.windows(3).any(|w| w == ["Slice", "s", "builds.slice"]));
    }
}
