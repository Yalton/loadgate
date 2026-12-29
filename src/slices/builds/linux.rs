//! The Linux host of the builds slice: free memory from /proc, limits on a
//! systemd user slice, and a transient scope per build started with
//! `systemd-run --user --scope`.

use super::{Host, Memory, PeakWatch, Scoped};
use crate::config::Builds;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::GB;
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
/// None means no limit (`max` in the file, `infinity` for systemd).
fn wanted(builds: &Builds) -> [(&'static str, &'static str, Option<u64>); 3] {
    [
        ("memory.max", "MemoryMax", builds.memory_max_gb.map(bytes)),
        ("memory.high", "MemoryHigh", builds.memory_high_gb.map(bytes)),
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

fn set_properties(slice: &str, assignments: &[String]) -> Result<(), String> {
    if assignments.is_empty() {
        return Ok(());
    }
    let output = Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", slice])
        .args(assignments)
        .output()
        .map_err(|err| format!("cannot run systemctl: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl set-property {slice} {}: {}",
            assignments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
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
        Ok(()) => format!("{}: {}", builds.slice, changes.join(" ")),
        Err(err) => format!("{}: {} failed: {err}", builds.slice, changes.join(" ")),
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

/// A unit name nobody else uses: this process and the time.
fn unit_name() -> String {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros())
        .unwrap_or(0);
    format!("loadgate-build-{}-{micros}.scope", std::process::id())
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

/// The `systemd-run` command line that runs `shell -c script` in `unit`
/// inside the builds slice, through `loadgate scope-started FD`. systemd 254
/// and later expand `$VAR` in the command line unless told not to, which
/// would change the command; an older systemd rejects the option and the
/// build runs outside the slice.
fn scope_command(builds: &Builds, unit: &str, exe: &Path, fd: i32, shell: &OsStr, script: &str) -> Vec<std::ffi::OsString> {
    let mut line: Vec<std::ffi::OsString> = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--expand-environment=no"]
        .iter()
        .map(Into::into)
        .collect();
    line.push(format!("--slice={}", builds.slice).into());
    line.push(format!("--unit={unit}").into());
    line.push("--".into());
    line.push(exe.into());
    line.extend(["scope-started".into(), fd.to_string().into(), "--".into()]);
    line.extend([shell.into(), "-c".into(), script.into()]);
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
        let dir = dir.is_dir().then_some(dir.as_path());
        set_properties(&builds.slice, &assignments(dir, builds))
    }

    fn spawn(&self, builds: &Builds, shell: &OsStr, script: &str) -> Result<Scoped, String> {
        use std::os::fd::AsRawFd;
        let manager = self.manager()?.to_path_buf();
        let exe = std::env::current_exe().map_err(|err| format!("cannot find loadgate itself: {err}"))?;
        let (read, write) = start_pipe().ok_or("cannot make a pipe")?;
        let unit = unit_name();
        let line = scope_command(builds, &unit, &exe, write.as_raw_fd(), shell, script);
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
        let dir = manager.join(&builds.slice).join(&unit);
        Ok(Scoped {
            child,
            peak: Box::new(Sampler::start(dir)),
        })
    }
}

/// Samples the scope's memory peak while the build runs. The scope goes
/// away soon after its last process, so the value is read while it lives.
struct Sampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    dir: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn read_peak(dir: &Path) -> Option<u64> {
    ["memory.peak", "memory.current"]
        .iter()
        .find_map(|file| std::fs::read_to_string(dir.join(file)).ok())
        .and_then(|text| text.trim().parse().ok())
}

impl Sampler {
    fn start(dir: PathBuf) -> Sampler {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let thread = {
            let (stop, peak, dir) = (stop.clone(), peak.clone(), dir.clone());
            std::thread::Builder::new()
                .name("loadgate-peak".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(bytes) = read_peak(&dir) {
                            peak.fetch_max(bytes, Ordering::Relaxed);
                        }
                        std::thread::sleep(SAMPLE_EVERY);
                    }
                })
                .ok()
        };
        Sampler { stop, peak, dir, thread }
    }
}

impl PeakWatch for Sampler {
    fn finish(mut self: Box<Self>) -> Option<u64> {
        if let Some(bytes) = read_peak(&self.dir) {
            self.peak.fetch_max(bytes, Ordering::Relaxed);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        Some(self.peak.load(Ordering::Relaxed)).filter(|&bytes| bytes > 0)
    }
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
            memory_high_gb: Some(24.0),
            swap_max_gb: Some(2.0),
            ..Builds::default()
        };
        assert_eq!(
            assignments(None, &builds),
            ["MemoryMax=32212254720", "MemoryHigh=25769803776", "MemorySwapMax=2147483648"]
        );
        let dir = std::env::temp_dir().join(format!("loadgate-builds-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.max"), "32212254720\n").unwrap();
        std::fs::write(dir.join("memory.high"), "max\n").unwrap();
        std::fs::write(dir.join("memory.swap.max"), "2147483648\n").unwrap();
        assert_eq!(assignments(Some(&dir), &builds), ["MemoryHigh=25769803776"]);
        let unlimited = Builds { memory_high_gb: None, swap_max_gb: None, ..builds };
        assert_eq!(assignments(Some(&dir), &unlimited), ["MemorySwapMax=infinity"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn builds_host_scope_command_keeps_the_script_unexpanded() {
        let script = "echo \"$ORIGIN\" ${HOME:+x}";
        let line = scope_command(&Builds::default(), "u.scope", Path::new("/bin/loadgate"), 5, OsStr::new("/bin/sh"), script);
        let words: Vec<String> = line.iter().map(|word| word.to_string_lossy().into_owned()).collect();
        assert!(words.contains(&"--expand-environment=no".to_string()));
        assert!(words.contains(&"--slice=builds.slice".to_string()) && words.contains(&"--unit=u.scope".to_string()));
        assert_eq!(&words[words.len() - 7..], ["/bin/loadgate", "scope-started", "5", "--", "/bin/sh", "-c", script]);
    }

    #[test]
    fn builds_host_sizes_are_whole_pages() {
        assert_eq!(bytes(0.1) % PAGE, 0);
        assert_eq!(bytes(30.0), 30 * 1024 * 1024 * 1024);
    }
}
