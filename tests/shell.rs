//! End-to-end checks of the meter wrapper, the post hook and the ledger
//! command, run against the built binary with a scratch state directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_loadgate");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("loadgate-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn loadgate(state: &Path, args: &[&str]) -> Output {
    Command::new(BINARY)
        .args(args)
        .env("LOADGATE_STATE_DIR", state)
        .env("XDG_CONFIG_HOME", state.join("no-config"))
        .env("SHELL", "/bin/sh")
        .env("CLAUDE_CODE_SESSION_ID", "test-session")
        .current_dir(state)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The text Claude Code passes for a Bash tool call running `command`.
fn invocation(state: &Path, command: &str) -> String {
    format!(
        "true && eval '{}' < /dev/null && pwd -P >| {}/claude-test-cwd",
        command.replace('\'', "'\"'\"'"),
        state.display()
    )
}

fn runs(state: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(state.join("runs.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn shell_runs_the_command_and_records_cpu() {
    let state = scratch("cpu");
    // Two busy loops of about half a second each.
    let burn = "for i in 1 2; do timeout 0.5 sh -c 'while :; do :; done' & done; wait; echo burned; exit 5";
    let output = loadgate(&state, &["shell", &invocation(&state, burn)]);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "burned\n");

    let records = runs(&state);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["cmd"], burn);
    assert_eq!(record["status"], 5);
    assert_eq!(record["session"], "test-session");
    assert_eq!(record["target"], "sh -c");
    let cpu = record["user"].as_f64().unwrap() + record["sys"].as_f64().unwrap();
    let wall = record["wall"].as_f64().unwrap();
    assert!(cpu > 0.3 && cpu < 3.0, "cpu {cpu}");
    assert!(wall > 0.4 && wall < 10.0, "wall {wall}");
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn shell_keeps_the_working_directory_bookkeeping() {
    let state = scratch("cwd");
    std::fs::create_dir_all(state.join("sub")).unwrap();
    let output = loadgate(&state, &["shell", &invocation(&state, "cd sub")]);
    assert_eq!(output.status.code(), Some(0));
    let saved = std::fs::read_to_string(state.join("claude-test-cwd")).unwrap();
    assert!(saved.trim().ends_with("/sub"), "{saved}");
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn shell_passes_other_command_lines_through_unrecorded() {
    let state = scratch("pass");
    let output = loadgate(&state, &["shell", "echo hook-ran; exit 3"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hook-ran\n");
    assert!(runs(&state).is_empty());
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn shell_works_under_the_link_name() {
    let state = scratch("link");
    let link = state.join("loadgate-shell");
    std::os::unix::fs::symlink(BINARY, &link).unwrap();
    let output = Command::new(&link)
        .arg(invocation(&state, "echo via-link"))
        .env("LOADGATE_STATE_DIR", &state)
        .env("SHELL", "/bin/sh")
        .current_dir(&state)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout), "via-link\n");
    assert_eq!(runs(&state).len(), 1);
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn shell_reports_death_by_signal_as_128_plus_signal() {
    let state = scratch("signal");
    let output = loadgate(&state, &["shell", &invocation(&state, "kill -TERM $$")]);
    assert_eq!(output.status.code(), Some(143));
    assert_eq!(runs(&state)[0]["status"], 143);
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn shell_still_runs_the_command_when_the_state_directory_is_unusable() {
    let state = scratch("broken");
    std::fs::write(state.join("blocker"), "a file, not a directory").unwrap();
    let output = Command::new(BINARY)
        .args(["shell", &invocation(&state, "echo still-ran; exit 4")])
        .env("LOADGATE_STATE_DIR", state.join("blocker").join("state"))
        .env("SHELL", "/bin/sh")
        .current_dir(&state)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "still-ran\n");
    assert!(output.stderr.is_empty());
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn hooks_are_silent_and_post_folds_into_the_ledger() {
    let state = scratch("hooks");
    loadgate(&state, &["shell", &invocation(&state, "tools/thing --x 2>/dev/null; true")]);
    loadgate(&state, &["shell", &invocation(&state, "echo only-trivial")]);

    for hook in ["pre", "post"] {
        let output = loadgate(&state, &["hook", hook]);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    let ledger: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("ledger.json")).unwrap()).unwrap();
    let entries = ledger["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["signature"], "tools/thing");

    let table = loadgate(&state, &["ledger"]);
    let text = String::from_utf8_lossy(&table.stdout);
    assert!(text.contains("light") && text.contains("tools/thing"), "{text}");
    assert!(text.contains("Last metered command:"));

    let forgot = loadgate(&state, &["ledger", "forget", "tools/thing"]);
    assert_eq!(forgot.status.code(), Some(0));
    assert_eq!(loadgate(&state, &["ledger", "forget", "tools/thing"]).status.code(), Some(1));
    assert!(String::from_utf8_lossy(&loadgate(&state, &["ledger"]).stdout).contains("The ledger is empty"));
    std::fs::remove_dir_all(&state).unwrap();
}

#[test]
fn hooks_exit_zero_when_the_state_directory_is_unusable() {
    let state = scratch("hook-broken");
    std::fs::write(state.join("blocker"), "x").unwrap();
    for hook in ["pre", "post"] {
        let output = Command::new(BINARY)
            .args(["hook", hook])
            .env("LOADGATE_STATE_DIR", state.join("blocker").join("state"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }
    std::fs::remove_dir_all(&state).unwrap();
}

/// A config with the builds slice on and a memory check no machine passes.
fn hungry_builds_config(state: &Path, wait_seconds: f64) {
    let dir = state.join("config").join("loadgate");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "offload_command = \"pool run --\"\n\n[builds]\nslice = \"loadgate_e2e_builds.slice\"\nmemory_max_gb = 1\n\
             start_free_gb = 1000000\nrefuse_free_gb = 1000000\nwait_seconds = {wait_seconds}\ncheck_seconds = 0.1\n"
        ),
    )
    .unwrap();
}

fn loadgate_with_config(state: &Path, args: &[&str]) -> Output {
    Command::new(BINARY)
        .args(args)
        .env("LOADGATE_STATE_DIR", state)
        .env("XDG_CONFIG_HOME", state.join("config"))
        .env_remove("LOADGATE_CONFIG")
        .env("SHELL", "/bin/sh")
        .current_dir(state)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn shell_refuses_a_build_when_memory_is_short_and_names_the_pool() {
    let state = scratch("refuse");
    hungry_builds_config(&state, 0.3);
    let build = "touch ran && cargo build --release";
    let output = loadgate_with_config(&state, &["shell", &invocation(&state, build)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(75), "{stderr}");
    assert!(stderr.contains("loadgate: waiting for memory"), "{stderr}");
    assert!(stderr.contains("build not started: memory is low"), "{stderr}");
    assert!(stderr.contains("GB free"), "{stderr}");
    assert!(stderr.contains("pool run -- sh -c 'touch ran && cargo build --release'"), "{stderr}");
    assert!(!state.join("ran").exists(), "a refused build must not run");
    // Codex and OpenCode reach the same check through `loadgate metered`.
    let metered = loadgate_with_config(&state, &["metered", "cargo test"]);
    assert_eq!(metered.status.code(), Some(75));
    std::fs::remove_dir_all(&state).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn an_absolute_path_to_a_repository_script_meets_its_build_signature() {
    use std::os::unix::fs::PermissionsExt;
    let state = scratch("signature");
    hungry_builds_config(&state, 0.3);
    let config = state.join("config").join("loadgate").join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{text}signatures = [\"tools/validate\"]\n")).unwrap();
    std::fs::create_dir_all(state.join(".git")).unwrap();
    std::fs::create_dir_all(state.join("tools")).unwrap();
    let script = state.join("tools").join("validate");
    std::fs::write(&script, "#!/bin/sh\ntouch ran\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = loadgate_with_config(&state, &["metered", script.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(75), "{stderr}");
    assert!(stderr.contains("build not started: memory is low"), "{stderr}");
    assert!(!state.join("ran").exists(), "a refused build must not run");
    std::fs::remove_dir_all(&state).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn shell_does_not_check_memory_for_other_commands() {
    let state = scratch("notbuild");
    hungry_builds_config(&state, 0.0);
    let output = loadgate_with_config(&state, &["shell", &invocation(&state, "echo fine")]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fine\n");
    assert!(String::from_utf8_lossy(&output.stderr).is_empty());
    let records = runs(&state);
    assert_eq!(records.len(), 1);
    assert!(records[0]["max_rss"].as_u64().is_some_and(|bytes| bytes > 0), "{:?}", records[0]);
    std::fs::remove_dir_all(&state).unwrap();
}

/// Record mode writes down what would have been sent, and the command runs
/// here all the same, with its own output and exit status.
#[test]
fn offload_record_mode_logs_the_decision_and_changes_nothing() {
    let state = scratch("offload");
    let repository = state.join("app");
    std::fs::create_dir_all(state.join("no-config/loadgate")).unwrap();
    std::fs::create_dir_all(state.join("bin")).unwrap();
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::write(
        state.join("no-config/loadgate/config.toml"),
        "[offload]\nmode = \"record\"\nmarker = \"pool.toml\"\nfree_command = \"echo box-1\"\nextra_command = \"true\"\n",
    )
    .unwrap();
    std::fs::write(repository.join("pool.toml"), "").unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&repository).status().unwrap().success());
    // A stand-in for cargo, long enough for the checks to answer.
    let cargo = state.join("bin/cargo");
    std::fs::write(&cargo, "#!/bin/sh\nsleep 1.5; echo \"ran $*\"; exit 7\n").unwrap();
    Command::new("chmod").arg("+x").arg(&cargo).status().unwrap();

    let command = format!("PATH={}:$PATH; cd app && cargo test --lib", state.join("bin").display());
    let output = loadgate(&state, &["shell", &invocation(&state, &command)]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ran test --lib\n");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");

    let log = std::fs::read_to_string(state.join("offload.log")).unwrap();
    let line: serde_json::Value = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(line["send"], true, "{line}");
    assert_eq!(line["host"], "box-1");
    assert_eq!(line["status"], 7);
    let report = loadgate(&state, &["offload"]);
    assert!(String::from_utf8_lossy(&report.stdout).contains("1 would have been sent"));
    std::fs::remove_dir_all(&state).unwrap();
}
