//! Whether a heavy command may run on this machine: why, until when, and
//! whether it waits for a game to end.

use super::costs::Costs;
use super::judge::Context;
use super::run::Check;
use crate::config::{Config, Offload, Reason, HERE_VARIABLE};
use crate::ledger;
use crate::slices::{builds, presence, reserve::quote};
use std::time::{Duration, Instant};

/// What is to become of one listed command, and why.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// It belongs on a server. `instead`: the command that runs it there,
    /// or what is missing for that.
    Server { why: String, instead: Result<String, String> },
    Here { why: String, waits_for_game: bool, note: Option<String> },
}

impl Decision {
    fn here(why: String) -> Decision {
        Decision::Here { why, waits_for_game: false, note: None }
    }

    fn with(reason: &Reason, how: &str) -> Decision {
        Decision::Here { why: format!("{how} {}: {}", reason.name, reason.text), waits_for_game: reason.waits_for_game, note: None }
    }

    pub fn why(&self) -> &str {
        match self {
            Decision::Server { why, .. } | Decision::Here { why, .. } => why,
        }
    }
}

fn today() -> String {
    ledger::local_time(ledger::now()).chars().take(10).collect()
}

/// The reason the agent named, when the settings know it.
fn named(settings: &Offload) -> Option<&Reason> {
    let name = std::env::var(HERE_VARIABLE).ok()?;
    settings.reasons.iter().find(|reason| reason.name == name)
}

pub fn decide(check: &Check) -> Decision {
    let settings = &check.config.offload;
    let (work, day) = (check.work(), today());
    if let Some(reason) = named(settings).filter(|reason| reason.holds(&day)) {
        return Decision::with(reason, "named");
    }
    if let Some(reason) = work.reason(settings).filter(|reason| reason.holds(&day)) {
        return Decision::with(reason, "found");
    }
    let why = match work.expected_heavy(&Context { config: &check.config, costs: &Costs::load() }) {
        Ok(why) => why,
        Err(light) => return Decision::here(light),
    };
    // A commit or a push must not fail for where its checks run.
    if std::env::var_os("GIT_EXEC_PATH").is_some() {
        return Decision::here("started by a git hook".to_string());
    }
    if !check.top.join(&settings.marker).is_file() {
        let missing = format!("this project has no {}, the file that lets a server run its checks", settings.marker);
        return match &settings.marker_needed_from {
            Some(from) if *from <= day => Decision::Server { why, instead: Err(format!("{missing}. Add it first")) },
            from => {
                let end = from.as_ref().map_or(String::new(), |from| format!(" From {from} on this command is refused here."));
                Decision::Here { why: missing.clone(), waits_for_game: false, note: Some(format!("loadgate: {missing}.{end}")) }
            }
        };
    }
    let variables = check.variables();
    let tied = work.tied(settings).or_else(|| variables.as_ref().err().cloned());
    if let Some(tied) = tied {
        return match settings.reasons.iter().find(|reason| reason.for_files) {
            Some(reason) if reason.holds(&day) => Decision::here(tied),
            _ => Decision::Server { why, instead: Err(format!("a server cannot run it as it is ({tied})")) },
        };
    }
    Decision::Server { why, instead: Ok(server_command(check, &variables.unwrap_or_default())) }
}

/// The command that runs the check on a server, for the directory the
/// agent's own command was started in.
fn server_command(check: &Check, variables: &[(String, String)]) -> String {
    let settings = &check.config.offload;
    let mut words = check.rules.travel.prefix.clone();
    // A prefix that is a path counts from the top of the tree.
    if let Some(program) = words.first_mut().filter(|program| program.contains('/')) {
        let depth = check.dir.strip_prefix(&check.top).map_or(0, |below| below.components().count());
        if depth > 0 {
            *program = format!("{}{}", "../".repeat(depth), program.trim_start_matches("./"));
        }
    }
    if !variables.is_empty() {
        words.push("env".to_string());
        words.extend(variables.iter().map(|(name, value)| format!("{name}={value}")));
    }
    words.extend(check.work().remote_words(settings));
    let front = [settings.command.as_str(), check.config.offload_command.as_deref().unwrap_or_default()];
    let front = front.into_iter().find(|front| !front.trim().is_empty()).unwrap_or("(offload.command is not set)");
    let meter = std::env::var("LOADGATE_METER").unwrap_or_default();
    let start = std::fs::read_link(format!("/proc/{meter}/cwd")).ok();
    let go = match start {
        Some(start) if start == check.dir => String::new(),
        _ => format!("cd {} && ", quote(&[check.dir.to_string_lossy().into_owned()])),
    };
    format!("{go}{} {}", front.trim(), quote(&words))
}

