//! The ledger: what each command signature has cost. See docs/design.md
//! section "The ledger".
//!
//! Raw measurements are appended to `runs.log` by the meter. `fold` reads
//! the lines added since the last fold and merges them into `ledger.json`,
//! which is replaced atomically. One lock file serialises folds and keeps
//! appends out of the way while the log is read or rotated, so about ten
//! sessions can do this at once.

use crate::config::Config;
use crate::seed::Rules;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

mod report;
pub(crate) use report::{parse_duration, read_logs};

pub const KEPT_RUNS: usize = 8;
pub const FORGET_AFTER_SECONDS: f64 = 30.0 * 24.0 * 3600.0;
/// `runs.log` is moved to `runs.log.1` once it is larger than this.
pub const ROTATE_BYTES: u64 = 8 * 1024 * 1024;
/// How long `hook post` waits between folds of `runs.log` into `ledger.json`.
pub const FOLD_INTERVAL_SECONDS: f64 = 300.0;
const PRUNE_INTERVAL_SECONDS: f64 = 24.0 * 3600.0;

/// One measured Bash tool call, as the meter writes it to `runs.log`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Start time, seconds since the epoch.
    pub t: f64,
    pub session: Option<String>,
    pub cwd: Option<String>,
    /// Main worktree root of the repository the command ran in.
    pub root: Option<String>,
    /// The command text (shortened when very long).
    pub cmd: String,
    /// Signature the cost is credited to; None when every segment is trivial.
    pub target: Option<String>,
    pub wall: f64,
    pub user: f64,
    pub sys: f64,
    pub status: i32,
    /// Largest resident memory of any one process of the run, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rss: Option<u64>,
    /// Peak memory of the whole run, its build servers included, when it ran
    /// in the builds slice (the scope's `memory.peak`), in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak: Option<u64>,
}

impl Record {
    /// The best measure of the run's memory: the larger of the scope's peak
    /// and the largest process. The scope is sampled while it lives, so a
    /// run shorter than one sample can show less than its own process.
    pub fn memory(&self) -> Option<u64> {
        self.memory_peak.max(self.max_rss)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub t: f64,
    pub cpu: f64,
    pub wall: f64,
    /// Peak memory in bytes (`Record::memory`); None for runs measured
    /// before loadgate recorded memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub root: Option<String>,
    pub signature: String,
    /// Oldest first; at most `KEPT_RUNS`.
    pub runs: Vec<Run>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub version: u32,
    /// How much of `runs.log` has been merged already.
    #[serde(default)]
    pub folded_bytes: u64,
    /// Start time of the newest run ever merged; shows that metering works.
    #[serde(default)]
    pub last_run: f64,
    #[serde(default)]
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Light,
    Heavy,
    Saturating,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Light => "light",
            Class::Heavy => "heavy",
            Class::Saturating => "saturating",
        }
    }
}

/// The evidence a class is derived from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    /// 90th-percentile CPU seconds over the kept runs (nearest rank).
    pub p90_cpu: f64,
    /// Total CPU seconds over total wall seconds: the cores the command
    /// holds while it runs. Weighted by time, so a quick filtered run does
    /// not hide a full sweep.
    pub cores: f64,
}

impl Entry {
    pub fn stats(&self) -> Stats {
        let mut cpu: Vec<f64> = self.runs.iter().map(|run| run.cpu).collect();
        cpu.sort_by(|a, b| a.total_cmp(b));
        let p90_cpu = if cpu.is_empty() {
            0.0
        } else {
            let rank = (0.9 * cpu.len() as f64).ceil() as usize;
            cpu[rank.clamp(1, cpu.len()) - 1]
        };
        let total_cpu: f64 = cpu.iter().sum();
        let total_wall: f64 = self.runs.iter().map(|run| run.wall).sum();
        let cores = if total_wall >= 0.05 { total_cpu / total_wall } else { 0.0 };
        Stats { p90_cpu, cores }
    }

