//! `offload.log` and the two lists made from it: what the running commands
//! were found to be (`report`), and the same decision worked out again from
//! `runs.log` (`replay`).

use super::costs::Costs;
use super::judge::{self, Context};
use crate::config::Config;
use crate::ledger::{self, Ledger, Record};
use crate::meter::Cost;
use crate::slices::load::Load;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

const LOG: &str = "offload.log";
const MAX_COMMAND: usize = 500;

const USAGE: &str = "\
Usage: loadgate offload [report|replay] [--since 24h] [--json]

List the check commands ([offload] table) that would have run on a free host.
Nothing is sent: these are lists to judge the choice by.

  report         As logged while each command ran (default)
  replay         Worked out again from the commands in runs.log with today's
                 settings, as if the machine had always been busy and a host
                 free; checks started by scripts are not seen
  --since TIME   Only commands started in this time: 90s, 15m, 24h, 7d
  --json         One JSON object per line, commands that stay here included
";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub t: f64,
    pub root: Option<String>,
    pub cwd: String,
    pub cmd: String,
    pub signature: String,
    /// It would have been sent.
    pub send: bool,
    pub reason: String,
    /// False when the command has other costly parts: the cost is theirs too.
    #[serde(default)]
    pub alone: bool,
    /// The lock file of a `flock` in front of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// How busy the machine was when it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<Load>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub wall: f64,
    pub cpu: f64,
    pub status: i32,
}

impl Line {
    pub fn new(cmd: &str, cwd: &Path, signature: &str, send: bool, reason: String, cost: Cost) -> Line {
        Line {
            t: cost.t,
            root: None,
            cwd: cwd.to_string_lossy().into_owned(),
            cmd: cmd.chars().take(MAX_COMMAND).collect(),
            signature: signature.to_string(),
            send,
            reason,
            alone: true,
            lock: None,
            load: None,
            host: None,
            wall: cost.wall,
            cpu: cost.cpu,
            status: cost.status,
        }
    }
}

/// Add one line to the log. Failures are swallowed: the log is not worth
/// disturbing a command for.
pub fn append(line: &Line) {
    let Some(dir) = ledger::state_dir() else { return };
    let Ok(mut text) = serde_json::to_string(line) else { return };
    text.push('\n');
    let path = dir.join(LOG);
    if std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > ledger::ROTATE_BYTES) {
        let _ = std::fs::rename(&path, dir.join(format!("{LOG}.1")));
    }
    // One write in append mode: lines of several sessions do not mix.
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
    }
}

fn logged(state: &Path) -> Vec<Line> {
    [format!("{LOG}.1"), LOG.to_string()]
        .iter()
        .filter_map(|name| std::fs::read_to_string(state.join(name)).ok())
        .flat_map(|text| text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect::<Vec<Line>>())
        .collect()
}

/// Decide again for every run in `text` (runs.log), each with the ledger as
/// it was when the run started. Files are looked at as they are now.
pub fn replay(text: &str, since: f64, config: &Config) -> Vec<Line> {
    let mut records: Vec<Record> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    records.sort_by(|a, b| a.t.total_cmp(&b.t));
    let mut ledger = Ledger::default();
    let mut costs = Costs::default();
    let mut lines = Vec::new();
    for record in &records {
        // A worktree that is gone since: its repository stands in for it.
        let place = [&record.cwd, &record.root].into_iter().flatten().map(Path::new).find(|path| path.is_dir());
        let cpu = record.user + record.sys;
        let cost = Cost { t: record.t, wall: record.wall, cpu, status: record.status };
        let context = Context { config, ledger: &ledger, costs: &costs };
        let judged = place.map(|cwd| judge::from_text(&record.cmd, cwd, &context)).unwrap_or_default();
        for judged in judged {
            let root = crate::signature::repository_root(&judged.dir).map(|root| root.to_string_lossy().into_owned());
            if let (true, Some(root), Some(words)) = (judged.alone, &root, &judged.words) {
                costs.add(root, words, record.t, cpu);
            }
            if record.t >= since {
                let (send, reason) = match judged.verdict {
                    Ok(why) => (true, why),
                    Err(reason) => (false, reason),
                };
                let line = Line::new(&record.cmd, &judged.dir, &judged.signature, send, reason, cost);
                lines.push(Line { root, alone: judged.alone, ..line });
            }
        }
        ledger.add(record);
    }
    lines
}

