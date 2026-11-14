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

/// After a shell command: merge new measurements into the ledger.
pub fn post() {
    let _ = read_stdin();
    let _ = std::panic::catch_unwind(|| {
        if let Some(dir) = ledger::state_dir() {
            let _ = ledger::fold(&dir, ledger::now());
        }
    });
}