    /// heavy: p90 CPU seconds and cores both reach their thresholds.
    /// saturating: heavy, and cores reach `saturate_cores`.
    pub fn class(&self, config: &Config) -> Class {
        let stats = self.stats();
        let heavy = stats.p90_cpu >= config.heavy_cpu_seconds && stats.cores >= config.heavy_cores;
        if heavy && stats.cores >= config.saturate_cores {
            Class::Saturating
        } else if heavy {
            Class::Heavy
        } else {
            Class::Light
        }
    }

    /// The largest peak memory of the kept runs, in bytes.
    pub fn peak_memory(&self) -> Option<u64> {
        self.runs.iter().filter_map(|run| run.memory).max()
    }

    fn last_seen(&self) -> f64 {
        self.runs.last().map(|run| run.t).unwrap_or(0.0)
    }
}

impl Ledger {
    pub fn find(&self, root: Option<&str>, signature: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.root.as_deref() == root && entry.signature == signature)
    }

    pub(crate) fn add(&mut self, record: &Record) {
        self.last_run = self.last_run.max(record.t);
        let signature = match &record.target {
            Some(signature) => signature,
            None => return,
        };
        let run = Run { t: record.t, cpu: record.user + record.sys, wall: record.wall, memory: record.memory() };
        let index = self
            .entries
            .iter()
            .position(|entry| entry.root == record.root && entry.signature == *signature);
        let entry = match index {
            Some(index) => &mut self.entries[index],
            None => {
                self.entries.push(Entry {
                    root: record.root.clone(),
                    signature: signature.clone(),
                    runs: Vec::new(),
                });
                self.entries.last_mut().expect("just pushed")
            }
        };
        entry.runs.push(run);
        entry.runs.sort_by(|a, b| a.t.total_cmp(&b.t));
        if entry.runs.len() > KEPT_RUNS {
            let excess = entry.runs.len() - KEPT_RUNS;
            entry.runs.drain(..excess);
        }
    }

    fn prune(&mut self, now: f64) {
        self.entries
            .retain(|entry| !entry.runs.is_empty() && now - entry.last_seen() <= FORGET_AFTER_SECONDS);
    }
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// `$LOADGATE_STATE_DIR`, else `$XDG_STATE_HOME/loadgate`, else
/// `~/.local/state/loadgate`.
pub fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LOADGATE_STATE_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let base = match std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".local").join("state"),
    };
    Some(base.join("loadgate"))
}

pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// An advisory lock on the state directory, released when dropped.
struct Lock {
    _file: File,
}