fn render(lines: &[Line], min_cpu: f64) -> String {
    let mut out = String::new();
    let sent: Vec<&Line> = lines.iter().filter(|line| line.send).collect();
    let wrong = sent.iter().filter(|line| line.cpu < min_cpu).count();
    let total = sent.iter().fold(0.0, |sum, line| sum + line.cpu);
    out.push_str(&format!(
        "{} check commands in repositories set up for offloading; {} would have been sent ({:.1} CPU hours), {} of them light (under {:.0} CPU s, marked !); + marks a cost shared with other parts of the command\n\n",
        lines.len(),
        sent.len(),
        total / 3600.0,
        wrong,
        min_cpu,
    ));
    for line in &sent {
        let repository = line.root.as_deref().and_then(|root| root.rsplit('/').next()).unwrap_or("-");
        let command: String = line.cmd.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(110).collect();
        out.push_str(&format!(
            "{}{} {} {:>6.0} CPU s {:>5.0} s  {:<12} {:<12} {command}\n",
            if line.cpu < min_cpu { '!' } else { ' ' },
            if line.alone { ' ' } else { '+' },
            ledger::local_time(line.t),
            line.cpu,
            line.wall,
            repository,
            line.host.as_deref().unwrap_or("-"),
        ));
    }
    // Numbers and file names differ from run to run; the kind of reason is
    // the part before the colon.
    let mut reasons: BTreeMap<&str, (usize, usize, f64)> = BTreeMap::new();
    for line in lines.iter().filter(|line| !line.send) {
        let kind = line.reason.split(':').next().unwrap_or(&line.reason);
        let entry = reasons.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += usize::from(line.cpu >= min_cpu);
        entry.2 += line.cpu;
    }
    out.push_str("\nKept here:\n");
    for (reason, (count, heavy, cpu)) in reasons {
        out.push_str(&format!("{count:>6} ({heavy} heavy, {:.1} CPU hours)  {reason}\n", cpu / 3600.0));
    }
    out
}

/// Exit status: 0 done, 1 a file could not be read, 2 usage.
pub fn command(args: &[String]) -> u8 {
    let (mut again, mut json, mut since) = (false, false, 24.0 * 3600.0);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "report" => again = false,
            "replay" => again = true,
            "--json" => json = true,
            "--since" => match rest.next().and_then(|text| ledger::parse_duration(text)) {
                Some(seconds) => since = seconds,
                None => {
                    eprintln!("loadgate offload: --since needs a time such as 24h\n\n{USAGE}");
                    return 2;
                }
            },
            "-h" | "--help" => {
                print!("{USAGE}");
                return 0;
            }
            other => {
                eprintln!("loadgate offload: unknown argument '{other}'\n\n{USAGE}");
                return 2;
            }
        }
    }
    let config = match Config::load() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("loadgate offload: {err}");
            return 1;
        }
    };
    let Some(state) = ledger::state_dir() else {
        eprintln!("loadgate offload: neither LOADGATE_STATE_DIR, XDG_STATE_HOME nor HOME is set");
        return 1;
    };
    let from = ledger::now() - since;
    let lines = if again {
        if config.offload.marker.is_empty() {
            eprintln!("loadgate offload: the configuration has no offload.marker");
            return 1;
        }
        match ledger::read_logs(&state) {
            Ok(text) => replay(&text, from, &config),
            Err(err) => {
                eprintln!("loadgate offload: cannot read {}: {err}", state.display());
                return 1;
            }
        }
    } else {
        logged(&state).into_iter().filter(|line| line.t >= from).collect()
    };
    if json {
        for line in &lines {
            println!("{}", serde_json::to_string(line).unwrap_or_default());
        }
    } else {
        print!("{}", render(&lines, config.offload.min_cpu_seconds));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(cpu: f64, send: bool, reason: &str) -> Line {
        Line {
            t: 0.0,
            root: Some("/repo/app".to_string()),
            cwd: "/repo/app".to_string(),
            cmd: "cargo test".to_string(),
            signature: "cargo test".to_string(),
            send,
            reason: reason.to_string(),
            alone: true,
            lock: None,
            load: None,
            host: None,
            wall: 1.0,
            cpu,
            status: 0,
        }
    }

    #[test]
    fn the_list_marks_light_picks_and_groups_the_rest() {
        let lines =
            [line(500.0, true, "x"), line(3.0, true, "x"), line(9.0, false, "light: a"), line(400.0, false, "light: b")];
        let text = render(&lines, 120.0);
        assert!(text.contains("2 would have been sent") && text.contains("1 of them light"), "{text}");
        assert_eq!(text.lines().filter(|line| line.starts_with('!')).count(), 1, "{text}");
        assert!(text.contains("2 (1 heavy, 0.1 CPU hours)  light\n"), "{text}");
    }
}
