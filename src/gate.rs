//! The gate: the decision `loadgate hook pre` makes for one Bash tool call.
//! See docs/design.md section "The gate".
//!
//! `decide` is a pure function of the command, the ledger, the load and the
//! configuration. `run` does the reading and writing around it and never
//! fails: anything it cannot do means "allow, silently".

use crate::config::{self, Config};
use crate::ledger::{self, Class, Entry, Ledger};
use crate::seed::{Rules, Source};
use crate::signature::{self, Exempt};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

/// What `/proc/loadavg` says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Load {
    pub one_minute: f64,
    /// Tasks runnable right now (the fourth field, before the slash).
    pub runnable: u32,
}

pub fn parse_loadavg(text: &str) -> Option<Load> {
    let mut fields = text.split_whitespace();
    let one_minute = fields.next()?.parse().ok()?;
    let runnable = fields.nth(2)?.split('/').next()?.parse().ok()?;
    Some(Load { one_minute, runnable })
}

/// Loaded: the 1-minute average is at the threshold, or, because that
/// average lags a sudden spike, twice the threshold is runnable right now.
pub fn is_loaded(load: Load, config: &Config) -> bool {
    load.one_minute >= config.load_threshold || load.runnable as f64 >= 2.0 * config.load_threshold
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    /// Allowed because the command carries `LOADGATE=local`; logged.
    Override,
    /// Allowed, with one line of context for the agent.
    Advise { signature: String, message: String },
    Deny { signature: String, message: String },
}

