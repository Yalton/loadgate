//! `loadgate hook pre` and `loadgate hook post`: the Claude Code hooks for
//! the Bash tool. See docs/design.md section "The gate".
//!
//! Both fail open and stay silent: whatever goes wrong, they print nothing
//! and exit 0, so a broken hook can never block work.

use crate::gate::{self, Harness};
use crate::ledger;
use std::io::Read;

fn read_stdin() -> Vec<u8> {
    // Claude Code writes the event as JSON on stdin.
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 * 1024 * 1024).read_to_end(&mut input);
    input
}

/// `--harness NAME`, `--meter` and `--record-only` after `hook pre` or `hook post`. Unknown
/// words are ignored: a hook must not fail because of its arguments.
pub fn options(args: &[String]) -> (Harness, bool, bool) {
    let mut harness = Harness::Claude;
    let mut meter = false;
    let mut record_only = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--harness" => harness = rest.next().and_then(|name| Harness::parse(name)).unwrap_or(harness),
            "--meter" => meter = true,
            "--record-only" => record_only = true,
            _ => {}
        }
    }
    (harness, meter, record_only)
}

/// `LOADGATE_OFF` set to anything but empty or 0 in the harness's
/// environment makes the before-hook do nothing: no deny, no rewrite.
fn switched_off() -> bool {
    std::env::var_os("LOADGATE_OFF").is_some_and(|value| !value.is_empty() && value != "0")
}

/// Before a shell command: the gate. Prints a deny, an advisory or a
/// metered rewrite in the harness's format, or nothing.
pub fn pre(harness: Harness, meter: bool, record_only: bool) {
    let input = read_stdin();
    if switched_off() {
        return;
    }
    if let Ok(Some(output)) = std::panic::catch_unwind(|| gate::run(&input, harness, meter, record_only)) {
        println!("{output}");
    }
}

/// After a shell command: merge new measurements into the ledger when due.
pub fn post() {
    let _ = read_stdin();
    let _ = std::panic::catch_unwind(|| {
        if let Some(dir) = ledger::state_dir() {
            let _ = ledger::fold_if_due(&dir, ledger::now());
        }
    });
}

#[cfg(test)]
mod tests {
    use crate::ledger::{self, Record, FOLD_INTERVAL_SECONDS};
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loadgate-hook-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(t: f64, target: &str) -> Record {
        Record {
            t,
            session: Some("s".to_string()),
            cwd: None,
            root: Some("/repo".to_string()),
            cmd: target.to_string(),
            target: Some(target.to_string()),
            wall: 1.0,
            user: 0.5,
            sys: 0.1,
            status: 0,
            max_rss: None,
            memory_peak: None,
        }
    }

    #[test]
    fn fold_if_due_creates_missing_ledger_then_waits_for_interval() {
        let dir = scratch("fold-due");
        let now = ledger::now();
        ledger::append(&dir, &sample(now - 2.0, "first")).unwrap();
        // Missing ledger.json folds immediately.
        ledger::fold_if_due(&dir, now).unwrap();
        assert_eq!(ledger::load(&dir).unwrap().entries.len(), 1);

        // A new run within FOLD_INTERVAL_SECONDS does not rewrite ledger.json.
        ledger::append(&dir, &sample(now - 1.0, "second")).unwrap();
        ledger::fold_if_due(&dir, now + 10.0).unwrap();
        assert_eq!(ledger::load(&dir).unwrap().entries.len(), 1);

        // Once FOLD_INTERVAL_SECONDS has elapsed, the new run is folded.
        ledger::fold_if_due(&dir, now + FOLD_INTERVAL_SECONDS + 1.0).unwrap();
        assert_eq!(ledger::load(&dir).unwrap().entries.len(), 2);

        // Explicit fold always merges immediately regardless of interval.
        ledger::append(&dir, &sample(now, "third")).unwrap();
        assert_eq!(ledger::fold(&dir, now).unwrap().entries.len(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fold_if_due_skips_reading_ledger_when_log_is_not_newer() {
        let dir = scratch("fold-idle");
        let now = ledger::now();
        // Write a damaged ledger.json with no newer runs.log: fold_if_due
        // must not read or rewrite it until the daily prune interval.
        std::fs::write(dir.join("ledger.json"), "{ not json").unwrap();
        ledger::fold_if_due(&dir, now + FOLD_INTERVAL_SECONDS + 10.0).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("ledger.json")).unwrap(), "{ not json");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
