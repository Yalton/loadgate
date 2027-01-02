//! `loadgate install`: print what to add to Claude Code's settings and a
//! sample configuration. It changes nothing; the owner pastes the output.
//! See docs/design.md section "Repository".

use crate::config;
use crate::gate::Harness;
use std::path::{Path, PathBuf};

/// The name the binary must be started under to act as the meter; Claude
/// Code's shell prefix holds the path of one executable, with no arguments.
pub const SHELL_NAME: &str = "loadgate-shell";

pub fn shell_link(exe: &Path) -> PathBuf {
    exe.with_file_name(SHELL_NAME)
}

/// The block to merge into `~/.claude/settings.json`.
pub fn settings_json(exe: &Path) -> String {
    let exe_text = exe.to_string_lossy();
    let hook = |subcommand: &str| {
        serde_json::json!([{
            "matcher": "Bash",
            "hooks": [{
                "type": "command",
                "command": format!("{exe_text} hook {subcommand}"),
                "timeout": 5
            }]
        }])
    };
    let settings = serde_json::json!({
        "env": { "CLAUDE_CODE_SHELL_PREFIX": shell_link(exe).to_string_lossy() },
        "hooks": {
            "PreToolUse": hook("pre"),
            "PostToolUse": hook("post"),
            "PostToolUseFailure": hook("post")
        }
    });
    serde_json::to_string_pretty(&settings).unwrap_or_default()
}

pub const SAMPLE_CONFIG: &str = r#"# Every key is optional; the values shown are the defaults.

# Heavy commands are denied when the 1-minute load average is at or above
# this, or when twice this many tasks are runnable.
load_threshold = 24

# A command is heavy when its 90th-percentile CPU seconds and its average
# cores both reach these.
heavy_cpu_seconds = 120
heavy_cores = 3

# Average cores at which a heavy command is also "saturating" (it gets a
# note even when the machine is not loaded). Default: 0.75 x logical cores.
# saturate_cores = 12

# Prefix that runs a command somewhere else. Denies tell the agent to rerun
# with it. Unset: denies suggest `loadgate capped --`.
# offload_command = "vapula run --"

# Cores `loadgate capped` allows when --cores is not given.
capped_cores = 4

# Slices other programs start agents in; `loadgate slices install` keeps
# the weight (and the shared limit, when set) on every slice that matches.
# [agent_slices]
# patterns = ["agents.slice", "ide_agents.slice", "ide_ptys_daemon_*.slice"]
# cpu_weight = 20
# max_cores = 12        # all matching slices together; unset: no limit
# min_cores = 1

# One memory limit for all builds the meter starts; unset memory_max_gb: off.
# [builds]
# memory_max_gb = 30    # hard limit for all builds together; a build over it is stopped
# swap_max_gb = 2
# min_cores = 2         # cores builds keep while a run has cores reserved

# One memory limit for the agent slices and the builds together; needs both
# tables above. See docs/design.md section "Shared memory limit".
# [agent_memory]
# max_gb = 26           # unset: no shared limit
# game_max_gb = 20      # while game_command exits 0
# game_command = "pgrep -x mygame"
"#;

pub fn text(exe: &Path, link_exists: bool, config_path: Option<&Path>) -> String {
    let link = shell_link(exe);
    let mut out = String::new();
    out.push_str(
        "loadgate install: nothing was changed. `loadgate install --apply` does steps\n\
         1 and 2 for you (add --record-only to measure without denying). By hand:\n\n",
    );
    out.push_str("1. Give the binary its second name (the meter runs under it):\n\n");
    if link_exists {
        out.push_str(&format!("   {} already exists.\n\n", link.display()));
    } else {
        out.push_str(&format!("   ln -s {} {}\n\n", exe.display(), link.display()));
    }
    out.push_str(
        "2. Merge this into ~/.claude/settings.json. Keep the hooks that are\n   \
         already there: add each entry below to the list of the same name.\n   \
         For recording only, leave out \"PreToolUse\".\n\n",
    );
    out.push_str(&settings_json(exe));
    out.push_str("\n\n");
    let config_path = config_path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "~/.config/loadgate/config.toml".to_string());
    out.push_str(&format!("3. Optional: create {config_path} from this sample:\n\n"));
    out.push_str(SAMPLE_CONFIG);
    out.push_str(
        "\nThen start a new Claude Code session, run a command in it, and check\n\
         `loadgate ledger`: its last line shows when a command was last metered.\n\
         To undo, remove the entries from settings.json.\n",
    );
    out
}

