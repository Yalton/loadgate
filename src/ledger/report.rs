//! `loadgate ledger report`: what used the most CPU over a time window,
//! read from `runs.log` and `runs.log.1`.
//!
//! The ledger keeps only the last `KEPT_RUNS` runs of each signature, which
//! is enough to class a command but not to say what used the CPU yesterday.
//! The log has every run, until it is rotated twice. Each record already
//! carries the signature the meter credited it to (the same one the ledger
//! folds under), so the report only sums.
//!
//! The meter records the harness's own tool calls, not the processes they
//! start, so a wrapper script and the commands it runs are one record: no
//! run is counted twice unless a recorded command itself runs
//! `loadgate metered`.

use super::{local_time, seconds, state_dir, Entry, Lock, Record, Run};
use std::collections::BTreeMap;
use std::path::Path;

const USAGE: &str = "\
Usage: loadgate ledger report [--since DURATION] [--by signature|project|session]
                              [--top N] [--json]

Sums CPU use per group over the runs started in the last DURATION (default
24h; units s, m, h, d), from runs.log and runs.log.1. --top N shows the N
groups that used the most CPU (default 20; 0 shows all).
";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum By {
    Signature,
    Project,
    Session,
}

impl By {
    fn name(self) -> &'static str {
        match self {
            By::Signature => "signature",
            By::Project => "project",
            By::Session => "session",
        }
    }

    fn key(self, record: &Record) -> String {
        let text = match self {
            By::Signature => record.target.as_deref().unwrap_or(TRIVIAL),
            By::Project => record.root.as_deref().unwrap_or(NONE),
            By::Session => record.session.as_deref().unwrap_or(NONE),
        };
        text.to_string()
    }
}

/// Key for runs whose every segment is trivial (no signature).
const TRIVIAL: &str = "(trivial)";
const NONE: &str = "-";

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub since_seconds: f64,
    pub by: By,
    pub top: usize,
    pub json: bool,
}

/// `90s`, `15m`, `24h`, `7d`; a bare number is seconds.
pub fn parse_duration(text: &str) -> Option<f64> {
    let (number, unit) = match text.find(|c: char| c.is_ascii_alphabetic()) {
        Some(index) => text.split_at(index),
        None => (text, "s"),
    };
    let scale = match unit {
        "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        _ => return None,
    };
    let value: f64 = number.parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value * scale)
}

/// `Ok(None)` asks for the usage text.
pub fn parse(args: &[String]) -> Result<Option<Request>, String> {
    let mut request = Request {
        since_seconds: 86400.0,
        by: By::Signature,
        top: 20,
        json: false,
    };
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let mut value = |name: &str| words.next().cloned().ok_or(format!("{name} needs a value"));
        match word.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => request.json = true,
            "--since" => {
                let text = value("--since")?;
                request.since_seconds =
                    parse_duration(&text).ok_or(format!("bad duration '{text}'"))?;
            }
            "--by" => {
                request.by = match value("--by")?.as_str() {
                    "signature" => By::Signature,
                    "project" => By::Project,
                    "session" => By::Session,
                    other => {
                        return Err(format!(
                            "--by takes signature, project or session, not '{other}'"
                        ))
                    }
                }
            }
            "--top" => {
                let text = value("--top")?;
                request.top = text.parse().map_err(|_| format!("bad count '{text}'"))?;
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Some(request))
}

/// One group's totals.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub key: String,
    pub runs: usize,
    pub cpu_seconds: f64,
    pub p90_cpu_seconds: f64,
    /// Total CPU seconds over total wall seconds.
    pub mean_cores: f64,
    pub last_run: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub since: f64,
    pub until: f64,
    pub by: By,
    pub runs: usize,
    pub cpu_seconds: f64,
    /// Lines that are not a record (a partly written last line, say).
    pub unreadable: usize,
    /// Most CPU first.
    pub groups: Vec<Group>,
}

