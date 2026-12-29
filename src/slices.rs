//! `loadgate slices`: keep the low CPU weight, and an optional shared core
//! limit, on every systemd user slice that holds agent sessions, whatever
//! program created it and whatever it is called. See docs/design.md section
//! "Agent slices".
//!
//! Harnesses and IDEs that start agents in slices of their own bypass
//! `agents.slice`. Their slices sit directly under the user manager, beside
//! `app.slice`, and some carry a new name each time (a daemon id), so a unit
//! file or drop-in cannot reach them. A watcher can: it lists the user
//! manager's slices every few seconds and sets the configured properties
//! with `systemctl --user set-property --runtime` on each one whose name
//! matches a pattern from the configuration.
//!
//! Sibling slices cannot share one `CPUQuota`, so the shared limit is a
//! small controller: each round it splits the limit across the matching
//! slices by their recent use, so the quotas add up to at most the limit.
//! Quotas are runtime properties, so when the watcher stops the last ones
//! stay in force until the slice goes away or the machine restarts.

use crate::config::{AgentSlices, Config};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const UNIT_NAME: &str = "loadgate-slices.service";
const MARKER: &str = "# Written by `loadgate slices install`.";
const DEFAULT_INTERVAL_SECONDS: u64 = 3;

const USAGE: &str = "\
Usage: loadgate slices [status] [--json]
       loadgate slices apply [--json]
       loadgate slices watch [--interval SECONDS]
       loadgate slices install [--force]

  status    List the user slices that match [agent_slices] patterns, with
            their CPU weight and quota (the default)
  apply     Set the configured weight on every matching slice, once
  watch     Keep doing that every few seconds (default 3), and keep the
            shared limit agent_slices.max_cores when it is set
  install   Write, enable and start the user unit loadgate-slices.service,
            which runs `loadgate slices watch`

The patterns and limits are in the [agent_slices] table of
~/.config/loadgate/config.toml.
";

#[derive(Debug)]
pub enum Error {
    Usage(String),
    Config(String),
    NoCgroup,
    NoConfigDir,
    ForeignUnit(PathBuf),
    Io(PathBuf, std::io::Error),
    Systemctl(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(message) => write!(f, "{message}\n\n{USAGE}"),
            Error::Config(message) => write!(f, "{message}"),
            Error::NoCgroup => write!(
                f,
                "cannot find the systemd user manager's cgroup (needs cgroup v2 and a user session)"
            ),
            Error::NoConfigDir => write!(f, "neither XDG_CONFIG_HOME nor HOME is set"),
            Error::ForeignUnit(path) => write!(
                f,
                "{} exists and was not written by loadgate; rerun with --force to replace it",
                path.display()
            ),
            Error::Io(path, err) => write!(f, "{}: {}", path.display(), err),
            Error::Systemctl(detail) => write!(f, "systemctl failed: {detail}"),
        }
    }
}

/// `*` matches any run of characters, `?` exactly one; all else is literal.
pub fn matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((at, from)) = star {
            p = at + 1;
            n = from + 1;
            star = Some((at, from + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// One slice directly under the user manager, as its cgroup shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    pub name: String,
    pub weight: Option<u32>,
    /// Quota in cores; None when unlimited.
    pub quota_cores: Option<f64>,
    /// Total CPU time used, in microseconds.
    pub usage_usec: Option<u64>,
}

/// `cpu.max` is `max 100000` or `<quota> <period>` in microseconds.
pub fn parse_cpu_max(text: &str) -> Option<f64> {
    let mut words = text.split_whitespace();
    let quota = words.next()?;
    let period: f64 = words.next()?.parse().ok()?;
    if quota == "max" || period <= 0.0 {
        return None;
    }
    Some(quota.parse::<f64>().ok()? / period)
}

pub fn parse_usage_usec(cpu_stat: &str) -> Option<u64> {
    cpu_stat
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|value| value.trim().parse().ok())
}

/// The user manager's cgroup directory, from this process's own cgroup
/// (`0::/user.slice/user-1000.slice/user@1000.service/...`).
pub fn manager_cgroup(proc_self_cgroup: &str, cgroup_root: &Path) -> Option<PathBuf> {
    let path = proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let start = path.find("/user@")?;
    let end = start + path[start..].find(".service")? + ".service".len();
    Some(cgroup_root.join(path[..end].trim_start_matches('/')))
}

/// Every `*.slice` directly under `dir` whose name matches a pattern.
pub fn scan(dir: &Path, patterns: &[String]) -> Result<Vec<Slice>, Error> {
    let entries = std::fs::read_dir(dir).map_err(|err| Error::Io(dir.to_path_buf(), err))?;
    let mut slices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".slice") || !patterns.iter().any(|pattern| matches(pattern, &name)) {
            continue;
        }
        let read = |file: &str| std::fs::read_to_string(entry.path().join(file)).ok();
        slices.push(Slice {
            weight: read("cpu.weight").and_then(|text| text.trim().parse().ok()),
            quota_cores: read("cpu.max").as_deref().and_then(parse_cpu_max),
            usage_usec: read("cpu.stat").as_deref().and_then(parse_usage_usec),
            name,
        });
    }
    slices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(slices)
}

