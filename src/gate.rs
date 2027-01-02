//! Before-tool hook parsing and rewrite formatting for `loadgate hook pre`.
//! See docs/design.md section "Other harnesses".
//!
//! `run` never fails: anything it cannot do means "allow, silently".

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The command to copy: the original with `prefix` in front. A compound
/// command is wrapped in `sh -c`, because a prefix would only reach its
/// first part. None when it cannot be shown on one line.
pub(crate) fn rewritten(prefix: &str, command: &str, simple: bool) -> Option<String> {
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

/// The agent programs loadgate can sit in front of. Each has its own hook
/// input and output format; see docs/design.md section "Other harnesses".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
}

impl Harness {
    pub fn parse(name: &str) -> Option<Harness> {
        Some(match name {
            "claude" => Harness::Claude,
            "codex" => Harness::Codex,
            "antigravity" => Harness::Antigravity,
            "opencode" => Harness::OpenCode,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Antigravity => "antigravity",
            Harness::OpenCode => "opencode",
        }
    }
}

/// One shell command an agent is about to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub command: String,
    pub cwd: Option<String>,
    pub session: Option<String>,
}

/// Read a harness's before-tool event. None when it is not a shell command
/// in the expected shape.
pub fn parse_call(input: &[u8], harness: Harness) -> Option<Call> {
    let value: serde_json::Value = serde_json::from_slice(input).ok()?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_string);
    match harness {
        // Antigravity: {"toolCall":{"args":{"CommandLine":..,"Cwd":..}},"cwd":..,"conversationId":..}
        Harness::Antigravity => {
            let args = &value["toolCall"]["args"];
            Some(Call {
                command: text(&args["CommandLine"])?,
                cwd: text(&args["Cwd"]).filter(|cwd| !cwd.is_empty()).or_else(|| text(&value["cwd"])),
                session: text(&value["conversationId"]),
            })
        }
        // Claude Code, Codex and the OpenCode plugin:
        // {"tool_input":{"command":..},"cwd":..,"session_id":..}
        _ => Some(Call {
            command: text(&value["tool_input"]["command"])?,
            cwd: text(&value["cwd"]),
            session: text(&value["session_id"]),
        }),
    }
}

/// The command that runs `command` under the meter. Harnesses other than
/// Claude Code have no shell-prefix setting, so the before-tool hook
/// rewrites the command instead.
pub fn metered_command(exe: &str, call: &Call, harness: Harness) -> String {
    let session = match &call.session {
        Some(session) => format!(" --session {}", shell_quote(session)),
        None => String::new(),
    };
    // Antigravity runs commands with bash; the others use the user's shell, which is also the meter's default.
    let shell = match harness {
        Harness::Antigravity => " --shell /bin/bash",
        _ => "",
    };
    format!("{exe} metered{session}{shell} {}", shell_quote(&call.command))
}

/// True when the command already runs through loadgate (`metered`,
/// `capped`), so it must not be wrapped again.
fn already_wrapped(command: &str, exe: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or("");
    first == exe || first.rsplit('/').next() == Some("loadgate")
}

/// What the before-tool hook prints to rewrite a command under the meter;
/// None prints nothing, which every harness reads as "go ahead, unchanged".
pub fn hook_output(harness: Harness, rewrite: Option<&str>) -> Option<String> {
    use serde_json::json;
    let command = rewrite?;
    let output = match harness {
        // Claude Code is metered through its shell prefix, never by a rewrite.
        Harness::Claude => return None,
        // Codex accepts updatedInput only beside "allow".
        Harness::Codex => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": { "command": command },
            }
        }),
        Harness::OpenCode => json!({ "hookSpecificOutput": { "tool_input": { "command": command } } }),
        Harness::Antigravity => json!({ "decision": "allow", "overwrite": { "CommandLine": command } }),
    };
    Some(output.to_string())
}