fn duration(seconds: f64) -> String {
    if seconds >= 90.0 {
        format!("{:.0} min", seconds / 60.0)
    } else {
        format!("{seconds:.0} s")
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The command to copy: the original with `prefix` in front. A compound
/// command is wrapped in `sh -c`, because a prefix would only reach its
/// first part. None when it cannot be shown on one line.
fn rewritten(prefix: &str, command: &str, simple: bool) -> Option<String> {
    let command = command.trim();
    if command.contains('\n') || command.len() > 1000 {
        return None;
    }
    Some(if simple {
        format!("{prefix} {command}")
    } else {
        format!("{prefix} sh -c {}", shell_quote(command))
    })
}

/// The kept run that used the most CPU: the evidence shown to the agent.
fn heaviest(entry: &Entry) -> Option<&ledger::Run> {
    entry.runs.iter().max_by(|a, b| a.cpu.total_cmp(&b.cpu))
}

/// One signature of the command that is not light, and why.
struct Finding<'a> {
    signature: &'a str,
    class: Class,
    source: Source,
    entry: Option<&'a Entry>,
}

fn evidence(finding: &Finding) -> String {
    let signature = finding.signature;
    let run = finding.entry.and_then(heaviest).filter(|run| run.wall > 0.0);
    match (finding.source, run) {
        (Source::Measured, Some(run)) => {
            let runs = finding.entry.map(|entry| entry.runs.len()).unwrap_or(0);
            format!(
                "`{signature}` used {:.0} cores for {} in its heaviest of {runs} recorded run{}",
                run.cpu / run.wall,
                duration(run.wall),
                if runs == 1 { "" } else { "s" }
            )
        }
        (Source::Repository, _) => format!("`{signature}` is marked heavy in this repository's .loadgate.toml"),
        (Source::Seed, _) => format!("`{signature}` is on loadgate's list of heavy commands (not yet measured 3 times here)"),
        (Source::Measured, None) => format!("`{signature}` is recorded as heavy"),
    }
}

fn offload_prefix(config: &Config) -> String {
    match &config.offload_command {
        Some(offload) => offload.clone(),
        None => "loadgate capped --".to_string(),
    }
}

fn deny_message(finding: &Finding, command: &str, simple: bool, load: Load, config: &Config) -> String {
    let prefix = offload_prefix(config);
    let rerun = match rewritten(&prefix, command, simple) {
        Some(line) => format!("Rerun as: {line}"),
        None => format!("Rerun it through: {prefix} sh -c '<the command>'"),
    };
    format!(
        "loadgate: {} and this machine is busy (load {:.0}, limit {:.0}). {rerun} (must run here? prefix with LOADGATE=local)",
        evidence(finding),
        load.one_minute,
        config.load_threshold
    )
}

fn advise_message(finding: &Finding, command: &str, simple: bool, config: &Config, cores: usize) -> String {
    let used = finding
        .entry
        .and_then(heaviest)
        .filter(|run| run.wall > 0.0)
        .map(|run| run.cpu / run.wall)
        .unwrap_or(0.0);
    let prefix = offload_prefix(config);
    let elsewhere = if config.offload_command.is_some() { "would run it elsewhere" } else { "would cap it" };
    let suggestion = match rewritten(&prefix, command, simple) {
        Some(line) => format!("`{line}` {elsewhere}"),
        None => format!("`{prefix} sh -c '<the command>'` {elsewhere}"),
    };
    format!(
        "loadgate: `{}` used {used:.0} of {cores} cores in its heaviest recorded run; {suggestion}.",
        finding.signature
    )
}

pub fn decide(
    command: &str,
    root: Option<&Path>,
    ledger: &Ledger,
    load: Option<Load>,
    config: &Config,
    rules: &Rules,
    cores: usize,
) -> Decision {
    let options = signature::Options {
        offload_command: config.offload_command.clone(),
        extra_trivial: Vec::new(),
        root: root.map(Path::to_path_buf),
    };
    let analysis = signature::analyze(command, &options);
    match analysis.always_allowed() {
        Some(Exempt::LocalOverride) => return Decision::Override,
        Some(_) => return Decision::Allow,
        None => {}
    }
    let root_text = root.map(|root| root.to_string_lossy().into_owned());
    // A command is heavy if any of its segments is; a chain of several is
    // also recorded under the whole command.
    let mut candidates: Vec<&str> = analysis
        .segments
        .iter()
        .filter(|segment| segment.exempt.is_none())
        .map(|segment| segment.signature.as_str())
        .collect();
    if analysis.segments.len() > 1 {
        candidates.push(&analysis.whole);
    }
    let worst = candidates
        .iter()
        .filter_map(|&signature| {
            let entry = ledger.find(root_text.as_deref(), signature);
            let (class, source) = rules.classify(signature, entry, config)?;
            Some(Finding { signature, class, source, entry })
        })
        .filter(|finding| finding.class != Class::Light)
        .max_by_key(|finding| {
            let cpu = finding.entry.map(|entry| entry.stats().p90_cpu).unwrap_or(0.0);
            (finding.class == Class::Saturating, cpu as u64)
        });
    let finding = match worst {
        Some(worst) => worst,
        None => return Decision::Allow,
    };
    // The load could not be read: fail open.
    let load = match load {
        Some(load) => load,
        None => return Decision::Allow,
    };
    if is_loaded(load, config) {
        Decision::Deny {
            signature: finding.signature.to_string(),
            message: deny_message(&finding, command, analysis.simple, load, config),
        }
    } else if finding.class == Class::Saturating {
        Decision::Advise {
            signature: finding.signature.to_string(),
            message: advise_message(&finding, command, analysis.simple, config, cores),
        }
    } else {
        Decision::Allow
    }
}

// ---------------------------------------------------------------------------
// The hook
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct HookInput {
    tool_input: ToolInput,
    cwd: Option<String>,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct ToolInput {
    command: String,
}

#[derive(Serialize)]
struct LogLine<'a> {
    t: f64,
    decision: &'a str,
    session: Option<&'a str>,
    signature: Option<&'a str>,
    load: Option<f64>,
    runnable: Option<u32>,
    cmd: String,
}

/// The JSON a PreToolUse hook prints for this decision; None prints nothing.
pub fn hook_output(decision: &Decision) -> Option<String> {
    let specific = match decision {
        Decision::Allow | Decision::Override => return None,
        // No permissionDecision here: "allow" would also skip the user's
        // permission prompt, which is not this hook's business.
        Decision::Advise { message, .. } => serde_json::json!({
            "hookEventName": "PreToolUse",
            "additionalContext": message,
        }),
        Decision::Deny { message, .. } => serde_json::json!({
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": message,
        }),
    };
    Some(serde_json::json!({ "hookSpecificOutput": specific }).to_string())
}

fn log(dir: &Path, decision: &Decision, input: &HookInput, load: Option<Load>) {
    let (name, signature) = match decision {
        Decision::Allow => return,
        Decision::Override => ("override", None),
        Decision::Advise { signature, .. } => ("advise", Some(signature.as_str())),
        Decision::Deny { signature, .. } => ("deny", Some(signature.as_str())),
    };
    let line = LogLine {
        t: ledger::now(),
        decision: name,
        session: input.session_id.as_deref(),
        signature,
        load: load.map(|load| load.one_minute),
        runnable: load.map(|load| load.runnable),
        cmd: input.tool_input.command.chars().take(2000).collect(),
    };
    if let Ok(mut text) = serde_json::to_string(&line) {
        text.push('\n');
        let _ = std::fs::create_dir_all(dir);
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("gate.log")) {
            let _ = file.write_all(text.as_bytes());
        }
    }
}

