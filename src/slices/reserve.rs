//! `loadgate reserve --cores N [--minutes M] -- COMMAND`: run one command
//! with a fixed share of the shared agent-slice limit. See docs/design.md
//! section "Reserved runs".
//!
//! The command runs in a slice of its own, `<prefix>_<pid>.slice`, which
//! the watcher keeps at exactly N cores while the other slices share the
//! rest of `max_cores`. This process writes the reservation, waits until the
//! watcher has lowered the others, starts the command as its child in a
//! transient scope in that slice (so it keeps this terminal, environment,
//! display and working directory), forwards signals to it, and returns its
//! exit status. The reservation ends at the time limit, when the command
//! ends, when this process dies, when the terminal closes or when the
//! watcher stops; a command still running then goes on at a normal share.
//! At the end it prints how much of the reserved time the run was throttled.
//!
//! With the builds slice switched on (`[builds]`), a reserved command is
//! heavy work by definition, so the reservation is for the builds slice
//! itself: the command runs there under the shared memory limit, after the
//! same free-memory check as a metered build, and its scope gets the top CPU
//! weight inside the slice, so other builds running there at the same time
//! take only what it leaves of the reserved cores.

use super::limit::room_for;
use super::reservation::{self, Hold, Reservation};
use super::{is_reserve_slice, locate, parse_cpu_max, reserve_slice, retire_slice, scan_watched};
use std::fmt;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use super::builds;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Exit status when the reservation cannot be made now; the command did not run.
pub const EXIT_REFUSED: u8 = 75;
const POLL: Duration = Duration::from_millis(200);
/// systemd's highest CPUWeight, for a reserved run's scope in the builds
/// slice.
const TOP_WEIGHT: u32 = 10000;

const USAGE: &str = "\
Usage: loadgate reserve --cores N [--minutes M] [--json] -- COMMAND [ARG...]

  --cores N     Cores the command gets, exactly, for the whole reservation
                (at most agent_slices.reserve_max_cores, default two thirds
                of agent_slices.max_cores)
  --minutes M   How long the reservation lasts (default and most:
                agent_slices.reserve_max_minutes, 15); the command keeps
                running after it at a normal share
  --json        Print the closing report as one JSON object

Runs COMMAND in a slice of its own that `loadgate slices watch` holds at N
cores, while the other agent slices share the rest of max_cores. The watcher
lowers the others before the command starts. One reservation at a time.
The command keeps this terminal, environment, display and working
directory; signals are passed on and the exit status is the command's.
The closing report (on stderr) says how much of the reserved time the run
was throttled and whether the share stayed fixed.

Exit status: the command's own; 2 bad arguments or configuration; 75 the
reservation cannot be made now (another one is running, no room, or no
watcher), so the command did not run; 126 the command could not be started.
";

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub cores: f64,
    /// None: the configured longest reservation.
    pub minutes: Option<f64>,
    pub json: bool,
    pub command: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Request),
    Help,
}

#[derive(Debug)]
pub enum Error {
    Usage(String),
    Config(String),
    Refused(String),
    Start(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(message) => write!(f, "{message}\n\n{USAGE}"),
            Error::Config(message) | Error::Refused(message) | Error::Start(message) => write!(f, "{message}"),
        }
    }
}

fn parse_number(flag: &str, text: &str) -> Result<f64, Error> {
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0.01 && value <= 4096.0 => Ok(value),
        _ => Err(Error::Usage(format!("{flag} must be a number such as 4 or 1.5, not '{text}'"))),
    }
}

