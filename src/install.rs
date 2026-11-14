//! `loadgate install`: print what to add to Claude Code's settings and a
//! sample configuration. It changes nothing; the owner pastes the output.
//! See docs/design.md section "Repository".

use crate::config;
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
Usage: loadgate install [--apply [--record-only] [--settings FILE]]

  (no option)      Print what to add to Claude Code's settings; change nothing
  --apply          Make the changes: create the loadgate-shell link and merge
                   the hooks and the shell prefix into the settings file. The
                   old file is kept beside it as a backup. Safe to repeat.
  --record-only    With --apply: measure commands but never deny (leaves out,
                   or removes, the PreToolUse hook)
  --settings FILE  With --apply: the settings file (default
                   ~/.claude/settings.json)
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

fn apply(exe: &Path, settings: &Path, record_only: bool) -> Result<(), String> {
    let link = shell_link(exe);
    if link.exists() {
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
    let text = merged(existing.as_deref().unwrap_or(""), exe, record_only)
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
    println!("New Claude Code sessions pick this up. Check with `loadgate ledger` after one has run a command.");
    Ok(())
}

/// `loadgate install`. Returns the process exit code.
pub fn command(args: &[String]) -> u8 {
    let mut apply_changes = false;
    let mut record_only = false;
    let mut settings: Option<PathBuf> = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return 0;
            }
            "--apply" => apply_changes = true,
            "--record-only" => record_only = true,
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
    if !apply_changes && (record_only || settings.is_some()) {
        eprintln!("loadgate install: --record-only and --settings need --apply\n\n{USAGE}");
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
    let settings = match settings.or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude").join("settings.json"))) {
        Some(settings) => settings,
        None => {
            eprintln!("loadgate install: HOME is not set; name the file with --settings");
            return 1;
        }
    };
    match apply(&exe, &settings, record_only) {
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
}