/// Handle one before-tool event (the JSON the harness writes to the hook's
/// stdin). Returns what to print; None means allow, silently. `meter` asks
/// for the command to be rewritten to run under the meter.
pub fn run(input: &[u8], harness: Harness, meter: bool) -> Option<String> {
    let call = parse_call(input, harness)?;
    let exe = std::env::current_exe().ok().map(|exe| exe.to_string_lossy().into_owned());
    let rewrite = exe
        .filter(|exe| meter && harness != Harness::Claude && !already_wrapped(&call.command, exe))
        .map(|exe| metered_command(&exe, &call, harness));
    hook_output(harness, rewrite.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_rewritten_wraps_compound_and_skips_multiline() {
        assert_eq!(rewritten("pool run --", "cargo test", true).as_deref(), Some("pool run -- cargo test"));
        assert_eq!(
            rewritten("pool run --", "cd a && cargo test 'x'", false).as_deref(),
            Some("pool run -- sh -c 'cd a && cargo test '\\''x'\\'''")
        );
        assert_eq!(rewritten("pool run --", "cd a\ncargo test", false), None);
    }

    #[test]
    fn gate_fails_open_on_non_command_input() {
        for input in [&b""[..], b"not json", b"{}", b"{\"tool_input\":{}}", b"{\"tool_input\":{\"command\":7}}"] {
            assert_eq!(run(input, Harness::Claude, false), None);
            assert_eq!(run(input, Harness::Antigravity, true), None);
        }
    }

    fn output(harness: Harness, rewrite: Option<&str>) -> serde_json::Value {
        serde_json::from_str(&hook_output(harness, rewrite).unwrap()).unwrap()
    }

    #[test]
    fn gate_hook_output_shapes() {
        // Claude Code is never rewritten, even if asked.
        assert_eq!(hook_output(Harness::Claude, None), None);
        assert_eq!(hook_output(Harness::Claude, Some("x")), None);
        // Codex needs "allow" beside updatedInput.
        let value = output(Harness::Codex, Some("w"));
        assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "allow");
        assert_eq!(value["hookSpecificOutput"]["updatedInput"]["command"], "w");
        assert_eq!(hook_output(Harness::Codex, None), None);
        // OpenCode plugin.
        assert_eq!(output(Harness::OpenCode, Some("w")), serde_json::json!({"hookSpecificOutput": {"tool_input": {"command": "w"}}}));
        assert_eq!(hook_output(Harness::OpenCode, None), None);
        // Antigravity.
        assert_eq!(output(Harness::Antigravity, Some("w")), serde_json::json!({"decision": "allow", "overwrite": {"CommandLine": "w"}}));
        assert_eq!(hook_output(Harness::Antigravity, None), None);
    }

    #[test]
    fn gate_parses_each_harness_input() {
        let common = br#"{"session_id":"s1","cwd":"/repo","tool_name":"Bash","tool_input":{"command":"cargo test"}}"#;
        let expected = Call { command: "cargo test".into(), cwd: Some("/repo".into()), session: Some("s1".into()) };
        for harness in [Harness::Claude, Harness::Codex, Harness::OpenCode] {
            assert_eq!(parse_call(common, harness), Some(expected.clone()), "{harness:?}");
        }
        let antigravity = br#"{"hookEventName":"PreToolUse","conversationId":"s1","cwd":"/elsewhere","toolCall":{"id":"t","name":"run_command","args":{"CommandLine":"cargo test","Cwd":"/repo"}}}"#;
        assert_eq!(parse_call(antigravity, Harness::Antigravity), Some(expected.clone()));
        let no_cwd = br#"{"conversationId":"s1","cwd":"/repo","toolCall":{"args":{"CommandLine":"cargo test"}}}"#;
        assert_eq!(parse_call(no_cwd, Harness::Antigravity), Some(expected));
        // Another tool's event.
        assert_eq!(parse_call(br#"{"toolCall":{"args":{"Path":"x"}}}"#, Harness::Antigravity), None);
        assert_eq!(parse_call(common, Harness::Antigravity), None);
    }

    #[test]
    fn gate_metered_rewrite_quotes_the_command_and_is_not_repeated() {
        let call = Call { command: "echo 'hi' && ls".into(), cwd: None, session: Some("s 1".into()) };
        assert_eq!(
            metered_command("/bin/loadgate", &call, Harness::Codex),
            "/bin/loadgate metered --session 's 1' 'echo '\\''hi'\\'' && ls'"
        );
        let anonymous = Call { session: None, ..call };
        assert_eq!(metered_command("/bin/loadgate", &anonymous, Harness::Antigravity), "/bin/loadgate metered --shell /bin/bash 'echo '\\''hi'\\'' && ls'");
        assert!(already_wrapped("/bin/loadgate metered 'x'", "/bin/loadgate"));
        assert!(already_wrapped("loadgate capped -- cargo test", "/bin/loadgate"));
        assert!(already_wrapped("/home/u/.cargo/bin/loadgate capped -- x", "/bin/loadgate"));
        assert!(!already_wrapped("cargo test", "/bin/loadgate"));
    }

    #[test]
    fn gate_harness_names_round_trip() {
        for harness in [Harness::Claude, Harness::Codex, Harness::Antigravity, Harness::OpenCode] {
            assert_eq!(Harness::parse(harness.name()), Some(harness));
        }
        assert_eq!(Harness::parse("cursor"), None);
    }
}