const USAGE: &str = "\
Usage: loadgate install [--apply [--harness NAME] [--record-only] [--settings FILE]]

  (no option)      Print what to add to Claude Code's settings; change nothing
  --apply          Make the changes: create the loadgate-shell link and merge
                   the hooks and the shell prefix into the settings file. The
                   old file is kept beside it as a backup. Safe to repeat.
  --harness NAME   With --apply: claude (default), codex, gemini, antigravity
                   or opencode. Each has its own file; see the README
  --record-only    With --apply: measure commands but never deny (leaves out,
                   or removes, the PreToolUse hook)
  --settings FILE  With --apply: the file to change (default: the harness's
                   own, e.g. ~/.claude/settings.json)
";

fn is_loadgate_hook(entry: &serde_json::Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|hook| {
            hook["command"].as_str().is_some_and(|command| {
                let mut words = command.split_whitespace();
                let program = words.next().unwrap_or("");
                program.rsplit('/').next() == Some("loadgate") && words.next() == Some("hook")
            })
        })
    })
}

/// Merge loadgate's entries into the text of a settings file. Everything
/// else in the file is kept, in its order. Entries from an earlier run are
/// replaced, so applying twice changes nothing more.
pub fn merged(existing: &str, exe: &Path, record_only: bool) -> Result<String, String> {
    use serde_json::Value;
    let mut settings: Value = if existing.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(existing).map_err(|err| format!("it is not valid JSON ({err})"))?
    };
    let ours: Value = serde_json::from_str(&settings_json(exe)).map_err(|err| err.to_string())?;
    let root = settings.as_object_mut().ok_or("its top level is not an object")?;

    let env = root.entry("env").or_insert_with(|| Value::Object(Default::default()));
    let env = env.as_object_mut().ok_or("\"env\" is not an object")?;
    env.insert("CLAUDE_CODE_SHELL_PREFIX".to_string(), ours["env"]["CLAUDE_CODE_SHELL_PREFIX"].clone());

    let hooks = root.entry("hooks").or_insert_with(|| Value::Object(Default::default()));
    let hooks = hooks.as_object_mut().ok_or("\"hooks\" is not an object")?;
    for event in ["PreToolUse", "PostToolUse", "PostToolUseFailure"] {
        let wanted = !(record_only && event == "PreToolUse");
        if !wanted && !hooks.contains_key(event) {
            continue;
        }
        let list = hooks.entry(event).or_insert_with(|| Value::Array(Vec::new()));
        let list = list.as_array_mut().ok_or(format!("\"hooks.{event}\" is not a list"))?;
        list.retain(|entry| !is_loadgate_hook(entry));
        if wanted {
            list.push(ours["hooks"][event][0].clone());
        }
        if list.is_empty() {
            hooks.remove(event);
        }
    }
    let mut text = serde_json::to_string_pretty(&settings).map_err(|err| err.to_string())?;
    text.push('\n');
    Ok(text)
}

// ---------------------------------------------------------------------------
// Other harnesses
// ---------------------------------------------------------------------------

const OPENCODE_PLUGIN: &str = include_str!("../adapters/opencode/loadgate.ts");

/// Where a harness keeps the file loadgate installs into, under `home`.
pub fn harness_file(harness: Harness, home: &Path) -> PathBuf {
    match harness {
        Harness::Claude => home.join(".claude/settings.json"),
        Harness::Codex => home.join(".codex/hooks.json"),
        Harness::Gemini => home.join(".gemini/settings.json"),
        Harness::Antigravity => home.join(".gemini/config/hooks.json"),
        Harness::OpenCode => home.join(".config/opencode/plugin/loadgate.ts"),
    }
}