pub fn parse_args(args: &[String]) -> Result<Parsed, Error> {
    let (mut cores, mut minutes, mut json) = (None, None, false);
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg, None),
        };
        match name {
            "--" => {
                let command = args[index + 1..].to_vec();
                if command.is_empty() {
                    return Err(Error::Usage("no command given after '--'".to_string()));
                }
                let cores = cores.ok_or_else(|| Error::Usage("--cores is required".to_string()))?;
                return Ok(Parsed::Run(Request { cores, minutes, json, command }));
            }
            "-h" | "--help" => return Ok(Parsed::Help),
            "--json" if inline.is_none() => {
                json = true;
                index += 1;
            }
            "--cores" | "--minutes" => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        args.get(index)
                            .map(String::as_str)
                            .ok_or_else(|| Error::Usage(format!("{name} needs a value")))?
                    }
                };
                let value = parse_number(name, value)?;
                if name == "--cores" {
                    cores = Some(value);
                } else {
                    minutes = Some(value);
                }
                index += 1;
            }
            _ if arg.starts_with('-') => return Err(Error::Usage(format!("unknown option '{arg}'"))),
            _ => {
                return Err(Error::Usage(format!(
                    "put '--' before the command: loadgate reserve --cores N -- {arg} ..."
                )))
            }
        }
    }
    Err(Error::Usage("no command given; put it after '--'".to_string()))
}

/// The configured limits a request must keep, checked before anything else.
/// Returns the shared limit and the reservation's length in minutes.
pub fn check_limits(settings: &crate::config::AgentSlices, request: &Request) -> Result<(f64, f64), Error> {
    let (Some(limit), Some(most)) = (settings.max_cores, settings.reserve_ceiling()) else {
        return Err(Error::Config(
            "no shared limit is set (agent_slices.max_cores), so there is nothing to reserve from; \
             use `loadgate capped` for a plain quota"
                .to_string(),
        ));
    };
    if request.cores > most + 1e-9 {
        return Err(Error::Config(format!(
            "--cores {} is more than the {most:.2} cores one reservation may take (agent_slices.reserve_max_cores)",
            request.cores
        )));
    }
    let minutes = request.minutes.unwrap_or(settings.reserve_max_minutes);
    if minutes > settings.reserve_max_minutes + 1e-9 {
        return Err(Error::Config(format!(
            "--minutes {minutes} is longer than the {} minutes a reservation may last (agent_slices.reserve_max_minutes)",
            settings.reserve_max_minutes
        )));
    }
    Ok((limit, minutes))
}

/// The counters of a cgroup's `cpu.stat` the report uses.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Counters {
    pub usage_usec: u64,
    pub periods: u64,
    pub throttled: u64,
    pub throttled_usec: u64,
}

impl Counters {
    pub fn parse(cpu_stat: &str) -> Counters {
        let mut counters = Counters::default();
        for line in cpu_stat.lines() {
            let Some((key, value)) = line.split_once(' ') else { continue };
            let value = value.trim().parse().unwrap_or(0);
            match key {
                "usage_usec" => counters.usage_usec = value,
                "nr_periods" => counters.periods = value,
                "nr_throttled" => counters.throttled = value,
                "throttled_usec" => counters.throttled_usec = value,
                _ => {}
            }
        }
        counters
    }

    fn read(cgroup: &Path) -> Counters {
        std::fs::read_to_string(cgroup.join("cpu.stat"))
            .map(|text| Counters::parse(&text))
            .unwrap_or_default()
    }

    fn since(self, earlier: Counters) -> Counters {
        Counters {
            usage_usec: self.usage_usec.saturating_sub(earlier.usage_usec),
            periods: self.periods.saturating_sub(earlier.periods),
            throttled: self.throttled.saturating_sub(earlier.throttled),
            throttled_usec: self.throttled_usec.saturating_sub(earlier.throttled_usec),
        }
    }
}

/// What the closing report is made from.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub cores: f64,
    pub reserved_seconds: f64,
    pub run_seconds: f64,
    /// Why the reservation ended.
    pub ended: String,
    /// Whether it lasted as long as the command.
    pub whole_run: bool,
    /// Counters over the reserved time, and over the rest of the run.
    pub reserved: Counters,
    pub after: Counters,
    /// Whether the slice's quota read `cores` at every look while reserved.
    pub quota_held: bool,
    /// A different quota seen while reserved (None: unlimited or unread).
    pub other_quota: Option<Option<f64>>,
    pub exit_code: i32,
}

fn cores_text(cores: f64) -> String {
    if cores == 1.0 {
        "1 core".to_string()
    } else {
        format!("{cores} cores")
    }
}