/// Decide for one PreToolUse event (the JSON Claude Code writes to the
/// hook's stdin). Returns what to print; None means allow, silently.
pub fn run(input: &[u8]) -> Option<String> {
    let input: HookInput = serde_json::from_slice(input).ok()?;
    let config = Config::load().ok()?;
    let dir = ledger::state_dir()?;
    // A ledger that exists but cannot be read: fail open, do not fall back
    // to the seeds alone.
    let ledger = ledger::load(&dir)?;
    let root = input.cwd.as_deref().map(Path::new).and_then(signature::repository_root);
    let rules = Rules::load(root.as_deref());
    let load = std::fs::read_to_string("/proc/loadavg").ok().and_then(|text| parse_loadavg(&text));
    let decision = decide(
        &input.tool_input.command,
        root.as_deref(),
        &ledger,
        load,
        &config,
        &rules,
        config::machine_cores(),
    );
    log(&dir, &decision, &input, load);
    hook_output(&decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Run;

    const IDLE: Load = Load { one_minute: 3.0, runnable: 2 };
    const BUSY: Load = Load { one_minute: 31.4, runnable: 30 };

    fn config() -> Config {
        Config { offload_command: Some("vapula run --".to_string()), ..Config::defaults(16) }
    }

    fn entry(signature: &str, cpu: f64, wall: f64) -> Entry {
        Entry {
            root: Some("/repo".to_string()),
            signature: signature.to_string(),
            runs: vec![Run { t: 1.0, cpu: 1.0, wall: 1.0 }, Run { t: 2.0, cpu, wall }],
        }
    }

    /// light `tools/validate`, heavy `dotnet test` (8 cores, 11 min),
    /// saturating `godot --headless` (14 cores, 5 min).
    fn ledger() -> Ledger {
        Ledger {
            entries: vec![
                entry("tools/validate", 4.0, 3.0),
                entry("dotnet test", 8.0 * 660.0, 660.0),
                entry("godot --headless", 14.0 * 300.0, 300.0),
                entry("dotnet build + dotnet test", 6.0 * 400.0, 400.0),
            ],
            ..Ledger::default()
        }
    }

    fn decide_in_repo(command: &str, load: Load) -> Decision {
        decide(command, Some(Path::new("/repo")), &ledger(), Some(load), &config(), &Rules::none(), 16)
    }

    fn kind(decision: &Decision) -> &'static str {
        match decision {
            Decision::Allow => "allow",
            Decision::Override => "override",
            Decision::Advise { .. } => "advise",
            Decision::Deny { .. } => "deny",
        }
    }

    #[test]
    fn gate_decision_table_class_by_load() {
        let table = [
            ("never-seen --thing", IDLE, "allow"),
            ("never-seen --thing", BUSY, "allow"),
            ("tools/validate --all", IDLE, "allow"),
            ("tools/validate --all", BUSY, "allow"),
            ("dotnet test tests/Foo", IDLE, "allow"),
            ("dotnet test tests/Foo", BUSY, "deny"),
            ("godot --headless -s t.gd", IDLE, "advise"),
            ("godot --headless -s t.gd", BUSY, "deny"),
            ("echo hi && ls", BUSY, "allow"),
        ];
        for (command, load, expected) in table {
            assert_eq!(kind(&decide_in_repo(command, load)), expected, "{command} at {load:?}");
        }
    }

    #[test]
    fn gate_loaded_means_average_at_threshold_or_twice_that_runnable() {
        let config = config();
        let load = |one_minute, runnable| Load { one_minute, runnable };
        assert!(!is_loaded(load(23.9, 10), &config));
        assert!(is_loaded(load(24.0, 10), &config));
        assert!(!is_loaded(load(5.0, 47), &config));
        assert!(is_loaded(load(5.0, 48), &config));
        assert_eq!(
            kind(&decide_in_repo("dotnet test", load(5.0, 60))),
            "deny",
            "a sudden spike counts before the average catches up"
        );
    }

    #[test]
    fn gate_parses_proc_loadavg() {
        assert_eq!(
            parse_loadavg("26.22 21.39 17.06 27/6073 1064314\n"),
            Some(Load { one_minute: 26.22, runnable: 27 })
        );
        assert_eq!(parse_loadavg(""), None);
        assert_eq!(parse_loadavg("x y z 1/2 3"), None);
        assert_eq!(parse_loadavg("1.0 1.0 1.0"), None);
    }

    #[test]
    fn gate_heavy_segment_inside_a_chain_is_found() {
        assert_eq!(kind(&decide_in_repo("cd tests && dotnet test | tail -5", BUSY)), "deny");
        assert_eq!(kind(&decide_in_repo("for p in a b; do dotnet test $p; done", BUSY)), "deny");
        // Known only as a whole chain.
        let only_chain = Ledger {
            entries: vec![entry("cargo build + cargo test", 9000.0, 900.0)],
            ..Ledger::default()
        };
        let decision = decide(
            "cargo build && cargo test",
            Some(Path::new("/repo")),
            &only_chain,
            Some(BUSY),
            &config(),
            &Rules::none(),
            16,
        );
        assert_eq!(kind(&decision), "deny");
    }

    #[test]
    fn gate_always_allowed_commands_pass_under_load() {
        for command in [
            "vapula run -- dotnet test tests/Foo",
            "cd repo && vapula run -- dotnet test",
            "loadgate capped -- dotnet test",
            "ssh build1 'dotnet test'",
        ] {
            assert_eq!(kind(&decide_in_repo(command, BUSY)), "allow", "{command}");
        }
        assert_eq!(kind(&decide_in_repo("LOADGATE=local dotnet test", BUSY)), "override");
        assert_eq!(kind(&decide_in_repo("LOADGATE=local dotnet test", IDLE)), "override");
        // The override on one part does not excuse another heavy part.
        assert_eq!(
            kind(&decide_in_repo("LOADGATE=local tools/validate && dotnet test", BUSY)),
            "deny"
        );
    }

    #[test]
    fn gate_fails_open() {
        // Load unreadable.
        let decision = decide("dotnet test", Some(Path::new("/repo")), &ledger(), None, &config(), &Rules::none(), 16);
        assert_eq!(decision, Decision::Allow);
        // Empty ledger (missing or unreadable file).
        let decision = decide("dotnet test", Some(Path::new("/repo")), &Ledger::default(), Some(BUSY), &config(), &Rules::none(), 16);
        assert_eq!(decision, Decision::Allow);
        // Another repository, or none: the entry does not apply.
        let decision = decide("dotnet test", Some(Path::new("/other")), &ledger(), Some(BUSY), &config(), &Rules::none(), 16);
        assert_eq!(decision, Decision::Allow);
        let decision = decide("dotnet test", None, &ledger(), Some(BUSY), &config(), &Rules::none(), 16);
        assert_eq!(decision, Decision::Allow);
        // Input that is not the hook's JSON.
        for input in [&b""[..], b"not json", b"{}", b"{\"tool_input\":{}}", b"{\"tool_input\":{\"command\":7}}"] {
            assert_eq!(run(input), None);
        }
    }

    #[test]
    fn gate_deny_message_text() {
        let decision = decide_in_repo("dotnet test tests/Sundering.CoreTests --filter 'A|B'", BUSY);
        let Decision::Deny { signature, message } = decision else { panic!("not a deny") };
        assert_eq!(signature, "dotnet test");
        assert_eq!(
            message,
            "loadgate: `dotnet test` used 8 cores for 11 min in its heaviest of 2 recorded runs and this machine is busy (load 31, limit 24). Rerun as: vapula run -- dotnet test tests/Sundering.CoreTests --filter 'A|B' (must run here? prefix with LOADGATE=local)"
        );
        assert!(!message.contains('\n'));
    }

    #[test]
    fn gate_compound_command_is_rewritten_inside_sh_c() {
        let Decision::Deny { message, .. } = decide_in_repo("cd tests && dotnet test --filter 'A'", BUSY) else {
            panic!("not a deny")
        };
        assert!(
            message.contains("Rerun as: vapula run -- sh -c 'cd tests && dotnet test --filter '\\''A'\\''' (must run here?"),
            "{message}"
        );
    }

    #[test]
    fn gate_multi_line_command_gets_a_general_instruction_on_one_line() {
        let Decision::Deny { message, .. } = decide_in_repo("cd tests\ndotnet test", BUSY) else {
            panic!("not a deny")
        };
        assert!(message.contains("Rerun it through: vapula run -- sh -c '<the command>'"), "{message}");
        assert!(!message.contains('\n'));
    }

    #[test]
    fn gate_without_an_offload_command_suggests_the_capped_runner() {
        let local = Config::defaults(16);
        let decision = decide("dotnet test tests/Foo", Some(Path::new("/repo")), &ledger(), Some(BUSY), &local, &Rules::none(), 16);
        let Decision::Deny { message, .. } = decision else { panic!("not a deny") };
        assert!(message.contains("Rerun as: loadgate capped -- dotnet test tests/Foo (must"), "{message}");
        assert!(!message.contains("vapula"));
    }

    #[test]
    fn gate_advisory_text() {
        let Decision::Advise { message, .. } = decide_in_repo("godot --headless -s t.gd", IDLE) else {
            panic!("not an advisory")
        };
        assert_eq!(
            message,
            "loadgate: `godot --headless` used 14 of 16 cores in its heaviest recorded run; `vapula run -- godot --headless -s t.gd` would run it elsewhere."
        );
    }

    #[test]
    fn gate_seeded_command_is_denied_before_any_measurement() {
        let decide = |command: &str, rules: &Rules, load| {
            decide(command, Some(Path::new("/repo")), &Ledger::default(), Some(load), &config(), rules, 16)
        };
        let Decision::Deny { signature, message } = decide("dotnet test tests/Foo", &Rules::seeds(), BUSY) else {
            panic!("not a deny")
        };
        assert_eq!(signature, "dotnet test");
        assert_eq!(
            message,
            "loadgate: `dotnet test` is on loadgate's list of heavy commands (not yet measured 3 times here) and this machine is busy (load 31, limit 24). Rerun as: vapula run -- dotnet test tests/Foo (must run here? prefix with LOADGATE=local)"
        );
        assert_eq!(decide("dotnet test tests/Foo", &Rules::seeds(), IDLE), Decision::Allow);
        assert_eq!(kind(&decide("cd x && pytest -n 8 tests | tail", &Rules::seeds(), BUSY)), "deny");
        assert_eq!(kind(&decide("pytest tests", &Rules::seeds(), BUSY)), "allow");
        // The repository says it is always light here.
        let light = Rules::with_repository_text("light = [\"dotnet test\"]\n").unwrap();
        assert_eq!(decide("dotnet test tests/Foo", &light, BUSY), Decision::Allow);
        // The repository adds its own heavy signature.
        let heavy = Rules::with_repository_text("heavy = [\"tools/full-sweep\"]\n").unwrap();
        let Decision::Deny { message, .. } = decide("tools/full-sweep --all", &heavy, BUSY) else { panic!("not a deny") };
        assert!(message.contains("`tools/full-sweep` is marked heavy in this repository's .loadgate.toml and"), "{message}");
    }

    #[test]
    fn gate_repository_light_overrides_heavy_measurements() {
        let light = Rules::with_repository_text("light = [\"dotnet test\"]\n").unwrap();
        let decision = decide("dotnet test", Some(Path::new("/repo")), &ledger(), Some(BUSY), &config(), &light, 16);
        assert_eq!(decision, Decision::Allow);
    }

    #[test]
    fn gate_hook_output_shapes() {
        assert_eq!(hook_output(&Decision::Allow), None);
        assert_eq!(hook_output(&Decision::Override), None);
        let deny = hook_output(&Decision::Deny { signature: "s".into(), message: "why \"x\"".into() }).unwrap();
        let value: serde_json::Value = serde_json::from_str(&deny).unwrap();
        assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(value["hookSpecificOutput"]["permissionDecisionReason"], "why \"x\"");
        let advise = hook_output(&Decision::Advise { signature: "s".into(), message: "note".into() }).unwrap();
        let value: serde_json::Value = serde_json::from_str(&advise).unwrap();
        assert_eq!(value["hookSpecificOutput"]["additionalContext"], "note");
        assert!(value["hookSpecificOutput"].get("permissionDecision").is_none());
    }
}