fn pre_command(exe: &Path, harness: Harness, record_only: bool) -> String {
    format!(
        "{} hook pre --harness {} --meter{}",
        exe.display(),
        harness.name(),
        if record_only { " --record-only" } else { "" }
    )
}

/// The new text of a harness's file. Everything else in it is kept.
/// Other harnesses keep their before-hook in record-only mode, because it
/// is also what meters the command.
pub fn merged_for(harness: Harness, existing: &str, exe: &Path, record_only: bool) -> Result<String, String> {
    use serde_json::{json, Value};
    if harness == Harness::Claude {
        return merged(existing, exe, record_only);
    }
    if harness == Harness::OpenCode {
        let path = serde_json::to_string(&exe.to_string_lossy()).map_err(|err| err.to_string())?;
        return Ok(OPENCODE_PLUGIN
            .replace("\"__LOADGATE__\"", &path)
            .replace("__RECORD_ONLY__", if record_only { "true" } else { "false" }));
    }
    let mut settings: Value = if existing.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(existing).map_err(|err| format!("it is not valid JSON ({err})"))?
    };
    let root = settings.as_object_mut().ok_or("its top level is not an object")?;
    let pre = pre_command(exe, harness, record_only);
    let post = format!("{} hook post", exe.display());
    // (before event, after event, matcher, timeout)
    let (before, after, matcher, timeout) = match harness {
        Harness::Codex => ("PreToolUse", "PostToolUse", "Bash", 5),
        Harness::Gemini => ("BeforeTool", "AfterTool", "run_shell_command", 5000), // milliseconds
        _ => ("PreToolUse", "PostToolUse", "run_command", 5),
    };
    let entry = |command: &str| json!({ "matcher": matcher, "hooks": [{ "type": "command", "command": command, "timeout": timeout }] });
    if harness == Harness::Antigravity {
        // Antigravity groups hooks under a name of the owner's choosing.
        root.insert("loadgate".to_string(), json!({ before: [entry(&pre)], after: [entry(&post)] }));
    } else {
        let hooks = root.entry("hooks").or_insert_with(|| Value::Object(Default::default()));
        let hooks = hooks.as_object_mut().ok_or("\"hooks\" is not an object")?;
        for (event, command) in [(before, &pre), (after, &post)] {
            let list = hooks.entry(event).or_insert_with(|| Value::Array(Vec::new()));
            let list = list.as_array_mut().ok_or(format!("\"hooks.{event}\" is not a list"))?;
            list.retain(|existing| !is_loadgate_hook(existing));
            list.push(entry(command));
        }
    }
    let mut text = serde_json::to_string_pretty(&settings).map_err(|err| err.to_string())?;
    text.push('\n');
    Ok(text)
}

fn harness_note(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "New Claude Code sessions pick this up. Check with `loadgate ledger` after one has run a command.",
        Harness::Codex => "Codex skips new hooks until you trust them: start Codex, run /hooks, and approve the two loadgate hooks.",
        Harness::Gemini => "New Gemini CLI sessions pick this up.",
        Harness::Antigravity => "New Antigravity sessions pick this up.",
        Harness::OpenCode => "OpenCode loads the plugin when it next starts (restart `opencode serve` if it runs as a service).",
    }
}

fn apply(exe: &Path, settings: &Path, harness: Harness, record_only: bool) -> Result<(), String> {
    let link = shell_link(exe);
    if harness != Harness::Claude {
        // Only Claude Code uses the shell-prefix link.
    } else if link.exists() {
        println!("{} already exists.", link.display());
    } else {
        std::os::unix::fs::symlink(exe, &link).map_err(|err| format!("cannot create {}: {err}", link.display()))?;
        println!("Created {}.", link.display());
    }
    let existing = match std::fs::read_to_string(settings) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("cannot read {}: {err}", settings.display())),
    };
    let text = merged_for(harness, existing.as_deref().unwrap_or(""), exe, record_only)
        .map_err(|problem| format!("{} was not changed: {problem}", settings.display()))?;
    if existing.as_deref() == Some(text.as_str()) {
        println!("{} is already set up.", settings.display());
    } else {
        if existing.is_some() {
            let backup = settings.with_file_name(format!(
                "{}.before-loadgate-{}",
                settings.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
                crate::ledger::now() as u64
            ));
            std::fs::copy(settings, &backup).map_err(|err| format!("cannot write {}: {err}", backup.display()))?;
            println!("Kept the old file as {}.", backup.display());
        } else if let Some(parent) = settings.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
        let temporary = settings.with_extension(format!("loadgate-{}.tmp", std::process::id()));
        std::fs::write(&temporary, &text)
            .and_then(|()| std::fs::rename(&temporary, settings))
            .map_err(|err| {
                let _ = std::fs::remove_file(&temporary);
                format!("cannot write {}: {err}", settings.display())
            })?;
        println!("Updated {}.", settings.display());
    }
    if record_only {
        println!("Mode: record only. Commands are measured; nothing is denied.");
    } else {
        println!("Mode: record and gate. Heavy commands are denied while the machine is loaded.");
    }
    println!("{}", harness_note(harness));
    Ok(())
}

