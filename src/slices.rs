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
//!
//! `loadgate reserve` (in `reserve`) asks the watcher for a fixed share of
//! the limit for one run; the two share the state in `reservation`.

use crate::config::{AgentSlices, Config};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub mod builds;
mod limit;
pub mod load;
mod presence;
pub mod reservation;
pub mod reserve;
use builds::{inside, work_slice};
use limit::{plan_limit, plan_reserved, reservation_in_force, Meter};
use reservation::{Ended, Heartbeat, Reservation};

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
            shared limit agent_slices.max_cores when it is set (or
            agent_slices.away.max_cores while nobody is at the desktop)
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
    /// Whether any process is in the slice (`cgroup.events`).
    pub populated: Option<bool>,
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

/// `populated 1` in `cgroup.events`.
pub fn parse_populated(cgroup_events: &str) -> Option<bool> {
    cgroup_events
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
        .map(|value| value.trim() == "1")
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
            populated: read("cgroup.events").as_deref().and_then(parse_populated),
            name,
        });
    }
    slices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(slices)
}

/// The pattern of the slices `loadgate reserve` runs commands in.
fn reserve_pattern(settings: &AgentSlices) -> String {
    format!("{}_*.slice", settings.reserve_slice_prefix)
}

/// The slice a reserved run started by process `pid` gets: inside the
/// builds slice when `parent` names one, so its memory counts there.
pub fn reserve_slice(settings: &AgentSlices, pid: u32, parent: Option<&str>) -> String {
    let own = format!("{}_{pid}.slice", settings.reserve_slice_prefix);
    parent.map_or(own.clone(), |parent| inside(parent, &own))
}

fn in_builds(settings: &AgentSlices, name: &str) -> bool {
    settings.builds_slice.as_ref().is_some_and(|parent| name.starts_with(&inside(parent, "")))
}

pub fn is_reserve_slice(settings: &AgentSlices, name: &str) -> bool {
    let pattern = reserve_pattern(settings);
    matches(&pattern, name) || settings.builds_slice.as_ref().is_some_and(|parent| matches(&inside(parent, &pattern), name))
}

/// Every slice that gets a share of the limit: those matching the patterns,
/// the slices of reserved runs, and the one builds run in. The builds slice
/// around them has the memory limit and no quota of its own, which would
/// let builds use up the time of a reserved run.
pub fn scan_watched(dir: &Path, settings: &AgentSlices) -> Result<Vec<Slice>, Error> {
    let mut patterns = settings.patterns.clone();
    patterns.push(reserve_pattern(settings));
    let mut slices = scan(dir, &patterns)?;
    if let Some(parent) = settings.builds_slice.as_ref().filter(|parent| dir.join(parent).is_dir()) {
        slices.extend(scan(&dir.join(parent), &[work_slice(parent), inside(parent, &reserve_pattern(settings))])?);
    }
    Ok(slices)
}

/// The builds slice itself, for its weight; empty while there is none.
fn scan_parent(dir: &Path, settings: &AgentSlices) -> Vec<Slice> {
    scan(dir, settings.builds_slice.as_slice()).unwrap_or_default()
}

/// Take off a quota an earlier loadgate left on the builds slice, once the
/// slices inside it have theirs.
fn free_parent(dir: &Path, settings: &AgentSlices) -> Vec<Change> {
    let capped = scan_parent(dir, settings).into_iter().filter(|parent| parent.quota_cores.is_some());
    let ready = scan_watched(dir, settings)
        .is_ok_and(|slices| slices.iter().filter(|s| in_builds(settings, &s.name)).all(|s| s.quota_cores.is_some()));
    capped.filter(|_| ready).map(|parent| apply_one(&parent.name, "CPUQuota=".to_string())).collect()
}