fn duration(seconds: f64) -> String {
    let whole = seconds.round() as u64;
    match (whole / 3600, whole / 60 % 60, whole % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

fn throttling(counters: &Counters, seconds: f64) -> String {
    let average = if seconds > 0.0 { counters.usage_usec as f64 / 1e6 / seconds } else { 0.0 };
    if counters.periods == 0 {
        return format!("never throttled; {average:.2} cores used on average");
    }
    format!(
        "throttled in {} of {} CPU periods ({:.1}%), {:.1} s in all; {average:.2} cores used on average",
        counters.throttled,
        counters.periods,
        100.0 * counters.throttled as f64 / counters.periods as f64,
        counters.throttled_usec as f64 / 1e6,
    )
}

/// The closing report, for people.
pub fn render(outcome: &Outcome) -> String {
    let cores = cores_text(outcome.cores);
    let mut lines = Vec::new();
    if outcome.whole_run {
        lines.push(format!(
            "loadgate reserve: {cores} held for the whole run ({}).",
            duration(outcome.run_seconds)
        ));
        lines.push(format!("  The run was {}.", throttling(&outcome.reserved, outcome.reserved_seconds)));
    } else {
        lines.push(format!(
            "loadgate reserve: {cores} held for the first {} of the {} run; the reservation ended because {}.",
            duration(outcome.reserved_seconds),
            duration(outcome.run_seconds),
            outcome.ended
        ));
        lines.push(format!(
            "  While reserved the run was {}.",
            throttling(&outcome.reserved, outcome.reserved_seconds)
        ));
        lines.push(format!(
            "  After the reservation it was {}.",
            throttling(&outcome.after, outcome.run_seconds - outcome.reserved_seconds)
        ));
    }
    lines.push(match (outcome.quota_held, outcome.whole_run) {
        (false, _) => format!(
            "  The quota was not {cores} all the time (it read {}), so the measurement does not count.",
            match outcome.other_quota {
                Some(Some(other)) => format!("{other:.2} cores"),
                _ => "unlimited".to_string(),
            }
        ),
        (true, true) => "  The share stayed fixed for the whole run, so the measurement counts.".to_string(),
        (true, false) => format!(
            "  Only the first {} ran at a fixed share; count measurements from that part only.",
            duration(outcome.reserved_seconds)
        ),
    });
    lines.join("\n")
}

/// The closing report as JSON.
pub fn render_json(outcome: &Outcome) -> String {
    let counters = |c: &Counters| {
        serde_json::json!({
            "usage_seconds": c.usage_usec as f64 / 1e6,
            "periods": c.periods,
            "throttled_periods": c.throttled,
            "throttled_fraction": if c.periods > 0 { c.throttled as f64 / c.periods as f64 } else { 0.0 },
            "throttled_seconds": c.throttled_usec as f64 / 1e6,
        })
    };
    serde_json::json!({
        "cores": outcome.cores,
        "reserved_seconds": outcome.reserved_seconds,
        "run_seconds": outcome.run_seconds,
        "whole_run": outcome.whole_run,
        "ended": outcome.ended,
        "quota_held": outcome.quota_held,
        "counts": outcome.quota_held && outcome.whole_run,
        "reserved": counters(&outcome.reserved),
        "after": counters(&outcome.after),
        "exit_code": outcome.exit_code,
    })
    .to_string()
}

/// Write to stderr, ignoring failure: the terminal may be gone.
fn say(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// `words` as one shell command line, quoted where needed.
pub(crate) fn quote(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c)) {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn local_clock(epoch: f64) -> String {
    let seconds = epoch as libc::time_t;
    // SAFETY: localtime_r fills the zeroed struct it is given.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut tm).is_null() {
            return format!("{epoch:.0}");
        }
        tm
    };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// The reservation being made: its lock, record and slice. Dropping it
/// before the command has started gives everything back.
struct Pending {
    state: PathBuf,
    hold: Option<Hold>,
}

impl Pending {
    fn release(&mut self) {
        if self.hold.take().is_some() {
            reservation::remove_reservation(&self.state);
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.release();
    }
}

fn retire_if_empty(manager: &Path, slice: &str) {
    let events = std::fs::read_to_string(manager.join(slice).join("cgroup.events")).unwrap_or_default();
    if super::parse_populated(&events) == Some(false) {
        let _ = retire_slice(slice);
    }
}

/// Wait for the watcher to acknowledge reservation `id`, or say why not.
fn await_watcher(state: &Path, id: &str, interval: u64) -> Result<(), Error> {
    let waited = Instant::now();
    let patience = Duration::from_secs(2 * interval + 10);
    loop {
        if let Some(beat) = reservation::read_heartbeat(state) {
            if beat.acknowledged.as_deref() == Some(id) {
                return Ok(());
            }
            if let Some(ended) = beat.ended.filter(|ended| ended.id == id) {
                return Err(Error::Refused(format!("the watcher refused the reservation: {}", ended.reason)));
            }
        }
        if waited.elapsed() > patience {
            return Err(Error::Refused(format!(
                "the slice watcher did not put the reservation in force within {}s. It may be a build \
                 from before reservations; install the new loadgate and rerun `loadgate slices install`",
                patience.as_secs()
            )));
        }
        std::thread::sleep(POLL);
    }
}

/// A reservation the watcher has put in force, before its command starts.
struct Made {
    state: PathBuf,
    manager: PathBuf,
    pending: Pending,
    record: Reservation,
    minutes: f64,
    /// The slice is this run's own and is retired when it empties; false
    /// for the builds slice, which other builds share.
    own_slice: bool,
}

/// Check the request, take the lock, write the reservation and wait until
/// the watcher has lowered the other slices. `shared_slice`: reserve that
/// slice instead of one of this run's own.
fn make(request: &Request, shared_slice: Option<&str>) -> Result<Made, Error> {
    let settings = super::load_settings().map_err(|err| Error::Config(err.to_string()))?;
    let (limit, minutes) = check_limits(&settings, request)?;
    let state = reservation::dir().ok_or_else(|| Error::Config("HOME is not set".to_string()))?;
    let beat = reservation::read_heartbeat(&state)
        .filter(|beat| beat.fresh(crate::ledger::now()))
        .ok_or_else(|| {
            Error::Refused(format!(
                "the slice watcher is not running, or is a build from before reservations (no recent \
                 heartbeat in {}); install the current loadgate and run `loadgate slices install`",
                state.display()
            ))
        })?;
    let hold = Hold::try_take(&state)
        .map_err(|err| Error::Refused(format!("cannot take the reservation lock in {}: {err}", state.display())))?
        .ok_or_else(|| {
            Error::Refused(match reservation::read_reservation(&state) {
                Some(other) => format!(
                    "another reservation is running: {} for `{}` (process {}) until {}",
                    cores_text(other.cores),
                    other.command,
                    other.pid,
                    local_clock(other.deadline)
                ),
                None => "another reservation is being made; try again in a moment".to_string(),
            })
        })?;
    let pid = std::process::id();
    let own_slice = shared_slice.is_none();
    let slice = shared_slice.map_or_else(|| reserve_slice(&settings, pid), str::to_string);
    let mut pending = Pending { state: state.clone(), hold: Some(hold) };
    let manager = locate().map_err(|err| Error::Refused(err.to_string()))?;
    let others = scan_watched(&manager, &settings)
        .map_err(|err| Error::Refused(err.to_string()))?
        .into_iter()
        .filter(|other| other.name != slice)
        .filter(|other| !(is_reserve_slice(&settings, &other.name) && other.populated == Some(false)))
        .count();
    room_for(limit, settings.min_cores, request.cores, others).map_err(Error::Refused)?;

    let started = crate::ledger::now();
    let record = Reservation {
        id: format!("{pid}-{}", (started * 1000.0) as u64),
        pid,
        slice,
        cores: request.cores,
        started,
        // Room for the watcher's answer; set again when the command starts.
        deadline: started + minutes * 60.0 + 60.0,
        command: quote(&request.command),
    };
    write_record(&state, &record)?;
    if let Err(err) = await_watcher(&state, &record.id, beat.interval_seconds) {
        pending.release();
        if own_slice {
            retire_if_empty(&manager, &record.slice);
        }
        return Err(err);
    }
    Ok(Made { state, manager, pending, record, minutes, own_slice })
}

fn write_record(state: &Path, record: &Reservation) -> Result<(), Error> {
    reservation::write_reservation(state, record)
        .map_err(|err| Error::Refused(format!("cannot write the reservation in {}: {err}", state.display())))
}

/// Why a live reservation must end now, if it must.
fn end_reason(made: &Made, elapsed: Duration) -> Option<String> {
    if elapsed.as_secs_f64() >= made.minutes * 60.0 {
        return Some(format!("its {} ran out", duration(made.minutes * 60.0)));
    }
    if crate::meter::hung_up() {
        return Some("the terminal closed".to_string());
    }
    let beat = reservation::read_heartbeat(&made.state);
    if let Some(ended) = beat.as_ref().and_then(|b| b.ended.clone()).filter(|e| e.id == made.record.id) {
        return Some(format!("the watcher ended it: {}", ended.reason));
    }
    if beat.is_none_or(|b| !b.fresh(crate::ledger::now())) {
        return Some("the slice watcher stopped".to_string());
    }
    None
}

/// What the reserved part of a run saw, gathered while it lasts.
#[derive(Default)]
struct Watch {
    /// Seconds into the run, counters and reason when the reservation ended.
    window: Option<(f64, Counters, String)>,
    quota_held: bool,
    other_quota: Option<Option<f64>>,
    /// A differing quota seen at the last look, not yet counted.
    suspect: Option<Option<f64>>,
}

impl Watch {
    /// One look while the reservation is live.
    fn look(&mut self, made: &mut Made, cgroup: &Path, elapsed: Duration) {
        if let Some(reason) = end_reason(made, elapsed) {
            self.window = Some((elapsed.as_secs_f64(), Counters::read(cgroup), reason.clone()));
            made.pending.release();
            say(&format!(
                "loadgate reserve: the reservation ended because {reason}; the command keeps running without a reserved share."
            ));
            return;
        }
        // A quota seen to differ counts only if the reservation is still on
        // at the next look: when the watcher ends it, the quota can move a
        // moment before the reason can be read.
        if let Some(quota) = self.suspect.take() {
            self.quota_held = false;
            self.other_quota = Some(quota);
        }
        let quota = std::fs::read_to_string(cgroup.join("cpu.max")).ok().map(|text| parse_cpu_max(&text));
        if let Some(quota) = quota {
            if quota.is_none_or(|cores| (cores - made.record.cores).abs() >= 0.005) {
                self.suspect = Some(quota);
            }
        }
    }
}

/// The builds slice plan for a reserved command: None when the builds
/// slice is off or cannot be made ready, so the run gets a slice of its own.
fn build_plan() -> Option<builds::Build> {
    let build = crate::config::Config::load().ok().and_then(|config| builds::prepare_heavy(&config))?;
    match build.prepare_slice() {
        Ok(()) => Some(build),
        Err(reason) => {
            say(&format!("loadgate reserve: running outside the builds slice: {reason}"));
            None
        }
    }
}

/// Start the reserved command: in the builds slice through `build`, else
/// with `systemd-run` in the reserved slice.
fn start(made: &Made, build: Option<&builds::Build>, command: &[String]) -> Result<(Child, Option<Box<dyn builds::RunWatch>>), Error> {
    if let Some(build) = build {
        let program: Vec<OsString> = command.iter().map(Into::into).collect();
        match build.spawn(&program, &[format!("CPUWeight={TOP_WEIGHT}")]) {
            Ok(scoped) => return Ok((scoped.child, Some(scoped.watch))),
            Err(reason) => say(&format!("loadgate reserve: cannot watch the build in its own scope: {reason}")),
        }
    }
    let child = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={}", made.record.slice))
        .arg("--")
        .args(command)
        .spawn()
        .map_err(|err| Error::Start(format!("cannot start systemd-run: {err}")))?;
    Ok((child, None))
}

/// Make the reservation and run the command; returns its exit status.
fn run(request: Request) -> Result<u8, Error> {
    // The run asked for cores of this machine: no check in it goes elsewhere.
    std::env::set_var(crate::config::STAY_VARIABLE, "it runs in a reservation");
    let build = build_plan();
    let text = quote(&request.command);
    if let Some(build) = &build {
        if let Err(code) = build.wait_for_memory(&text) {
            return Ok(code);
        }
    }
    let mut made = make(&request, build.as_ref().map(builds::Build::slice))?;
    let clock = Instant::now();
    made.record.deadline = crate::ledger::now() + made.minutes * 60.0;
    write_record(&made.state, &made.record)?;
    let cgroup = made.manager.join(&made.record.slice);
    let before = Counters::read(&cgroup);
    let (mut child, run_watch) = start(&made, build.as_ref(), &request.command)?;
    crate::meter::forward_signals_to(child.id() as i32);

    let mut watch = Watch { quota_held: true, ..Watch::default() };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if watch.window.is_none() {
            watch.look(&mut made, &cgroup, clock.elapsed());
        }
        std::thread::sleep(POLL);
    };
    let run_seconds = clock.elapsed().as_secs_f64();
    let last = Counters::read(&cgroup);
    made.pending.release();
    let exit_code = match status {
        Some(status) => status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1),
        None => 1,
    };
    if let (Some(build), Some(run_watch)) = (&build, run_watch) {
        build.report_end(&run_watch.finish(exit_code), &text);
    }
    let whole_run = watch.window.is_none();
    let (reserved_seconds, at_end, ended) =
        watch.window.unwrap_or((run_seconds, last, "the command ended".to_string()));
    let outcome = Outcome {
        cores: request.cores,
        reserved_seconds,
        run_seconds,
        ended,
        whole_run,
        reserved: at_end.since(before),
        after: last.since(at_end),
        quota_held: watch.quota_held,
        other_quota: watch.other_quota,
        exit_code,
    };
    if made.own_slice {
        // Give the scope a moment to empty before retiring the slice.
        std::thread::sleep(POLL);
        retire_if_empty(&made.manager, &made.record.slice);
    }
    say(&if request.json { render_json(&outcome) } else { render(&outcome) });
    Ok(exit_code.clamp(0, 255) as u8)
}

/// Exit status: the command's, or 2, 75 or 126 (see USAGE).
pub fn command(args: &[String]) -> u8 {
    let result = parse_args(args).and_then(|parsed| match parsed {
        Parsed::Help => {
            print!("{USAGE}");
            Ok(0)
        }
        Parsed::Run(request) => run(request),
    });
    match result {
        Ok(code) => code,
        Err(err) => {
            say(&format!("loadgate reserve: {err}"));
            match err {
                Error::Usage(_) | Error::Config(_) => 2,
                Error::Refused(_) => EXIT_REFUSED,
                Error::Start(_) => 126,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentSlices;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    fn request(words: &[&str]) -> Request {
        match parse_args(&args(words)).unwrap() {
            Parsed::Run(request) => request,
            Parsed::Help => panic!("unexpected help"),
        }
    }

    #[test]
    fn reserve_arguments_parse_in_both_forms() {
        let parsed = request(&["--cores", "4", "--minutes=10", "--json", "--", "game", "--cores", "9"]);
        assert_eq!(parsed.cores, 4.0);
        assert_eq!(parsed.minutes, Some(10.0));
        assert!(parsed.json);
        assert_eq!(parsed.command, args(&["game", "--cores", "9"]));
        assert_eq!(request(&["--cores=1.5", "--", "x"]).minutes, None);
        assert_eq!(parse_args(&args(&["--help"])).unwrap(), Parsed::Help);
    }

    #[test]
    fn reserve_bad_arguments_are_rejected() {
        for bad in [
            &[][..],
            &["--cores", "4"],
            &["--", "game"],
            &["--cores", "0", "--", "game"],
            &["--cores", "lots", "--", "game"],
            &["--cores", "4", "--minutes", "--", "game"],
            &["--cores", "4", "--bogus", "--", "game"],
            &["--cores", "4", "game"],
            &["--json=yes", "--cores", "4", "--", "game"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn reserve_limits_follow_the_configuration() {
        let mut settings = AgentSlices::default();
        let ask = |cores: f64, minutes: Option<f64>| Request { cores, minutes, json: false, command: args(&["x"]) };
        assert!(matches!(check_limits(&settings, &ask(2.0, None)), Err(Error::Config(_))), "no shared limit");
        settings.max_cores = Some(12.0);
        assert_eq!(check_limits(&settings, &ask(8.0, None)).unwrap(), (12.0, 15.0));
        assert!(check_limits(&settings, &ask(8.5, None)).is_err(), "over two thirds");
        assert_eq!(check_limits(&settings, &ask(4.0, Some(5.0))).unwrap(), (12.0, 5.0));
        assert!(check_limits(&settings, &ask(4.0, Some(16.0))).is_err(), "over the time limit");
        settings.reserve_max_cores = Some(10.0);
        assert!(check_limits(&settings, &ask(10.0, None)).is_ok());
    }

    #[test]
    fn cpu_stat_counters_parse_and_subtract() {
        let text = "usage_usec 9000000\nuser_usec 1\nnr_periods 120\nnr_throttled 6\nthrottled_usec 300000\n";
        let now = Counters::parse(text);
        assert_eq!(now, Counters { usage_usec: 9_000_000, periods: 120, throttled: 6, throttled_usec: 300_000 });
        let earlier = Counters { usage_usec: 1_000_000, periods: 20, throttled: 1, throttled_usec: 0 };
        assert_eq!(now.since(earlier).periods, 100);
        assert_eq!(now.since(earlier).throttled, 5);
    }

    fn outcome(whole_run: bool, quota_held: bool) -> Outcome {
        Outcome {
            cores: 4.0,
            reserved_seconds: if whole_run { 130.0 } else { 900.0 },
            run_seconds: if whole_run { 130.0 } else { 1000.0 },
            ended: if whole_run { "the command ended".into() } else { "its 15m 0s ran out".into() },
            whole_run,
            reserved: Counters { usage_usec: 260_000_000, periods: 1300, throttled: 13, throttled_usec: 400_000 },
            after: Counters::default(),
            quota_held,
            other_quota: if quota_held { None } else { Some(Some(2.5)) },
            exit_code: 0,
        }
    }

    #[test]
    fn report_says_how_much_was_throttled_and_whether_it_counts() {
        let whole = render(&outcome(true, true));
        assert!(whole.contains("4 cores held for the whole run (2m 10s)"), "{whole}");
        assert!(whole.contains("throttled in 13 of 1300 CPU periods (1.0%), 0.4 s in all; 2.00 cores"), "{whole}");
        assert!(whole.contains("so the measurement counts"), "{whole}");
        let part = render(&outcome(false, true));
        assert!(part.contains("for the first 15m 0s of the 16m 40s run"), "{part}");
        assert!(part.contains("count measurements from that part only"), "{part}");
        assert!(part.contains("After the reservation it was never throttled"), "{part}");
        let mut one = outcome(true, true);
        one.cores = 1.0;
        assert!(render(&one).contains("1 core held"), "{}", render(&one));
        let moved = render(&outcome(true, false));
        assert!(moved.contains("it read 2.50 cores), so the measurement does not count"), "{moved}");
        let json: serde_json::Value = serde_json::from_str(&render_json(&outcome(true, true))).unwrap();
        assert_eq!(json["counts"], true);
        assert_eq!(json["reserved"]["throttled_periods"], 13);
    }

    #[test]
    fn commands_are_quoted_for_the_record() {
        assert_eq!(quote(&args(&["game", "--level", "two words", "it's"])), "game --level 'two words' 'it'\\''s'");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(45.2), "45s");
        assert_eq!(duration(130.0), "2m 10s");
        assert_eq!(duration(3720.0), "1h 2m");
    }
}