impl Lock {
    fn take(dir: &Path, exclusive: bool) -> std::io::Result<Lock> {
        std::fs::create_dir_all(dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        let operation = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
        loop {
            // SAFETY: flock on a file descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
                return Ok(Lock { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// Append one record to `runs.log`.
pub fn append(dir: &Path, record: &Record) -> std::io::Result<()> {
    let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    line.push('\n');
    let direct = (|| {
        let _lock = Lock::take(dir, false)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("runs.log"))?;
        file.write_all(line.as_bytes())
    })();
    // A sandboxed harness (Codex workspace-write) cannot write to the state
    // directory but can write to the temporary directory: leave the record
    // there for the next fold, which runs outside the sandbox.
    direct.or_else(|err| spool(dir, &line).map_err(|_| err))
}

/// Where records wait when the state directory is not writable. One
/// directory per user and state directory.
pub fn spool_dir(dir: &Path) -> PathBuf {
    // FNV-1a of the state directory path keeps trial directories apart.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in dir.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("loadgate-spool-{uid}-{hash:016x}"))
}

fn spool(dir: &Path, line: &str) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let spool = spool_dir(dir);
    if !spool.is_dir() {
        std::fs::DirBuilder::new().mode(0o700).create(&spool)?;
    }
    let name = format!("{}-{}.json", std::process::id(), (now() * 1e6) as u64);
    let temporary = spool.join(format!(".{name}.tmp"));
    std::fs::write(&temporary, line)?;
    std::fs::rename(&temporary, spool.join(name))
}

/// Move spooled records into `runs.log`. Called with the exclusive lock.
fn collect_spool(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let spool = spool_dir(dir);
    // Only a directory this user owns: the temporary directory is shared.
    // SAFETY: getuid has no failure mode.
    let uid = unsafe { libc::getuid() };
    match std::fs::symlink_metadata(&spool) {
        Ok(metadata) if metadata.is_dir() && metadata.uid() == uid => {}
        _ => return,
    }
    let entries = match std::fs::read_dir(&spool) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        // One record per file; anything else is dropped.
        let line = text.trim();
        if serde_json::from_str::<Record>(line).is_ok() {
            let appended = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("runs.log"))
                .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
            if appended.is_err() {
                return; // keep the spool for a later fold
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn read_ledger(dir: &Path) -> Ledger {
    // A missing or unreadable ledger means starting again: the gate fails
    // open, and the log still holds the measurements.
    std::fs::read(dir.join("ledger.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The ledger as last folded, without taking the lock. For the gate.
/// None when the file exists but cannot be read or understood; a missing
/// file is an empty ledger.
pub fn load(dir: &Path) -> Option<Ledger> {
    match std::fs::read(dir.join("ledger.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(Ledger::default()),
        Err(_) => None,
    }
}

/// Write a file aside and rename it, so a reader never sees half of it.
pub fn replace(file: &Path, text: &str) -> std::io::Result<()> {
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    let result = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, file));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn write_ledger(dir: &Path, ledger: &Ledger) -> std::io::Result<()> {
    replace(&dir.join("ledger.json"), &serde_json::to_string(ledger).map_err(std::io::Error::other)?)
}

/// Merge the records added to `runs.log` since the last fold into
/// `ledger.json`, and return the ledger.
pub fn fold(dir: &Path, now: f64) -> std::io::Result<Ledger> {
    let _lock = Lock::take(dir, true)?;
    collect_spool(dir);
    let mut ledger = read_ledger(dir);
    let log_path = dir.join("runs.log");
    let size = std::fs::metadata(&log_path).map(|metadata| metadata.len()).unwrap_or(0);
    if size < ledger.folded_bytes {
        ledger.folded_bytes = 0; // the log was replaced
    }
    let entries_before = ledger.entries.len();
    let mut changed = false;

    if size > ledger.folded_bytes {
        let mut file = File::open(&log_path)?;
        file.seek(SeekFrom::Start(ledger.folded_bytes))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        // Whole lines only; with the lock held there should be no partial one.
        let complete = bytes.iter().rposition(|&byte| byte == b'\n').map(|last| last + 1).unwrap_or(0);
        for line in bytes[..complete].split(|&byte| byte == b'\n') {
            if let Ok(record) = serde_json::from_slice::<Record>(line) {
                ledger.add(&record);
            }
        }
        ledger.folded_bytes += complete as u64;
        changed = complete > 0;
    }

    ledger.prune(now);
    changed |= ledger.entries.len() != entries_before;

    if size > ROTATE_BYTES && ledger.folded_bytes == size {
        std::fs::rename(&log_path, dir.join("runs.log.1"))?;
        ledger.folded_bytes = 0;
        changed = true;
    }
    if changed {
        ledger.version = 1;
        write_ledger(dir, &ledger)?;
    }
    Ok(ledger)
}

/// Fold `runs.log` into `ledger.json` only when due: missing ledger, log
/// ready to rotate, or older than `FOLD_INTERVAL_SECONDS` with a newer log
/// (or over a day old for 30-day pruning). Always drains spooled records.
pub fn fold_if_due(dir: &Path, now: f64) -> std::io::Result<()> {
    if std::fs::symlink_metadata(spool_dir(dir)).is_ok() {
        let _lock = Lock::take(dir, true)?;
        collect_spool(dir);
    }
    let mtime = |meta: &std::fs::Metadata| {
        meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
    };
    if let Ok(ledger_meta) = std::fs::metadata(dir.join("ledger.json")) {
        let log_meta = std::fs::metadata(dir.join("runs.log")).ok();
        let needs_rotate = log_meta.as_ref().is_some_and(|m| m.len() > ROTATE_BYTES);
        if let Some(ledger_t) = (!needs_rotate).then(|| mtime(&ledger_meta)).flatten() {
            let age = now - ledger_t;
            let log_newer = log_meta.as_ref().and_then(mtime).is_some_and(|t| t >= ledger_t);
            if (0.0..FOLD_INTERVAL_SECONDS).contains(&age) || (!log_newer && (0.0..PRUNE_INTERVAL_SECONDS).contains(&age)) {
                return Ok(());
            }
        }
    }
    fold(dir, now)?;
    Ok(())
}

/// Remove every entry with this signature. Returns how many were removed.
pub fn forget(dir: &Path, signature: &str) -> std::io::Result<usize> {
    let _lock = Lock::take(dir, true)?;
    let mut ledger = read_ledger(dir);
    let before = ledger.entries.len();
    ledger.entries.retain(|entry| entry.signature != signature);
    let removed = before - ledger.entries.len();
    if removed > 0 {
        write_ledger(dir, &ledger)?;
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// `loadgate ledger`
// ---------------------------------------------------------------------------

/// Local time as `YYYY-MM-DD HH:MM`.
pub(crate) fn local_time(epoch: f64) -> String {
    let seconds = epoch as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed struct it is given.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut tm).is_null() {
            return "?".to_string();
        }
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

fn seconds(value: f64) -> String {
    if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// `rules_for` gives the seed list and repository file that apply to a
/// repository root.
/// Bytes as GB above one GB, else MB: `12.3 GB`, `640 MB`.
fn memory_text(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

pub fn render(ledger: &Ledger, config: &Config, rules_for: &dyn Fn(Option<&str>) -> Rules) -> String {
    let mut out = String::new();
    if ledger.entries.is_empty() {
        out.push_str("The ledger is empty: no command has been measured yet.\n");
    } else {
        let mut entries: Vec<&Entry> = ledger.entries.iter().collect();
        entries.sort_by(|a, b| {
            b.stats()
                .p90_cpu
                .total_cmp(&a.stats().p90_cpu)
                .then(a.signature.cmp(&b.signature))
        });
        let rows: Vec<[String; 10]> = entries
            .iter()
            .map(|entry| {
                let stats = entry.stats();
                let last = entry.runs.last();
                let (class, source) = rules_for(entry.root.as_deref())
                    .classify(&entry.signature, Some(entry), config)
                    .unwrap_or((entry.class(config), crate::seed::Source::Measured));
                [
                    class.name().to_string(),
                    source.name().to_string(),
                    seconds(stats.p90_cpu),
                    format!("{:.1}", stats.cores),
                    entry.peak_memory().map(memory_text).unwrap_or_else(|| "-".to_string()),
                    entry.runs.len().to_string(),
                    last.map(|run| format!("{} / {}", seconds(run.cpu), seconds(run.wall))).unwrap_or_default(),
                    last.map(|run| local_time(run.t)).unwrap_or_default(),
                    entry.signature.clone(),
                    entry.root.clone().unwrap_or_else(|| "-".to_string()),
                ]
            })
            .collect();
        let header = ["CLASS", "FROM", "P90 CPU s", "CORES", "PEAK MEM", "RUNS", "LAST CPU / WALL s", "LAST RUN", "SIGNATURE", "REPOSITORY"];
        let widths: Vec<usize> = (0..header.len())
            .map(|column| {
                rows.iter()
                    .map(|row| row[column].chars().count())
                    .chain([header[column].len()])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let mut line = |cells: &[String]| {
            let text: Vec<String> = cells
                .iter()
                .enumerate()
                .map(|(column, cell)| {
                    // Numbers right-aligned, text left-aligned, last column unpadded.
                    if column == header.len() - 1 {
                        cell.clone()
                    } else if (2..=5).contains(&column) {
                        format!("{cell:>width$}", width = widths[column])
                    } else {
                        format!("{cell:<width$}", width = widths[column])
                    }
                })
                .collect();
            out.push_str(text.join("  ").trim_end());
            out.push('\n');
        };
        line(&header.map(String::from));
        for row in &rows {
            line(row);
        }
    }
    out.push_str(&format!(
        "\nheavy: P90 CPU s >= {} and CORES >= {}. saturating: heavy and CORES >= {}.\n",
        config.heavy_cpu_seconds, config.heavy_cores, config.saturate_cores
    ));
    out.push_str(&format!(
        "Heavy until measured {} times (seed list): {}.\n",
        crate::seed::MEASURED_RUNS,
        Rules::seeds().seed_heavy.join(", ")
    ));
    if ledger.last_run > 0.0 {
        out.push_str(&format!("Last metered command: {}.\n", local_time(ledger.last_run)));
    } else {
        out.push_str("No command has been metered. See the README, \"Recording\".\n");
    }
    out
}

/// What the current repository's `.loadgate.toml` says, or what is wrong
/// with it.
fn repository_note(root: Option<&Path>) -> String {
    let root = match root {
        Some(root) => root,
        None => return String::new(),
    };
    let path = root.join(crate::seed::REPOSITORY_FILE);
    match Rules::load_checked(Some(root)) {
        Err(problem) => format!("Warning: {problem}; the file is ignored.\n"),
        Ok(rules) if rules.repository_heavy.is_empty() && rules.repository_light.is_empty() => String::new(),
        Ok(rules) => {
            let list = |list: &[String]| if list.is_empty() { "none".to_string() } else { list.join(", ") };
            format!(
                "{}: heavy: {}; always light: {}.\n",
                path.display(),
                list(&rules.repository_heavy),
                list(&rules.repository_light)
            )
        }
    }
}

/// `loadgate ledger` and `loadgate ledger forget SIGNATURE`. Returns the
/// process exit code.
pub fn command(args: &[String]) -> u8 {
    if args.first().map(String::as_str) == Some("report") {
        return report::command(&args[1..]);
    }
    let dir = match state_dir() {
        Some(dir) => dir,
        None => {
            eprintln!("loadgate ledger: neither LOADGATE_STATE_DIR, XDG_STATE_HOME nor HOME is set");
            return 1;
        }
    };
    match args.first().map(String::as_str) {
        None => {
            let config = match Config::load() {
                Ok(config) => config,
                Err(err) => {
                    eprintln!("loadgate ledger: {err}");
                    return 2;
                }
            };
            match fold(&dir, now()) {
                Ok(ledger) => {
                    let here = std::env::current_dir().ok().as_deref().and_then(crate::signature::repository_root);
                    print!("{}", render(&ledger, &config, &|root| Rules::load(root.map(Path::new))));
                    print!("{}", repository_note(here.as_deref()));
                    0
                }
                Err(err) => {
                    eprintln!("loadgate ledger: cannot read {}: {err}", dir.display());
                    1
                }
            }
        }
        Some("forget") => {
            // The signature may be given quoted or as separate words.
            let signature = args[1..].join(" ");
            if signature.is_empty() {
                eprintln!("Usage: loadgate ledger forget SIGNATURE");
                return 2;
            }
            match fold(&dir, now()).and_then(|_| forget(&dir, &signature)) {
                Ok(0) => {
                    eprintln!("loadgate ledger: no entry with signature '{signature}'");
                    1
                }
                Ok(removed) => {
                    println!("Removed {removed} entr{} for '{signature}'.", if removed == 1 { "y" } else { "ies" });
                    0
                }
                Err(err) => {
                    eprintln!("loadgate ledger: {err}");
                    1
                }
            }
        }
        Some("-h") | Some("--help") => {
            print!("Usage: loadgate ledger\n       loadgate ledger forget SIGNATURE\n       loadgate ledger report [--since DURATION] [--by signature|project|session] [--top N] [--json]\n");
            0
        }
        Some(other) => {
            eprintln!("loadgate ledger: unknown argument '{other}'\nUsage: loadgate ledger [forget SIGNATURE | report ...]");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loadgate-ledger-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(t: f64, target: &str, cpu: f64, wall: f64) -> Record {
        Record {
            t,
            session: Some("s".to_string()),
            cwd: Some("/repo/sub".to_string()),
            root: Some("/repo".to_string()),
            cmd: format!("{target} --flag"),
            target: Some(target.to_string()),
            wall,
            user: cpu * 0.9,
            sys: cpu * 0.1,
            status: 0,
            max_rss: None,
            memory_peak: None,
        }
    }

    fn entry(runs: &[(f64, f64)]) -> Entry {
        Entry {
            root: None,
            signature: "x".to_string(),
            runs: runs
                .iter()
                .enumerate()
                .map(|(index, &(cpu, wall))| Run { t: index as f64, cpu, wall, memory: None })
                .collect(),
        }
    }

    const NOW: f64 = 1_800_000_000.0;

    #[test]
    fn ledger_record_is_spooled_when_the_state_directory_is_not_writable() {
        // CI runners execute as root, and root ignores the 0o500 permission
        // bit this test relies on, so the spool path cannot be exercised there.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("spool");
        let _ = std::fs::remove_dir_all(spool_dir(&dir));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        append(&dir, &record(NOW - 5.0, "dotnet test", 900.0, 100.0)).unwrap();
        assert!(!dir.join("runs.log").exists());
        assert_eq!(std::fs::read_dir(spool_dir(&dir)).unwrap().count(), 1);
        // The next fold, with the directory writable, takes it in.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.find(Some("/repo"), "dotnet test").unwrap().runs.len(), 1);
        assert_eq!(std::fs::read_dir(spool_dir(&dir)).unwrap().count(), 0);
        // Junk in the spool is dropped, not folded.
        std::fs::write(spool_dir(&dir).join("1-1.json"), "not a record").unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 1);
        let _ = std::fs::remove_dir_all(spool_dir(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_class_follows_the_spec_thresholds() {
        let config = Config::defaults(16);
        // 20 s on 8 cores: 160 CPU seconds, heavy but not saturating.
        assert_eq!(entry(&[(160.0, 20.0)]).class(&config), Class::Heavy);
        // Plenty of CPU seconds but under 3 cores: light.
        assert_eq!(entry(&[(600.0, 400.0)]).class(&config), Class::Light);
        // Many cores but short: light.
        assert_eq!(entry(&[(30.0, 2.0)]).class(&config), Class::Light);
        // 14 of 16 cores for 11 minutes: saturating.
        assert_eq!(entry(&[(14.0 * 660.0, 660.0)]).class(&config), Class::Saturating);
        assert_eq!(entry(&[(0.0, 0.0)]).class(&config), Class::Light);
        assert_eq!(entry(&[]).class(&config), Class::Light);
    }

    #[test]
    fn ledger_one_full_sweep_among_quick_runs_is_still_heavy() {
        let config = Config::defaults(16);
        let mixed = entry(&[(2.0, 2.0), (3.0, 2.5), (2000.0, 180.0), (2.0, 2.0)]);
        let stats = mixed.stats();
        assert_eq!(stats.p90_cpu, 2000.0);
        assert!(stats.cores > 10.0);
        assert_eq!(mixed.class(&config), Class::Heavy);
    }

    #[test]
    fn ledger_p90_is_nearest_rank() {
        let ten: Vec<(f64, f64)> = (1..=10).map(|value| (value as f64, 1.0)).collect();
        assert_eq!(entry(&ten).stats().p90_cpu, 9.0);
        assert_eq!(entry(&ten[..8]).stats().p90_cpu, 8.0);
        assert_eq!(entry(&ten[..1]).stats().p90_cpu, 1.0);
    }

    #[test]
    fn ledger_fold_merges_new_records_once() {
        let dir = scratch("fold");
        append(&dir, &record(NOW - 20.0, "dotnet test", 160.0, 20.0)).unwrap();
        append(&dir, &record(NOW - 10.0, "ls-ish", 0.01, 0.02)).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 2);
        let heavy = ledger.find(Some("/repo"), "dotnet test").unwrap();
        assert_eq!(heavy.runs.len(), 1);
        assert!((heavy.runs[0].cpu - 160.0).abs() < 1e-9);
        assert_eq!(ledger.last_run, NOW - 10.0);

        // Folding again adds nothing; one more record adds one run.
        assert_eq!(fold(&dir, NOW).unwrap(), ledger);
        append(&dir, &record(NOW - 5.0, "dotnet test", 100.0, 20.0)).unwrap();
        let again = fold(&dir, NOW).unwrap();
        assert_eq!(again.find(Some("/repo"), "dotnet test").unwrap().runs.len(), 2);
        assert_eq!(load(&dir), Some(again));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_keeps_the_last_eight_runs() {
        let dir = scratch("eight");
        for index in 0..11 {
            append(&dir, &record(NOW - 100.0 + index as f64, "cargo test", index as f64, 1.0)).unwrap();
        }
        let ledger = fold(&dir, NOW).unwrap();
        let runs = &ledger.entries[0].runs;
        assert_eq!(runs.len(), KEPT_RUNS);
        assert_eq!(runs.first().unwrap().cpu, 3.0);
        assert_eq!(runs.last().unwrap().cpu, 10.0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_same_signature_in_two_repositories_is_two_entries() {
        let dir = scratch("roots");
        let mut other = record(NOW - 1.0, "cargo test", 5.0, 1.0);
        other.root = Some("/elsewhere".to_string());
        append(&dir, &record(NOW - 2.0, "cargo test", 5.0, 1.0)).unwrap();
        append(&dir, &other).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 2);
        assert!(ledger.find(Some("/elsewhere"), "cargo test").is_some());
        assert!(ledger.find(None, "cargo test").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_trivial_records_update_last_run_but_add_no_entry() {
        let dir = scratch("trivial");
        let mut trivial = record(NOW - 1.0, "x", 0.0, 0.0);
        trivial.target = None;
        append(&dir, &trivial).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert!(ledger.entries.is_empty());
        assert_eq!(ledger.last_run, NOW - 1.0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_entries_unseen_for_thirty_days_are_dropped() {
        let dir = scratch("prune");
        append(&dir, &record(NOW - 31.0 * 86400.0, "old thing", 5.0, 1.0)).unwrap();
        append(&dir, &record(NOW - 29.0 * 86400.0, "recent thing", 5.0, 1.0)).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 1);
        assert_eq!(ledger.entries[0].signature, "recent thing");
        // An entry already in the ledger ages out on a later fold.
        let later = fold(&dir, NOW + 2.0 * 86400.0).unwrap();
        assert!(later.entries.is_empty());
        assert!(load(&dir).unwrap().entries.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_damaged_files_do_not_stop_a_fold() {
        let dir = scratch("damaged");
        std::fs::write(dir.join("ledger.json"), "{ not json").unwrap();
        std::fs::write(dir.join("runs.log"), "garbage line\n{\"t\":1}\n").unwrap();
        append(&dir, &record(NOW - 1.0, "cargo test", 5.0, 1.0)).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_partial_last_line_waits_for_the_next_fold() {
        let dir = scratch("partial");
        append(&dir, &record(NOW - 2.0, "a", 5.0, 1.0)).unwrap();
        let full = serde_json::to_string(&record(NOW - 1.0, "b", 5.0, 1.0)).unwrap();
        let (head, tail) = full.split_at(full.len() / 2);
        let mut file = std::fs::OpenOptions::new().append(true).open(dir.join("runs.log")).unwrap();
        file.write_all(head.as_bytes()).unwrap();
        assert_eq!(fold(&dir, NOW).unwrap().entries.len(), 1);
        file.write_all(format!("{tail}\n").as_bytes()).unwrap();
        assert_eq!(fold(&dir, NOW).unwrap().entries.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_missing_log_gives_an_empty_ledger() {
        let dir = scratch("missing");
        let ledger = fold(&dir, NOW).unwrap();
        assert!(ledger.entries.is_empty());
        assert!(!dir.join("ledger.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_truncated_log_is_read_from_the_start() {
        let dir = scratch("truncated");
        append(&dir, &record(NOW - 3.0, "a", 5.0, 1.0)).unwrap();
        append(&dir, &record(NOW - 2.0, "a", 5.0, 1.0)).unwrap();
        fold(&dir, NOW).unwrap();
        std::fs::remove_file(dir.join("runs.log")).unwrap();
        append(&dir, &record(NOW - 1.0, "b", 5.0, 1.0)).unwrap();
        let ledger = fold(&dir, NOW).unwrap();
        assert!(ledger.find(Some("/repo"), "b").is_some());
        assert_eq!(ledger.find(Some("/repo"), "a").unwrap().runs.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_forget_removes_the_signature() {
        let dir = scratch("forget");
        append(&dir, &record(NOW - 2.0, "dotnet test", 5.0, 1.0)).unwrap();
        append(&dir, &record(NOW - 1.0, "cargo test", 5.0, 1.0)).unwrap();
        fold(&dir, NOW).unwrap();
        assert_eq!(forget(&dir, "dotnet test").unwrap(), 1);
        assert_eq!(forget(&dir, "dotnet test").unwrap(), 0);
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 1);
        assert_eq!(ledger.entries[0].signature, "cargo test");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_concurrent_appends_and_folds_lose_nothing() {
        let dir = scratch("concurrent");
        let writers: Vec<_> = (0..6)
            .map(|writer| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for index in 0..40 {
                        append(&dir, &record(NOW - 1.0, &format!("w{writer}-{index}"), 1.0, 1.0)).unwrap();
                        if index % 7 == 0 {
                            fold(&dir, NOW).unwrap();
                        }
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let ledger = fold(&dir, NOW).unwrap();
        assert_eq!(ledger.entries.len(), 240);
        assert!(ledger.entries.iter().all(|entry| entry.runs.len() == 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ledger_render_shows_class_and_evidence() {
        let config = Config::defaults(16);
        let mut ledger = Ledger::default();
        ledger.add(&record(NOW - 30.0, "dotnet test", 160.0, 20.0));
        ledger.add(&record(NOW - 10.0, "tools/validate", 0.5, 1.0));
        let text = render(&ledger, &config, &|_| Rules::none());
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("CLASS"));
        assert!(lines[1].starts_with("heavy") && lines[1].ends_with("/repo"), "{text}");
        assert!(lines[1].contains("160") && lines[1].contains("8.0") && lines[1].contains("dotnet test"));
        assert!(lines[2].starts_with("light") && lines[2].contains("tools/validate"));
        assert!(text.contains("Last metered command:"));
        assert!(render(&Ledger::default(), &config, &|_| Rules::none()).contains("The ledger is empty"));
    }

    #[test]
    fn ledger_keeps_the_peak_memory_of_each_run() {
        let mut build = record(NOW - 30.0, "cargo build", 60.0, 20.0);
        build.max_rss = Some(900 * 1024 * 1024);
        build.memory_peak = Some(6 * 1024 * 1024 * 1024);
        let mut small = record(NOW - 20.0, "cargo build", 1.0, 1.0);
        small.max_rss = Some(300 * 1024 * 1024);
        small.memory_peak = Some(1024 * 1024);
        let mut ledger = Ledger::default();
        ledger.add(&build);
        ledger.add(&small);
        ledger.add(&record(NOW - 10.0, "cargo build", 1.0, 1.0));
        let runs = &ledger.entries[0].runs;
        assert_eq!(runs.iter().map(|run| run.memory).collect::<Vec<_>>(), [Some(6 << 30), Some(300 << 20), None]);
        assert_eq!(ledger.entries[0].peak_memory(), Some(6 << 30));
        let text = render(&ledger, &Config::defaults(16), &|_| Rules::none());
        assert!(text.contains("PEAK MEM") && text.contains("6.0 GB"), "{text}");
        assert_eq!(memory_text(640 * 1024 * 1024), "640 MB");
        // A line written before memory was recorded still reads.
        let old: Record = serde_json::from_str(r#"{"t":1,"session":null,"cwd":null,"root":null,"cmd":"x","target":"x","wall":1,"user":1,"sys":0,"status":0}"#).unwrap();
        assert_eq!(old.memory(), None);
    }
}