/// Sum the records in `text` (lines of `runs.log`) started at or after
/// `since`.
pub fn summarize(text: &str, since: f64, until: f64, by: By) -> Report {
    let mut unreadable = 0;
    let mut grouped: BTreeMap<String, Vec<Run>> = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let record: Record = match serde_json::from_str(line) {
            Ok(record) => record,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        if record.t < since {
            continue;
        }
        let run = Run {
            t: record.t,
            cpu: record.user + record.sys,
            wall: record.wall,
            memory: record.memory(),
        };
        grouped.entry(by.key(&record)).or_default().push(run);
    }
    let mut groups: Vec<Group> = grouped
        .into_iter()
        .map(|(key, runs)| {
            let entry = Entry {
                root: None,
                signature: key,
                runs,
            };
            let stats = entry.stats();
            Group {
                runs: entry.runs.len(),
                cpu_seconds: entry.runs.iter().map(|run| run.cpu).sum(),
                p90_cpu_seconds: stats.p90_cpu,
                mean_cores: stats.cores,
                last_run: entry.runs.iter().map(|run| run.t).fold(0.0, f64::max),
                key: entry.signature,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.cpu_seconds
            .total_cmp(&a.cpu_seconds)
            .then(a.key.cmp(&b.key))
    });
    Report {
        since,
        until,
        by,
        runs: groups.iter().map(|group| group.runs).sum(),
        cpu_seconds: groups.iter().map(|group| group.cpu_seconds).sum(),
        unreadable,
        groups,
    }
}

/// `runs.log.1` then `runs.log`, read under the shared lock so a rotation
/// cannot happen between the two.
pub fn read_logs(dir: &Path) -> std::io::Result<String> {
    let _lock = Lock::take(dir, false)?;
    let mut text = String::new();
    for name in ["runs.log.1", "runs.log"] {
        match std::fs::read(dir.join(name)) {
            Ok(bytes) => {
                text.push_str(&String::from_utf8_lossy(&bytes));
                text.push('\n');
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(text)
}

fn hours(cpu_seconds: f64) -> String {
    format!("{:.2}", cpu_seconds / 3600.0)
}

pub fn render(report: &Report, top: usize) -> String {
    let shown = if top == 0 {
        report.groups.len()
    } else {
        top.min(report.groups.len())
    };
    let mut out = format!(
        "Runs started {} to {}: {} runs, {} core-hours, by {}.\n",
        local_time(report.since),
        local_time(report.until),
        report.runs,
        hours(report.cpu_seconds),
        report.by.name()
    );
    if report.groups.is_empty() {
        out.push_str("No metered run in this window.\n");
        return out;
    }
    let header = [
        "CORE-H",
        "SHARE",
        "RUNS",
        "P90 CPU s",
        "CORES",
        "LAST RUN",
        report.by.name(),
    ];
    let rows: Vec<[String; 7]> = report.groups[..shown]
        .iter()
        .map(|group| {
            let share = if report.cpu_seconds > 0.0 {
                100.0 * group.cpu_seconds / report.cpu_seconds
            } else {
                0.0
            };
            [
                hours(group.cpu_seconds),
                format!("{share:.0}%"),
                group.runs.to_string(),
                seconds(group.p90_cpu_seconds),
                format!("{:.1}", group.mean_cores),
                local_time(group.last_run),
                group.key.clone(),
            ]
        })
        .collect();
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
            .map(|(column, cell)| match column {
                6 => cell.clone(),
                5 => format!("{cell:<width$}", width = widths[column]),
                _ => format!("{cell:>width$}", width = widths[column]),
            })
            .collect();
        out.push_str(text.join("  ").trim_end());
        out.push('\n');
    };
    line(&header.map(String::from));
    for row in &rows {
        line(row);
    }
    if shown < report.groups.len() {
        out.push_str(&format!(
            "{} more groups; --top 0 shows all.\n",
            report.groups.len() - shown
        ));
    }
    if report.unreadable > 0 {
        out.push_str(&format!(
            "{} lines of the log could not be read and were skipped.\n",
            report.unreadable
        ));
    }
    out
}

pub fn to_json(report: &Report, top: usize) -> serde_json::Value {
    let shown = if top == 0 {
        report.groups.len()
    } else {
        top.min(report.groups.len())
    };
    let groups: Vec<_> = report.groups[..shown]
        .iter()
        .map(|group| {
            serde_json::json!({
                "key": group.key,
                "runs": group.runs,
                "cpu_seconds": group.cpu_seconds,
                "p90_cpu_seconds": group.p90_cpu_seconds,
                "mean_cores": group.mean_cores,
                "last_run": group.last_run,
            })
        })
        .collect();
    serde_json::json!({
        "since": report.since,
        "until": report.until,
        "by": report.by.name(),
        "runs": report.runs,
        "cpu_seconds": report.cpu_seconds,
        "unreadable_lines": report.unreadable,
        "groups_total": report.groups.len(),
        "groups": groups,
    })
}

/// Exit status: 0 done, 1 the log could not be read, 2 usage.
pub fn command(args: &[String]) -> u8 {
    let request = match parse(args) {
        Ok(Some(request)) => request,
        Ok(None) => {
            print!("{USAGE}");
            return 0;
        }
        Err(err) => {
            eprintln!("loadgate ledger report: {err}\n{USAGE}");
            return 2;
        }
    };
    let dir = match state_dir() {
        Some(dir) => dir,
        None => {
            eprintln!("loadgate ledger report: neither LOADGATE_STATE_DIR, XDG_STATE_HOME nor HOME is set");
            return 1;
        }
    };
    let text = match read_logs(&dir) {
        Ok(text) => text,
        Err(err) => {
            eprintln!(
                "loadgate ledger report: cannot read {}: {err}",
                dir.display()
            );
            return 1;
        }
    };
    let until = super::now();
    let report = summarize(&text, until - request.since_seconds, until, request.by);
    if request.json {
        println!("{}", to_json(&report, request.top));
    } else {
        print!("{}", render(&report, request.top));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(t: f64, root: &str, target: Option<&str>, cpu: f64, wall: f64) -> String {
        serde_json::to_string(&Record {
            t,
            session: Some("s1".into()),
            cwd: None,
            root: Some(root.into()),
            cmd: "x".into(),
            target: target.map(String::from),
            wall,
            user: cpu,
            sys: 0.0,
            status: 0,
            max_rss: None,
            memory_peak: None,
        })
        .unwrap()
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("24h"), Some(86400.0));
        assert_eq!(parse_duration("90m"), Some(5400.0));
        assert_eq!(parse_duration("2d"), Some(172800.0));
        assert_eq!(parse_duration("30"), Some(30.0));
        assert_eq!(parse_duration("1.5h"), Some(5400.0));
        for bad in ["", "h", "0h", "-1h", "3w", "1hh"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn arguments_parse() {
        let request = parse(&[]).unwrap().unwrap();
        assert_eq!(
            (request.since_seconds, request.by, request.top, request.json),
            (86400.0, By::Signature, 20, false)
        );
        let request = parse(&words(&[
            "--since", "2h", "--by", "project", "--top", "0", "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(
            (request.since_seconds, request.by, request.top, request.json),
            (7200.0, By::Project, 0, true)
        );
        assert_eq!(parse(&words(&["--help"])).unwrap(), None);
        for bad in [
            &["--by", "user"][..],
            &["--since"],
            &["--top", "x"],
            &["frob"],
        ] {
            assert!(parse(&words(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn every_run_in_the_window_counts_not_just_the_last_eight() {
        let mut lines: Vec<String> = (0..20)
            .map(|i| record(1000.0 + i as f64, "/r/a", Some("pytest"), 10.0, 5.0))
            .collect();
        lines.push(record(999.0, "/r/a", Some("pytest"), 500.0, 5.0)); // before the window
        lines.push(record(1500.0, "/r/b", Some("cargo test"), 300.0, 100.0));
        lines.push(record(1501.0, "/r/b", None, 1.0, 1.0));
        lines.push("{\"t\": 12".into()); // a partly written last line
        let report = summarize(&lines.join("\n"), 1000.0, 2000.0, By::Signature);
        assert_eq!(report.runs, 22);
        assert_eq!(report.unreadable, 1);
        assert_eq!(report.cpu_seconds, 501.0);
        let keys: Vec<&str> = report
            .groups
            .iter()
            .map(|group| group.key.as_str())
            .collect();
        assert_eq!(keys, ["cargo test", "pytest", TRIVIAL]);
        let pytest = &report.groups[1];
        assert_eq!(
            (pytest.runs, pytest.cpu_seconds, pytest.p90_cpu_seconds),
            (20, 200.0, 10.0)
        );
        assert!((pytest.mean_cores - 2.0).abs() < 1e-9);
        assert_eq!(pytest.last_run, 1019.0);
    }

    #[test]
    fn groups_by_project_and_session() {
        let text = [
            record(1.0, "/r/a", Some("x"), 1.0, 1.0),
            record(2.0, "/r/b", Some("x"), 3.0, 1.0),
        ]
        .join("\n");
        let by_project = summarize(&text, 0.0, 10.0, By::Project);
        assert_eq!(
            by_project
                .groups
                .iter()
                .map(|group| group.key.as_str())
                .collect::<Vec<_>>(),
            ["/r/b", "/r/a"]
        );
        let by_session = summarize(&text, 0.0, 10.0, By::Session);
        assert_eq!(by_session.groups.len(), 1);
        assert_eq!(by_session.groups[0].key, "s1");
    }

    #[test]
    fn output_limits_the_rows_and_says_how_many_are_left() {
        let text: Vec<String> = (0..5)
            .map(|i| record(1.0, "/r", Some(&format!("c{i}")), i as f64 + 1.0, 1.0))
            .collect();
        let report = summarize(&text.join("\n"), 0.0, 10.0, By::Signature);
        let shown = render(&report, 2);
        assert!(shown.contains("CORE-H"));
        assert!(
            shown.contains("c4") && shown.contains("c3") && !shown.contains("c0"),
            "{shown}"
        );
        assert!(shown.contains("3 more groups"), "{shown}");
        let json = to_json(&report, 2);
        assert_eq!(json["groups"].as_array().unwrap().len(), 2);
        assert_eq!(json["groups_total"], 5);
        assert_eq!(json["groups"][0]["key"], "c4");
        let empty = summarize("", 0.0, 10.0, By::Signature);
        assert!(render(&empty, 20).contains("No metered run"));
    }
}
