//! `loadgate hook pre` and `loadgate hook post`: the Claude Code hooks for
//! the Bash tool. See docs/design.md section "The gate".
//!
//! Both fail open and stay silent: whatever goes wrong, they print nothing
//! and exit 0, so a broken hook can never block work.

use crate::gate;
use crate::ledger;
use std::io::Read;

fn read_stdin() -> Vec<u8> {
    // Claude Code writes the event as JSON on stdin.
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 * 1024 * 1024).read_to_end(&mut input);
    input
}

/// PreToolUse: the gate. Prints a deny or an advisory as JSON, or nothing.
pub fn pre() {
    let input = read_stdin();
    if let Ok(Some(output)) = std::panic::catch_unwind(|| gate::run(&input)) {
        println!("{output}");
    }
}

/// PostToolUse and PostToolUseFailure: merge new measurements into the
/// ledger.
pub fn post() {
    let _ = read_stdin();
    let _ = std::panic::catch_unwind(|| {
        if let Some(dir) = ledger::state_dir() {
            let _ = ledger::fold(&dir, ledger::now());
        }
    });
}