fn refusal(settings: &Offload, why: &str, instead: &Result<String, String>) -> String {
    let what = match instead {
        Ok(command) => format!("Run it there: {command}"),
        Err(missing) => format!("There is no command for that yet: {missing}."),
    };
    let day = today();
    let names: Vec<String> = settings
        .reasons
        .iter()
        .filter(|reason| reason.holds(&day))
        .map(|reason| {
            let end = reason.until.as_ref().map_or(String::new(), |until| format!(", until {until}"));
            format!("{HERE_VARIABLE}={} ({}{end})", reason.name, reason.text)
        })
        .collect();
    let named = std::env::var(HERE_VARIABLE).ok().filter(|name| !name.is_empty());
    let unknown = named.map_or(String::new(), |name| format!(" {HERE_VARIABLE}={name} is not a reason that holds today."));
    let except = if names.is_empty() { String::new() } else { format!(" Only if no server can run it, name the reason in front of the command: {}.", names.join(" or ")) };
    format!(
        "loadgate: not started, because heavy jobs run on a server and not on this machine ({why}). {what}\n\
         loadgate: when the servers are full, wait; when they are closed or cannot run it, stop and report that this job did not run. Do not start it here in another way.{unknown}{except}"
    )
}

/// The message with which the command is not started; None: it may run. A
/// command that needs the screen has then waited for a game to end.
pub fn stops(check: &Check, decision: &Decision) -> Option<String> {
    match decision {
        Decision::Server { why, instead } => Some(refusal(&check.config.offload, why, instead)),
        Decision::Here { note, waits_for_game, why } => {
            if let Some(note) = note {
                eprintln!("{note}");
            }
            if *waits_for_game { wait_for_game(&check.config, why).err() } else { None }
        }
    }
}

fn wait_for_game(config: &Config, why: &str) -> Result<(), String> {
    let Some(memory) = &config.agent_memory else { return Ok(()) };
    let clock = Instant::now();
    let most = config.offload.game_wait_seconds;
    let mut told = false;
    while presence::game_runs(memory) {
        let left = most - clock.elapsed().as_secs_f64();
        if left <= 0.0 {
            return Err(format!(
                "loadgate: not started: a game still runs on this machine after {most:.0} s, and this job ({why}) waits until it has ended. Do other work first and start it again later; do not try in a loop."
            ));
        }
        if !told {
            eprintln!("loadgate: waiting for the game on this machine to end before this job starts ({why}); up to {most:.0} s.");
            told = true;
        }
        std::thread::sleep(Duration::from_secs_f64(memory.game_check_seconds.min(left).max(0.05)));
    }
    if told {
        eprintln!("loadgate: the game has ended; starting after {:.0} s.", clock.elapsed().as_secs_f64());
    }
    Ok(())
}

/// `loadgate offload wait-for-game NAME`: the meter puts it in front of a
/// whole command that names such a reason, since what needs the screen in it
/// may be a program nobody listed. Returns the exit status.
pub fn wait_command(name: Option<&String>) -> u8 {
    let Ok(config) = Config::load() else { return 0 };
    let reason = config.offload.reasons.iter().find(|reason| Some(&reason.name) == name && reason.waits_for_game);
    match reason.map(|reason| wait_for_game(&config, &reason.text)) {
        Some(Err(message)) => {
            eprintln!("{message}");
            builds::REFUSED
        }
        _ => 0,
    }
}