/// `loadgate install`. Returns the process exit code.
pub fn command(args: &[String]) -> u8 {
    let mut apply_changes = false;
    let mut record_only = false;
    let mut settings: Option<PathBuf> = None;
    let mut harness = Harness::Claude;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return 0;
            }
            "--apply" => apply_changes = true,
            "--record-only" => record_only = true,
            "--harness" => match rest.next().and_then(|name| Harness::parse(name)) {
                Some(named) => harness = named,
                None => {
                    eprintln!("loadgate install: --harness needs claude, codex, gemini, antigravity or opencode

{USAGE}");
                    return 2;
                }
            },
            "--settings" => match rest.next() {
                Some(path) => settings = Some(PathBuf::from(path)),
                None => {
                    eprintln!("loadgate install: --settings needs a value\n\n{USAGE}");
                    return 2;
                }
            },
            other => {
                eprintln!("loadgate install: unknown option '{other}'\n\n{USAGE}");
                return 2;
            }
        }
    }
    if !apply_changes && (record_only || settings.is_some() || harness != Harness::Claude) {
        eprintln!("loadgate install: --record-only, --settings and --harness need --apply\n\n{USAGE}");
        return 2;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("loadgate install: cannot find the path of this program: {err}");
            return 1;
        }
    };
    if !apply_changes {
        let link_exists = shell_link(&exe).exists();
        print!("{}", text(&exe, link_exists, config::default_path().as_deref()));
        return 0;
    }
    let settings = match settings.or_else(|| std::env::var_os("HOME").map(|home| harness_file(harness, Path::new(&home)))) {
        Some(settings) => settings,
        None => {
            eprintln!("loadgate install: HOME is not set; name the file with --settings");
            return 1;
        }
    };
    match apply(&exe, &settings, harness, record_only) {
        Ok(()) => 0,
        Err(problem) => {
            eprintln!("loadgate install: {problem}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const EXE: &str = "/home/u/.cargo/bin/loadgate";

    #[test]
    fn install_settings_are_valid_json_with_the_three_hooks_and_the_prefix() {
        let value: serde_json::Value = serde_json::from_str(&settings_json(Path::new(EXE))).unwrap();
        assert_eq!(value["env"]["CLAUDE_CODE_SHELL_PREFIX"], "/home/u/.cargo/bin/loadgate-shell");
        for (event, subcommand) in [("PreToolUse", "pre"), ("PostToolUse", "post"), ("PostToolUseFailure", "post")] {
            let entry = &value["hooks"][event][0];
            assert_eq!(entry["matcher"], "Bash", "{event}");
            assert_eq!(entry["hooks"][0]["type"], "command");
            assert_eq!(entry["hooks"][0]["command"], format!("{EXE} hook {subcommand}"));
        }
        assert_eq!(value["hooks"].as_object().unwrap().len(), 3);
    }

    #[test]
    fn install_sample_config_parses_to_the_defaults() {
        assert_eq!(Config::from_toml(SAMPLE_CONFIG, 16).unwrap(), Config::defaults(16));
        // Uncommented, the optional keys parse too.
        let full = SAMPLE_CONFIG.replace("# saturate_cores", "saturate_cores").replace("# offload_command", "offload_command");
        let config = Config::from_toml(&full, 16).unwrap();
        assert_eq!(config.offload_command.as_deref(), Some("vapula run --"));
    }

    #[test]
    fn install_text_gives_the_link_command_only_when_the_link_is_missing() {
        let missing = text(Path::new(EXE), false, None);
        assert!(missing.contains("ln -s /home/u/.cargo/bin/loadgate /home/u/.cargo/bin/loadgate-shell"));
        assert!(missing.contains("nothing was changed"));
        assert!(missing.contains("~/.config/loadgate/config.toml"));
        let present = text(Path::new(EXE), true, Some(Path::new("/x/config.toml")));
        assert!(!present.contains("ln -s"));
        assert!(present.contains("/home/u/.cargo/bin/loadgate-shell already exists"));
        assert!(present.contains("create /x/config.toml"));
    }

    const EXISTING: &str = r#"{
  "model": "x",
  "env": {"KEEP": "1"},
  "hooks": {
    "Stop": [{"hooks": [{"type": "command", "command": "other stop"}]}],
    "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "/h/guard.py", "timeout": 15}]}],
    "PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "python3 bridge.py tool"}]}]
  },
  "theme": "dark"
}"#;

    fn commands(value: &serde_json::Value, event: &str) -> Vec<String> {
        value["hooks"][event]
            .as_array()
            .map(|list| list.iter().map(|entry| entry["hooks"][0]["command"].as_str().unwrap().to_string()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn install_apply_keeps_existing_settings_and_adds_ours() {
        let text = merged(EXISTING, Path::new(EXE), false).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["model"], "x");
        assert_eq!(value["env"]["KEEP"], "1");
        assert_eq!(value["env"]["CLAUDE_CODE_SHELL_PREFIX"], "/home/u/.cargo/bin/loadgate-shell");
        assert_eq!(commands(&value, "Stop"), ["other stop"]);
        assert_eq!(commands(&value, "PreToolUse"), ["/h/guard.py".to_string(), format!("{EXE} hook pre")]);
        assert_eq!(commands(&value, "PostToolUse"), ["python3 bridge.py tool".to_string(), format!("{EXE} hook post")]);
        assert_eq!(commands(&value, "PostToolUseFailure"), [format!("{EXE} hook post")]);
        // Top-level keys keep their order.
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["model", "env", "hooks", "theme"]);
    }

    #[test]
    fn install_apply_twice_changes_nothing_more_and_follows_a_moved_binary() {
        let once = merged(EXISTING, Path::new(EXE), false).unwrap();
        assert_eq!(merged(&once, Path::new(EXE), false).unwrap(), once);
        let moved = merged(&once, Path::new("/opt/loadgate"), false).unwrap();
        let value: serde_json::Value = serde_json::from_str(&moved).unwrap();
        assert_eq!(commands(&value, "PreToolUse"), ["/h/guard.py", "/opt/loadgate hook pre"]);
        assert_eq!(commands(&value, "PostToolUseFailure"), ["/opt/loadgate hook post"]);
    }

    #[test]
    fn install_apply_record_only_has_no_pre_hook_and_removes_an_earlier_one() {
        let value: serde_json::Value = serde_json::from_str(&merged(EXISTING, Path::new(EXE), true).unwrap()).unwrap();
        assert_eq!(commands(&value, "PreToolUse"), ["/h/guard.py"]);
        assert_eq!(commands(&value, "PostToolUse").len(), 2);
        let gated = merged("", Path::new(EXE), false).unwrap();
        let value: serde_json::Value = serde_json::from_str(&merged(&gated, Path::new(EXE), true).unwrap()).unwrap();
        assert!(value["hooks"].get("PreToolUse").is_none());
        assert_eq!(commands(&value, "PostToolUse"), [format!("{EXE} hook post")]);
    }

    #[test]
    fn install_apply_refuses_a_file_it_cannot_understand() {
        assert!(merged("{not json", Path::new(EXE), false).is_err());
        assert!(merged("[]", Path::new(EXE), false).is_err());
        assert!(merged("{\"hooks\": {\"PostToolUse\": 3}}", Path::new(EXE), false).is_err());
    }

    fn harness_value(harness: Harness, existing: &str, record_only: bool) -> serde_json::Value {
        serde_json::from_str(&merged_for(harness, existing, Path::new(EXE), record_only).unwrap()).unwrap()
    }

    #[test]
    fn install_codex_hooks_are_added_beside_existing_ones() {
        let existing = r#"{"description":"d","hooks":{"PostToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"other"}]}]}}"#;
        let value = harness_value(Harness::Codex, existing, false);
        assert_eq!(value["description"], "d");
        assert_eq!(commands(&value, "PreToolUse"), [format!("{EXE} hook pre --harness codex --meter")]);
        assert_eq!(value["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(commands(&value, "PostToolUse"), ["other".to_string(), format!("{EXE} hook post")]);
        // Record only keeps the before-hook, which meters, and tells it not to deny.
        let value = harness_value(Harness::Codex, existing, true);
        assert_eq!(commands(&value, "PreToolUse"), [format!("{EXE} hook pre --harness codex --meter --record-only")]);
        // Repeating changes nothing more.
        let once = merged_for(Harness::Codex, existing, Path::new(EXE), false).unwrap();
        assert_eq!(merged_for(Harness::Codex, &once, Path::new(EXE), false).unwrap(), once);
    }

    #[test]
    fn install_gemini_uses_its_event_names_and_milliseconds() {
        let value = harness_value(Harness::Gemini, r#"{"theme":"x"}"#, false);
        assert_eq!(value["theme"], "x");
        let before = &value["hooks"]["BeforeTool"][0];
        assert_eq!(before["matcher"], "run_shell_command");
        assert_eq!(before["hooks"][0]["command"], format!("{EXE} hook pre --harness gemini --meter"));
        assert_eq!(before["hooks"][0]["timeout"], 5000);
        assert_eq!(value["hooks"]["AfterTool"][0]["hooks"][0]["command"], format!("{EXE} hook post"));
    }

    #[test]
    fn install_antigravity_writes_one_named_group() {
        let existing = r#"{"vapula":{"Stop":[{"hooks":[{"type":"command","command":"x"}]}]}}"#;
        let value = harness_value(Harness::Antigravity, existing, true);
        assert_eq!(value["vapula"]["Stop"][0]["hooks"][0]["command"], "x");
        let pre = &value["loadgate"]["PreToolUse"][0];
        assert_eq!(pre["matcher"], "run_command");
        assert_eq!(pre["hooks"][0]["command"], format!("{EXE} hook pre --harness antigravity --meter --record-only"));
        assert_eq!(value["loadgate"]["PostToolUse"][0]["hooks"][0]["command"], format!("{EXE} hook post"));
        let once = merged_for(Harness::Antigravity, existing, Path::new(EXE), true).unwrap();
        assert_eq!(merged_for(Harness::Antigravity, &once, Path::new(EXE), true).unwrap(), once);
    }

    #[test]
    fn install_opencode_plugin_gets_the_binary_path_and_mode() {
        let text = merged_for(Harness::OpenCode, "old plugin text", Path::new(EXE), true).unwrap();
        assert!(text.contains(r#"const LOADGATE = "/home/u/.cargo/bin/loadgate""#), "{text}");
        assert!(text.contains("const RECORD_ONLY = true"));
        assert!(!text.contains("__"));
        assert!(merged_for(Harness::OpenCode, "", Path::new(EXE), false).unwrap().contains("const RECORD_ONLY = false"));
    }

    #[test]
    fn install_each_harness_has_its_own_file() {
        let home = Path::new("/home/u");
        assert_eq!(harness_file(Harness::Claude, home), Path::new("/home/u/.claude/settings.json"));
        assert_eq!(harness_file(Harness::Codex, home), Path::new("/home/u/.codex/hooks.json"));
        assert_eq!(harness_file(Harness::Gemini, home), Path::new("/home/u/.gemini/settings.json"));
        assert_eq!(harness_file(Harness::Antigravity, home), Path::new("/home/u/.gemini/config/hooks.json"));
        assert_eq!(harness_file(Harness::OpenCode, home), Path::new("/home/u/.config/opencode/plugin/loadgate.ts"));
    }
}