/// The ceiling for `name`: the lowest `slice_max_cores` entry whose pattern
/// matches it, else the shared limit.
pub fn ceiling(settings: &AgentSlices, limit: f64, name: &str) -> f64 {
    settings
        .slice_max_cores
        .iter()
        .filter(|(pattern, _)| matches(pattern, name))
        .map(|(_, cores)| *cores)
        .fold(limit, f64::min)
}

/// Split `limit` cores across slices. `demands[i]` is what slice i asks for
/// (None: unknown, as for a slice seen for the first time) and `ceilings[i]`
/// its own cap. Every slice gets at least `min(min_cores, limit / n, its
/// ceiling)`; the shares never add up to more than `limit`; cores nobody is
/// asking for are spread over the slices that can still take them, so a busy
/// slice is not held at its demand.
pub fn allocate(limit: f64, min_cores: f64, demands: &[Option<f64>], ceilings: &[f64]) -> Vec<f64> {
    let count = demands.len();
    if count == 0 {
        return Vec::new();
    }
    let floor = min_cores.min(limit / count as f64);
    let caps: Vec<f64> = ceilings.iter().map(|cap| cap.min(limit).max(0.0)).collect();
    let mut shares: Vec<f64> = caps.iter().map(|cap| floor.min(*cap)).collect();
    let wants: Vec<f64> = demands
        .iter()
        .zip(&caps)
        .map(|(demand, cap)| demand.unwrap_or(f64::INFINITY).min(*cap))
        .collect();
    // Fill toward each demand first, then toward each ceiling.
    for targets in [wants, caps] {
        loop {
            let spare = limit - shares.iter().sum::<f64>();
            let open: Vec<usize> = (0..count)
                .filter(|&i| targets[i] - shares[i] > 1e-9)
                .collect();
            if spare <= 1e-9 || open.is_empty() {
                break;
            }
            let each = spare / open.len() as f64;
            for i in open {
                shares[i] = (shares[i] + each).min(targets[i]);
            }
        }
    }
    shares
}

/// A slice's next quota in cores (whole percents, rounded down), given its
/// current one. Decreases always happen, so the sum stays within the limit;
/// increases under a quarter core wait, to save `systemctl` calls.
fn quota_change(current: Option<f64>, wanted: f64) -> Option<f64> {
    let next = (wanted * 100.0).floor().max(1.0) / 100.0;
    match current {
        Some(current) if next < current - 0.005 => Some(next),
        Some(current) if next < current + 0.25 => None,
        _ => Some(next),
    }
}