/// Stop an empty slice and drop its runtime properties, so a slice left by a
/// reserved run holds no share and leaves no drop-in behind.
pub fn retire_slice(name: &str) -> Change {
    let error = systemctl(&["stop", name])
        .and_then(|()| systemctl(&["revert", name]))
        .err()
        .map(|err| err.to_string());
    Change {
        slice: name.to_string(),
        assignment: "stopped (empty reserved-run slice)".to_string(),
        error,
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

/// systemd's CPUWeight when none is set, and its highest.
const DEFAULT_WEIGHT: u32 = 100;
const TOP_WEIGHT: u32 = 10000;

/// The weight a slice should have: the default for the slice under a live
/// reservation (`reserved`), as for the slices of reserved runs, because a
/// low weight would let other desktop work starve a run whose share is
/// meant to be fixed; None (left alone) for an idle reserved-run slice; the
/// configured low weight for the rest. A run reserved inside the builds
/// slice needs both: the default weight for the builds slice, and the top
/// weight against the builds beside it.
fn wanted_weight(settings: &AgentSlices, name: &str, reserved: Option<&str>) -> Option<u32> {
    let nested = in_builds(settings, name);
    if reserved == Some(name) {
        Some(if nested { TOP_WEIGHT } else { DEFAULT_WEIGHT })
    } else if nested {
        Some(DEFAULT_WEIGHT)
    } else if is_reserve_slice(settings, name) {
        None
    } else if settings.builds_slice.as_deref() == Some(name) && reserved.is_some_and(|run| in_builds(settings, run)) {
        Some(DEFAULT_WEIGHT)
    } else {
        Some(settings.cpu_weight)
    }
}

/// Set the weight on every slice that does not have the one it should.
pub fn apply_weights(settings: &AgentSlices, slices: &[Slice], reserved: Option<&str>) -> Vec<Change> {
    slices
        .iter()
        .filter_map(|slice| {
            let wanted = wanted_weight(settings, &slice.name, reserved)?;
            (slice.weight != Some(wanted)).then(|| apply_one(&slice.name, format!("CPUWeight={wanted}")))
        })
        .collect()
}

fn apply_quotas(plan: Vec<(String, f64)>) -> Vec<Change> {
    plan.into_iter()
        .map(|(name, cores)| apply_one(&name, format!("CPUQuota={}%", (cores * 100.0).round() as u64)))
        .collect()
}

/// What one round of the shared limit answers a reservation.
#[derive(Debug, Default)]
struct Answer {
    acknowledged: Option<String>,
}

/// One round of the shared limit. With a live reservation the others share
/// the rest and the reserved slice gets its cores; the reservation is
/// acknowledged once the quotas read back are the reservation's. A
/// reservation the others cannot make room for is ended in `ended`, and
/// `announce` is called before any quota changes, so `loadgate reserve`
/// learns why before it sees its quota move. Empty slices of earlier
/// reserved runs are retired first.
#[allow(clippy::too_many_arguments)]
fn keep_limit(
    dir: &Path,
    settings: &AgentSlices,
    limit: f64,
    scanned: Vec<Slice>,
    rates: Vec<Option<f64>>,
    reservation: Option<&Reservation>,
    ended: &mut Option<Ended>,
    announce: &dyn Fn(&Option<Ended>),
) -> Answer {
    let live = reservation.filter(|r| ended.as_ref().is_none_or(|e| e.id != r.id));
    let mut slices = Vec::new();
    let mut kept_rates = Vec::new();
    for (slice, rate) in scanned.into_iter().zip(rates) {
        let leftover = is_reserve_slice(settings, &slice.name)
            && slice.populated == Some(false)
            && live.is_none_or(|r| r.slice != slice.name);
        if leftover {
            report(&[retire_slice(&slice.name)]);
        } else {
            slices.push(slice);
            kept_rates.push(rate);
        }
    }
    let Some(live) = live else {
        report(&apply_quotas(plan_limit(settings, limit, &slices, &kept_rates)));
        return Answer::default();
    };
    match plan_reserved(settings, limit, &live.slice, live.cores, &slices, &kept_rates) {
        Ok(plan) => {
            report(&apply_quotas(plan));
            let in_force = scan_watched(dir, settings)
                .map(|now| reservation_in_force(limit, &live.slice, live.cores, &now))
                .unwrap_or(false);
            Answer {
                acknowledged: in_force.then(|| live.id.clone()),
            }
        }
        Err(reason) => {
            eprintln!("reservation {} ended: {reason}", live.id);
            *ended = Some(Ended {
                id: live.id.clone(),
                reason,
            });
            announce(ended);
            report(&apply_quotas(plan_limit(settings, limit, &slices, &kept_rates)));
            Answer::default()
        }
    }
}

pub(crate) fn locate() -> Result<PathBuf, Error> {
    let own = std::fs::read_to_string("/proc/self/cgroup").map_err(|_| Error::NoCgroup)?;
    manager_cgroup(&own, Path::new("/sys/fs/cgroup")).ok_or(Error::NoCgroup)
}

pub(crate) fn load_settings() -> Result<AgentSlices, Error> {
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
    let slices = scan_watched(&locate()?, &settings)?;
    let reserved = reservation::dir().and_then(|dir| reservation::live(&dir, crate::ledger::now()));
    let watching = reservation::dir()
        .and_then(|dir| reservation::read_heartbeat(&dir))
        .filter(|beat| beat.fresh(crate::ledger::now()));
    let in_force = watching.as_ref().and_then(|beat| beat.limit);
    let reason = watching.as_ref().and_then(|beat| beat.limit_reason.clone());
    let outside: Vec<builds::Move> = Config::load()
        .ok()
        .map(|config| builds::find_builds(&config.builds, &|cgroup| in_agent_slice(&settings, cgroup)))
        .unwrap_or_default();
    if json {
        let moves: Vec<_> = outside
            .iter()
            .map(|group| serde_json::json!({ "root": group.root, "name": group.root_name, "pids": group.pids }))
            .collect();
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
            "away_max_cores": settings.away.as_ref().map(|away| away.max_cores),
            "limit_in_force": in_force,
            "limit_reason": reason,
            "slices": list,
            "reservation": reserved,
            "builds_outside": moves,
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
    if let Some(away) = &settings.away {
        let now = in_force.map_or("unknown, no watcher is running".to_string(), |cores| format!("{cores} cores"));
        let why = reason.map_or(String::new(), |reason| format!(" ({reason})"));
        println!("While nobody is at the desktop: {} cores. In force now: {now}{why}.", away.max_cores);
    }
    if let Some(reserved) = reserved {
        println!(
            "Reserved: {} cores for {} (process {}, `{}`) for {:.0} more seconds.",
            reserved.cores,
            reserved.slice,
            reserved.pid,
            reserved.command,
            reserved.deadline - crate::ledger::now()
        );
    }
    for group in &outside {
        println!(
            "Build outside the builds slice: {} ({}) with {} process(es) in an agent slice; the watcher moves it.",
            group.root_name,
            group.root,
            group.pids.len()
        );
    }
    Ok(true)
}

fn apply(json: bool) -> Result<bool, Error> {
    let settings = load_settings()?;
    let slices = scan(&locate()?, &settings.patterns)?;
    let changes = apply_weights(&settings, &slices, None);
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
/// good one in force. Each round also keeps a reservation made by
/// `loadgate reserve` and writes the heartbeat it waits for.
fn watch(interval: Duration) -> Result<bool, Error> {
    let dir = locate()?;
    let mut settings = load_settings()?;
    let mut meter = Meter::default();
    let mut gauge = load::Gauge::default();
    let monitor = presence::Monitor::start();
    let state = reservation::dir();
    let mut ended: Option<Ended> = None;
    let mut in_force: Option<(f64, String)> = None;
    let beat = |acknowledged: Option<String>, ended: &Option<Ended>, in_force: &Option<(f64, String)>| {
        let Some(state) = &state else { return };
        let heartbeat = Heartbeat {
            pid: std::process::id(),
            at: crate::ledger::now(),
            interval_seconds: interval.as_secs(),
            acknowledged,
            ended: ended.clone(),
            limit: in_force.as_ref().map(|(cores, _)| *cores),
            limit_reason: in_force.as_ref().map(|(_, reason)| reason.clone()).filter(|reason| !reason.is_empty()),
        };
        if let Err(err) = reservation::write_heartbeat(state, &heartbeat) {
            eprintln!("cannot write the heartbeat in {}: {err}", state.display());
        }
    };
    println!("Watching {} every {}s.", dir.display(), interval.as_secs());
    start_mover();
    // A limit that cannot be set fails the same way every round; say it once.
    let mut last_kept: Option<String> = None;
    loop {
        match load_settings() {
            Ok(fresh) => settings = fresh,
            Err(err) => eprintln!("keeping the last good configuration: {err}"),
        }
        let config = Config::load().ok();
        let kept = config.as_ref().and_then(|config| builds::keep_slice(&config.builds));
        if let Some(line) = kept.as_ref().filter(|line| last_kept.as_ref() != Some(*line)) {
            println!("{line}");
        }
        last_kept = kept;
        let reserved = state.as_deref().and_then(|state| reservation::live(state, crate::ledger::now()));
        let mut answer = Answer::default();
        let limit = monitor.limit(&settings);
        if let (Some((before, _)), Some((now, reason))) = (&in_force, &limit) {
            if before != now {
                println!("shared limit: {before} to {now} cores ({reason})");
            }
        }
        in_force = limit;
        match scan_watched(&dir, &settings) {
            Ok(slices) => {
                let held = reserved.as_ref().filter(|r| ended.as_ref().is_none_or(|e| e.id != r.id));
                let weighed = [scan_parent(&dir, &settings), slices.clone()].concat();
                report(&apply_weights(&settings, &weighed, held.map(|r| r.slice.as_str())));
                let rates = meter.sample(&slices, Instant::now());
                if let Some(offload) = config.as_ref().map(|config| &config.offload).filter(|offload| offload.record) {
                    gauge.round(&dir, &slices, &settings, in_force.as_ref().map(|(cores, _)| *cores), &offload.busy);
                }
                if let Some((limit, _)) = in_force.clone() {
                    let announce = |ended: &Option<Ended>| beat(None, ended, &in_force);
                    answer = keep_limit(
                        &dir,
                        &settings,
                        limit,
                        slices,
                        rates,
                        reserved.as_ref(),
                        &mut ended,
                        &announce,
                    );
                    report(&free_parent(&dir, &settings));
                }
            }
            Err(err) => eprintln!("{err}"),
        }
        beat(answer.acknowledged, &ended, &in_force);
        monitor.pause(interval);
    }
}

/// How often the mover reads the configuration again.
const MOVER_RELOAD: Duration = Duration::from_secs(5);

/// Whether a cgroup path under the user manager lies in an agent slice: its
/// top slice matches the patterns, and it is not the slice of a reserved run.
fn in_agent_slice(settings: &AgentSlices, cgroup: &str) -> bool {
    let top = cgroup.trim_start_matches('/').split('/').next().unwrap_or("");
    settings.patterns.iter().any(|pattern| matches(pattern, top)) && !is_reserve_slice(settings, top)
}

/// Move build processes into the builds slice on a thread of its own, more
/// often than the CPU rounds: a build moved late leaves the memory it has
/// already used charged to the slice it came from. See docs/design.md
/// section "Builds slice".
fn start_mover() {
    let spawned = std::thread::Builder::new().name("loadgate-mover".to_string()).spawn(|| {
        let mut loaded: Option<(Instant, Config)> = None;
        let mut mover = builds::Mover::default();
        loop {
            if loaded.as_ref().is_none_or(|(at, _)| at.elapsed() >= MOVER_RELOAD) {
                match Config::load() {
                    Ok(config) => loaded = Some((Instant::now(), config)),
                    Err(err) => {
                        eprintln!("mover: keeping the last good configuration: {err}");
                        loaded = loaded.map(|(_, config)| (Instant::now(), config));
                    }
                }
            }
            let Some((_, config)) = &loaded else {
                std::thread::sleep(MOVER_RELOAD);
                continue;
            };
            let settings = &config.agent_slices;
            for line in mover.sweep(&config.builds, &|cgroup| in_agent_slice(settings, cgroup)) {
                println!("{line}");
            }
            std::thread::sleep(Duration::from_secs_f64(config.builds.move_every_seconds));
        }
    });
    if let Err(err) = spawned {
        eprintln!("cannot start the build mover: {err}");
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

pub(crate) fn systemctl(args: &[&str]) -> Result<(), Error> {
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
    fn a_run_reserved_among_the_builds_outweighs_them_until_the_reservation_ends() {
        let settings = AgentSlices { builds_slice: Some("builds.slice".into()), ..AgentSlices::default() };
        let low = Some(settings.cpu_weight);
        let run = reserve_slice(&settings, 7, Some("builds.slice"));
        assert_eq!(run, "builds-loadgate_reserve_7.slice");
        assert!(is_reserve_slice(&settings, &run) && !is_reserve_slice(&settings, "builds-work.slice"));
        assert_eq!(wanted_weight(&settings, "builds.slice", None), low);
        assert_eq!(wanted_weight(&settings, "builds.slice", Some(&run)), Some(DEFAULT_WEIGHT));
        assert_eq!(wanted_weight(&settings, "agents.slice", Some(&run)), low);
        assert_eq!(wanted_weight(&settings, &run, Some(&run)), Some(TOP_WEIGHT));
        assert_eq!(wanted_weight(&settings, &run, None), Some(DEFAULT_WEIGHT));
        assert_eq!(wanted_weight(&settings, "builds-work.slice", Some(&run)), Some(DEFAULT_WEIGHT));
        let own = reserve_slice(&settings, 7, None);
        assert_eq!(wanted_weight(&settings, &own, None), None);
        assert_eq!(wanted_weight(&settings, &own, Some(&own)), Some(DEFAULT_WEIGHT));
        assert_eq!(wanted_weight(&settings, "builds.slice", Some(&own)), low);
        assert_eq!(builds::slice_path(Path::new("/m"), &run), Path::new("/m/builds.slice").join(&run));
        assert_eq!(builds::slice_path(Path::new("/m"), "agents.slice"), Path::new("/m/agents.slice"));
    }

    #[test]
    fn the_mover_takes_builds_only_from_agent_slices() {
        let settings = AgentSlices { patterns: words(&["agents.slice", "orca_ptys_*.slice"]), ..AgentSlices::default() };
        assert!(in_agent_slice(&settings, "/orca_ptys_a.slice/orca_provider_1.scope"));
        assert!(in_agent_slice(&settings, "/agents.slice/run-1.scope"));
        assert!(!in_agent_slice(&settings, "/app.slice/app-steam.scope"));
        assert!(!in_agent_slice(&settings, "/session.slice/org.gnome.Shell.scope"));
        let reserved = format!("/{}/run.scope", reserve_slice(&settings, 3, None));
        assert!(!in_agent_slice(&settings, &reserved));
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
            std::fs::write(dir.join(name).join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        }
        std::fs::create_dir_all(dir.join("ide_daemon_2.scope")).unwrap();
        let found = scan(&dir, &words(&["agents.slice", "ide_daemon_*"])).unwrap();
        let settings = AgentSlices {
            patterns: words(&["agents.slice"]),
            builds_slice: Some("builds.slice".into()),
            ..AgentSlices::default()
        };
        assert_eq!(scan_watched(&dir, &settings).unwrap().len(), 1, "no builds yet");
        for name in ["builds-work.slice", "builds-loadgate_reserve_7.slice", "builds-other.slice", "loadgate-build-1.scope"] {
            std::fs::create_dir_all(dir.join("builds.slice").join(name)).unwrap();
        }
        let watched: Vec<String> = scan_watched(&dir, &settings).unwrap().into_iter().map(|slice| slice.name).collect();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(watched, ["agents.slice", "builds-loadgate_reserve_7.slice", "builds-work.slice"]);
        let names: Vec<&str> = found.iter().map(|slice| slice.name.as_str()).collect();
        assert_eq!(names, ["agents.slice", "ide_daemon_1.slice"]);
        assert_eq!(found[0].weight, Some(20));
        assert_eq!(found[0].quota_cores, Some(8.0));
        assert_eq!(found[1].quota_cores, None);
        assert_eq!(found[1].usage_usec, Some(5));
        assert_eq!(found[1].populated, Some(true));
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
}