fn set_property(name: &str, assignment: &str) -> Result<(), Error> {
    let output = Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", name, assignment])
        .output()
        .map_err(|err| Error::Systemctl(err.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Systemctl(format!(
            "set-property {name} {assignment}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// One change made to a slice.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub slice: String,
    pub assignment: String,
    pub error: Option<String>,
}

fn apply_one(slice: &str, assignment: String) -> Change {
    let error = set_property(slice, &assignment)
        .err()
        .map(|err| err.to_string());
    Change {
        slice: slice.to_string(),
        assignment,
        error,
    }
}

/// Set the weight on every slice that does not have it yet.
pub fn apply_weights(settings: &AgentSlices, slices: &[Slice]) -> Vec<Change> {
    slices
        .iter()
        .filter(|slice| slice.weight != Some(settings.cpu_weight))
        .map(|slice| apply_one(&slice.name, format!("CPUWeight={}", settings.cpu_weight)))
        .collect()
}

/// Recent use, in cores, per slice since the last round.
#[derive(Debug, Default)]
pub struct Meter {
    last: BTreeMap<String, (u64, Instant)>,
}

impl Meter {
    pub fn sample(&mut self, slices: &[Slice], now: Instant) -> Vec<Option<f64>> {
        let rates = slices
            .iter()
            .map(|slice| {
                let usage = slice.usage_usec?;
                let (before, then) = self.last.get(&slice.name)?;
                let seconds = now.duration_since(*then).as_secs_f64();
                (seconds > 0.0).then(|| usage.saturating_sub(*before) as f64 / 1e6 / seconds)
            })
            .collect();
        self.last = slices
            .iter()
            .filter_map(|slice| Some((slice.name.clone(), (slice.usage_usec?, now))))
            .collect();
        rates
    }
}

/// What a slice asks for: its recent use with room to grow by half and one
/// core, so a slice that wants more reaches it within a few rounds.
fn demand(rate: Option<f64>) -> Option<f64> {
    rate.map(|cores| cores * 1.5 + 1.0)
}

/// The quota changes that keep the shared limit, decreases first, so that
/// at no moment do the quotas add up to more than the limit.
pub fn plan_limit(
    settings: &AgentSlices,
    limit: f64,
    slices: &[Slice],
    rates: &[Option<f64>],
) -> Vec<(String, f64)> {
    let demands: Vec<Option<f64>> = rates.iter().map(|rate| demand(*rate)).collect();
    let ceilings: Vec<f64> = slices
        .iter()
        .map(|slice| ceiling(settings, limit, &slice.name))
        .collect();
    let shares = allocate(limit, settings.min_cores, &demands, &ceilings);
    let mut planned: Vec<(bool, String, f64)> = slices
        .iter()
        .zip(shares)
        .filter_map(|(slice, share)| {
            let next = quota_change(slice.quota_cores, share)?;
            let increase = slice.quota_cores.is_none_or(|current| next > current);
            Some((increase, slice.name.clone(), next))
        })
        .collect();
    planned.sort_by_key(|(increase, _, _)| *increase);
    planned
        .into_iter()
        .map(|(_, name, cores)| (name, cores))
        .collect()
}

fn apply_limit(
    settings: &AgentSlices,
    limit: f64,
    slices: &[Slice],
    rates: &[Option<f64>],
) -> Vec<Change> {
    plan_limit(settings, limit, slices, rates)
        .into_iter()
        .map(|(name, cores)| {
            apply_one(
                &name,
                format!("CPUQuota={}%", (cores * 100.0).round() as u64),
            )
        })
        .collect()
}

fn locate() -> Result<PathBuf, Error> {
    let own = std::fs::read_to_string("/proc/self/cgroup").map_err(|_| Error::NoCgroup)?;
    manager_cgroup(&own, Path::new("/sys/fs/cgroup")).ok_or(Error::NoCgroup)
}

fn load_settings() -> Result<AgentSlices, Error> {
    Config::load()
        .map(|config| config.agent_slices)
        .map_err(|err| Error::Config(err.to_string()))
}

fn report(changes: &[Change]) {
    for change in changes {
        match &change.error {
            None => println!("{}: {}", change.slice, change.assignment),
            Some(error) => eprintln!("{}: {} failed: {error}", change.slice, change.assignment),
        }
    }
}

fn status(json: bool) -> Result<bool, Error> {
    let settings = load_settings()?;
    let slices = scan(&locate()?, &settings.patterns)?;
    if json {
        let list: Vec<_> = slices
            .iter()
            .map(|slice| {
                serde_json::json!({
                    "slice": slice.name,
                    "cpu_weight": slice.weight,
                    "quota_cores": slice.quota_cores,
                })
            })
            .collect();
        let shown = serde_json::json!({
            "patterns": settings.patterns,
            "cpu_weight": settings.cpu_weight,
            "max_cores": settings.max_cores,
            "slices": list,
        });
        println!("{shown}");
        return Ok(true);
    }
    if settings.patterns.is_empty() {
        println!("No [agent_slices] patterns are configured, so no slice is matched.");
    }
    for slice in &slices {
        let weight = slice
            .weight
            .map_or("?".to_string(), |weight| weight.to_string());
        let quota = slice
            .quota_cores
            .map_or("none".to_string(), |cores| format!("{cores:.2} cores"));
        println!("{}  weight {weight}  quota {quota}", slice.name);
    }
    match settings.max_cores {
        Some(cores) => println!("Shared limit: {cores} cores, kept by `loadgate slices watch`."),
        None => println!("Shared limit: none (agent_slices.max_cores is unset)."),
    }
    Ok(true)
}

fn apply(json: bool) -> Result<bool, Error> {
    let settings = load_settings()?;
    let slices = scan(&locate()?, &settings.patterns)?;
    let changes = apply_weights(&settings, &slices);
    if json {
        let list: Vec<_> = changes
            .iter()
            .map(|change| serde_json::json!({ "slice": change.slice, "set": change.assignment, "error": change.error }))
            .collect();
        println!("{}", serde_json::json!({ "changes": list }));
    } else {
        report(&changes);
        if changes.is_empty() {
            println!(
                "Every matching slice already has CPU weight {}.",
                settings.cpu_weight
            );
        }
    }
    Ok(changes.iter().all(|change| change.error.is_none()))
}

/// Runs until killed. A configuration that stops parsing keeps the last
/// good one in force.
fn watch(interval: Duration) -> Result<bool, Error> {
    let dir = locate()?;
    let mut settings = load_settings()?;
    let mut meter = Meter::default();
    println!("Watching {} every {}s.", dir.display(), interval.as_secs());
    loop {
        match load_settings() {
            Ok(fresh) => settings = fresh,
            Err(err) => eprintln!("keeping the last good configuration: {err}"),
        }
        match scan(&dir, &settings.patterns) {
            Ok(slices) => {
                report(&apply_weights(&settings, &slices));
                let rates = meter.sample(&slices, Instant::now());
                if let Some(limit) = settings.max_cores {
                    report(&apply_limit(&settings, limit, &slices, &rates));
                }
            }
            Err(err) => eprintln!("{err}"),
        }
        std::thread::sleep(interval);
    }
}

pub fn unit_text(exe: &Path) -> String {
    format!(
        "{MARKER}\n\
         # Keeps the CPU weight, and the shared core limit when one is set, on every\n\
         # user slice matching [agent_slices] in the loadgate configuration.\n\
         \n\
         [Unit]\n\
         Description=Low CPU weight for agent slices (loadgate)\n\
         \n\
         [Service]\n\
         ExecStart={} slices watch\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    )
}

fn systemctl(args: &[&str]) -> Result<(), Error> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|err| Error::Systemctl(err.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Systemctl(format!(
            "{}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Write the unit into `dir` unless someone else's unit is there.
pub fn write_unit(dir: &Path, exe: &Path, force: bool) -> Result<PathBuf, Error> {
    let path = dir.join(UNIT_NAME);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if !existing.starts_with(MARKER) && !force {
            return Err(Error::ForeignUnit(path));
        }
    }
    std::fs::create_dir_all(dir).map_err(|err| Error::Io(dir.to_path_buf(), err))?;
    std::fs::write(&path, unit_text(exe)).map_err(|err| Error::Io(path.clone(), err))?;
    Ok(path)
}

fn install(force: bool) -> Result<bool, Error> {
    let dir = crate::backstop::unit_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
    .ok_or(Error::NoConfigDir)?;
    let exe = std::env::current_exe().map_err(|err| Error::Io(PathBuf::from("loadgate"), err))?;
    let path = write_unit(&dir, &exe, force)?;
    println!("Wrote {}", path.display());
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT_NAME])?;
    systemctl(&["restart", UNIT_NAME])?;
    println!("Enabled and started {UNIT_NAME}. Check it with `loadgate slices status`.");
    Ok(true)
}

#[derive(Debug, PartialEq)]
pub enum Request {
    Help,
    Status { json: bool },
    Apply { json: bool },
    Watch { interval: Duration },
    Install { force: bool },
}

pub fn parse(args: &[String]) -> Result<Request, Error> {
    let (verb, rest) = match args.first().map(String::as_str) {
        None => ("status", args),
        Some(word) if word.starts_with('-') => ("status", args),
        Some(word) => (word, &args[1..]),
    };
    let allowed: &[&str] = match verb {
        "status" | "apply" => &["--json"],
        "install" => &["--force"],
        "watch" => &["--interval"],
        "help" => &[],
        other => return Err(Error::Usage(format!("unknown slices command '{other}'"))),
    };
    let flag = |name: &str| rest.iter().any(|arg| arg == name);
    if verb == "help" || flag("-h") || flag("--help") {
        return Ok(Request::Help);
    }
    let mut interval = DEFAULT_INTERVAL_SECONDS;
    let mut words = rest.iter();
    while let Some(arg) = words.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        if !allowed.contains(&name) {
            return Err(Error::Usage(format!(
                "unknown option '{arg}' for 'slices {verb}'"
            )));
        }
        if name == "--interval" {
            let text = inline.or_else(|| words.next().cloned()).unwrap_or_default();
            interval = match text.parse::<u64>() {
                Ok(seconds) if (1..=3600).contains(&seconds) => seconds,
                _ => {
                    return Err(Error::Usage(format!(
                        "--interval must be 1 to 3600 seconds, not '{text}'"
                    )))
                }
            };
        }
    }
    Ok(match verb {
        "apply" => Request::Apply {
            json: flag("--json"),
        },
        "watch" => Request::Watch {
            interval: Duration::from_secs(interval),
        },
        "install" => Request::Install {
            force: flag("--force"),
        },
        _ => Request::Status {
            json: flag("--json"),
        },
    })
}

/// Exit status: 0 done, 1 failed, 2 usage.
pub fn command(args: &[String]) -> u8 {
    let result = parse(args).and_then(|request| match request {
        Request::Help => {
            print!("{USAGE}");
            Ok(true)
        }
        Request::Status { json } => status(json),
        Request::Apply { json } => apply(json),
        Request::Watch { interval } => watch(interval),
        Request::Install { force } => install(force),
    });
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(err) => {
            eprintln!("loadgate slices: {err}");
            if matches!(err, Error::Usage(_)) {
                2
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn patterns_match_like_shell_globs() {
        assert!(matches("agents.slice", "agents.slice"));
        assert!(matches(
            "ide_daemon_*.slice",
            "ide_daemon_0f1e2d3c_4b5a.slice"
        ));
        assert!(matches("ide_daemon_*.slice", "ide_daemon_.slice"));
        assert!(matches("a?c*", "abcdef"));
        assert!(matches("*", ""));
        assert!(matches("*x*y", "aaxbby"));
        assert!(!matches("ide_daemon_*.slice", "ide_agents.slice"));
        assert!(!matches("agents.slice", "agents.slicex"));
        assert!(!matches("a?c", "ac"));
        assert!(!matches("*x*y", "aaxbb"));
    }

    #[test]
    fn cpu_files_parse() {
        assert_eq!(parse_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cpu_max("800000 100000\n"), Some(8.0));
        assert_eq!(parse_cpu_max("50000 100000"), Some(0.5));
        assert_eq!(parse_cpu_max("garbage"), None);
        assert_eq!(
            parse_usage_usec("usage_usec 1234\nuser_usec 1000\n"),
            Some(1234)
        );
        assert_eq!(parse_usage_usec("user_usec 1000\n"), None);
    }

    #[test]
    fn manager_cgroup_is_found_from_any_depth() {
        let root = Path::new("/sys/fs/cgroup");
        let expected = Some(PathBuf::from(
            "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service",
        ));
        let deep =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/tmux-spawn-x.scope\n";
        assert_eq!(manager_cgroup(deep, root), expected);
        assert_eq!(
            manager_cgroup("0::/user.slice/user-1000.slice/user@1000.service\n", root),
            expected
        );
        assert_eq!(
            manager_cgroup("0::/system.slice/sshd.service\n", root),
            None
        );
        assert_eq!(manager_cgroup("1:name=systemd:/\n", root), None);
    }

    #[test]
    fn scan_reads_only_matching_slices() {
        let dir = std::env::temp_dir().join(format!("loadgate-slices-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, weight, max) in [
            ("ide_daemon_1.slice", "100", "max 100000"),
            ("app.slice", "100", "max 100000"),
            ("agents.slice", "20", "800000 100000"),
        ] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("cpu.weight"), format!("{weight}\n")).unwrap();
            std::fs::write(dir.join(name).join("cpu.max"), format!("{max}\n")).unwrap();
            std::fs::write(dir.join(name).join("cpu.stat"), "usage_usec 5\n").unwrap();
        }
        std::fs::create_dir_all(dir.join("ide_daemon_2.scope")).unwrap();
        let found = scan(&dir, &words(&["agents.slice", "ide_daemon_*"])).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let names: Vec<&str> = found.iter().map(|slice| slice.name.as_str()).collect();
        assert_eq!(names, ["agents.slice", "ide_daemon_1.slice"]);
        assert_eq!(found[0].weight, Some(20));
        assert_eq!(found[0].quota_cores, Some(8.0));
        assert_eq!(found[1].quota_cores, None);
        assert_eq!(found[1].usage_usec, Some(5));
    }

    fn total(shares: &[f64]) -> f64 {
        shares.iter().sum()
    }

    #[test]
    fn allocation_never_exceeds_the_limit() {
        let cases: Vec<(f64, Vec<Option<f64>>, Vec<f64>)> = vec![
            (
                12.0,
                vec![Some(20.0), Some(20.0), Some(20.0)],
                vec![8.0, 12.0, 12.0],
            ),
            (12.0, vec![None, None], vec![12.0, 12.0]),
            (
                12.0,
                vec![Some(0.1), Some(0.1), Some(0.1)],
                vec![12.0, 12.0, 12.0],
            ),
            (2.0, vec![Some(5.0); 5], vec![2.0; 5]),
            (1.0, vec![None, Some(3.0), Some(0.0)], vec![1.0, 1.0, 1.0]),
        ];
        for (limit, demands, ceilings) in cases {
            let shares = allocate(limit, 1.0, &demands, &ceilings);
            assert!(total(&shares) <= limit + 1e-9, "{shares:?} over {limit}");
            for (share, cap) in shares.iter().zip(&ceilings) {
                assert!(*share <= cap + 1e-9, "{share} over its ceiling {cap}");
            }
        }
    }

    #[test]
    fn every_slice_keeps_its_minimum() {
        let shares = allocate(12.0, 1.0, &[Some(30.0), Some(0.0), Some(30.0)], &[12.0; 3]);
        assert!(
            shares.iter().all(|share| *share >= 1.0 - 1e-9),
            "{shares:?}"
        );
        // With more slices than the limit allows a whole core each, they split it.
        let crowded = allocate(2.0, 1.0, &[Some(5.0); 4], &[2.0; 4]);
        assert!(
            crowded.iter().all(|share| (*share - 0.5).abs() < 1e-9),
            "{crowded:?}"
        );
    }

    #[test]
    fn idle_cores_go_to_busy_slices_and_ceilings_hold() {
        // A shared limit of 12 cores with one slice held to a ceiling of 8 inside it.
        let shares = allocate(
            12.0,
            1.0,
            &[Some(20.0), Some(1.0), Some(1.0)],
            &[8.0, 12.0, 12.0],
        );
        assert!((shares[0] - 8.0).abs() < 1e-9, "{shares:?}");
        assert!((total(&shares) - 12.0).abs() < 1e-9, "{shares:?}");
        let busy_one = allocate(12.0, 1.0, &[Some(1.0), Some(30.0)], &[12.0, 12.0]);
        assert!(busy_one[1] >= 10.0 - 1e-9, "{busy_one:?}");
        assert!(allocate(12.0, 1.0, &[], &[]).is_empty());
    }

    #[test]
    fn a_new_slice_gets_a_fair_share_at_once() {
        let shares = allocate(12.0, 1.0, &[Some(30.0), None], &[12.0, 12.0]);
        assert!(
            (shares[0] - 6.0).abs() < 1e-9 && (shares[1] - 6.0).abs() < 1e-9,
            "{shares:?}"
        );
    }

    #[test]
    fn ceilings_take_the_lowest_matching_pattern() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        settings.slice_max_cores.insert("agent*".into(), 10.0);
        assert_eq!(ceiling(&settings, 12.0, "agents.slice"), 8.0);
        assert_eq!(ceiling(&settings, 12.0, "agentx.slice"), 10.0);
        assert_eq!(ceiling(&settings, 12.0, "other.slice"), 12.0);
        assert_eq!(ceiling(&settings, 6.0, "agents.slice"), 6.0);
    }

    #[test]
    fn quota_decreases_always_and_small_increases_wait() {
        assert_eq!(quota_change(None, 4.0), Some(4.0));
        assert_eq!(quota_change(Some(8.0), 7.999), Some(7.99));
        assert_eq!(quota_change(Some(4.0), 4.1), None);
        assert_eq!(quota_change(Some(4.0), 4.0), None);
        assert_eq!(quota_change(Some(4.0), 5.0), Some(5.0));
        assert_eq!(quota_change(None, 0.001), Some(0.01));
    }

    #[test]
    fn meter_reports_cores_since_the_last_round() {
        let slice = |usage| Slice {
            name: "a.slice".into(),
            weight: Some(20),
            quota_cores: None,
            usage_usec: Some(usage),
        };
        let mut meter = Meter::default();
        let start = Instant::now();
        assert_eq!(meter.sample(&[slice(0)], start), vec![None]);
        let rates = meter.sample(&[slice(4_000_000)], start + Duration::from_secs(2));
        assert!((rates[0].unwrap() - 2.0).abs() < 1e-9, "{rates:?}");
    }

    #[test]
    fn arguments_parse() {
        assert_eq!(parse(&[]).unwrap(), Request::Status { json: false });
        assert_eq!(
            parse(&words(&["--json"])).unwrap(),
            Request::Status { json: true }
        );
        assert_eq!(
            parse(&words(&["apply", "--json"])).unwrap(),
            Request::Apply { json: true }
        );
        assert_eq!(
            parse(&words(&["watch", "--interval", "7"])).unwrap(),
            Request::Watch {
                interval: Duration::from_secs(7)
            }
        );
        assert_eq!(
            parse(&words(&["watch"])).unwrap(),
            Request::Watch {
                interval: Duration::from_secs(DEFAULT_INTERVAL_SECONDS)
            }
        );
        assert_eq!(
            parse(&words(&["install", "--force"])).unwrap(),
            Request::Install { force: true }
        );
        assert_eq!(parse(&words(&["watch", "--help"])).unwrap(), Request::Help);
        for bad in [
            &["frob"][..],
            &["watch", "--interval", "0"],
            &["apply", "--force"],
            &["watch", "--interval"],
        ] {
            assert!(parse(&words(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn unit_runs_the_watcher_and_restarts() {
        let text = unit_text(Path::new("/opt/bin/loadgate"));
        assert!(text.starts_with(MARKER));
        assert!(text.contains("\nExecStart=/opt/bin/loadgate slices watch\n"));
        assert!(text.contains("\nRestart=always\n"));
        assert!(text.contains("\nWantedBy=default.target\n"));
    }

    #[test]
    fn unit_someone_else_wrote_is_kept_unless_forced() {
        let dir = std::env::temp_dir().join(format!("loadgate-slices-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(UNIT_NAME), "[Service]\n").unwrap();
        let exe = Path::new("/opt/bin/loadgate");
        assert!(matches!(
            write_unit(&dir, exe, false),
            Err(Error::ForeignUnit(_))
        ));
        write_unit(&dir, exe, true).unwrap();
        assert!(write_unit(&dir, exe, false).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plan_applies_decreases_before_increases_and_respects_ceilings() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        let slice = |name: &str, quota: Option<f64>| Slice {
            name: name.into(),
            weight: Some(20),
            quota_cores: quota,
            usage_usec: Some(0),
        };
        // Quotas set earlier add up to 20 cores, above the 12-core limit.
        let slices = [
            slice("agents.slice", Some(8.0)),
            slice("ide_a.slice", Some(4.0)),
            slice("ide_d.slice", Some(8.0)),
        ];
        let plan = plan_limit(
            &settings,
            12.0,
            &slices,
            &[Some(0.2), Some(10.0), Some(0.2)],
        );
        let before = |name: &str| {
            slices
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .quota_cores
                .unwrap()
        };
        let increases: Vec<bool> = plan
            .iter()
            .map(|(name, cores)| *cores > before(name))
            .collect();
        assert!(
            increases.windows(2).all(|pair| pair[0] <= pair[1]),
            "an increase came before a decrease: {plan:?}"
        );
        let mut quotas: BTreeMap<String, f64> = slices
            .iter()
            .map(|s| (s.name.clone(), before(&s.name)))
            .collect();
        quotas.extend(plan.iter().cloned());
        assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{quotas:?}");
        assert!(quotas["agents.slice"] <= 8.0);
        assert!(
            quotas["ide_a.slice"] > 4.0,
            "the busy slice should grow: {quotas:?}"
        );
    }
}
