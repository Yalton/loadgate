//! Whether somebody is using the desktop, for `[agent_slices.away]`: the
//! shared limit may be higher while nobody is. See docs/design.md section
//! "Away from the desktop".
//!
//! What counts as use is decided by commands in the configuration, so this
//! knows no desktop. One prints how long the keyboard and mouse have been
//! idle; the others say whether something is running that a person watches
//! or listens to without touching either. Whatever cannot be read counts as
//! somebody being there.

use crate::config::{AgentMemory, AgentSlices, Away, Config};
use crate::probe;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longest pause between looks while somebody is there, so a changed
/// configuration is noticed.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// How often the in-use commands run while nobody is there. Input is looked
/// for more often; whatever starts a film or a game starts with input.
const IN_USE_EVERY: Duration = Duration::from_secs(10);

/// A reading older than this many seconds beyond the time one look can take
/// no longer counts.
const STALE_MARGIN_SECONDS: f64 = 5.0;

/// What one look found.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    Away,
    /// Somebody is there, or it cannot be told; the text says which.
    Present(String),
}

/// The idle time a command printed: the last word of its output, in
/// milliseconds (`busctl` prints a type before the value).
fn parse_idle(answer: &probe::Answer) -> Result<Duration, String> {
    if answer.code != Some(0) {
        return Err(format!("idle_command failed ({:?})", answer.code));
    }
    answer
        .stdout
        .split_whitespace()
        .last()
        .and_then(|word| word.parse::<u64>().ok())
        .map(Duration::from_millis)
        .ok_or_else(|| "idle_command did not print a number of milliseconds".to_string())
}

/// One look, and how long to wait before the next. Idle time cannot grow
/// faster than the clock, so while somebody is there the next look can wait
/// for the moment they could first count as away; while nobody is, input is
/// looked for every `check_seconds`. `clear`: the in-use commands found
/// nothing a moment ago and are not run again.
fn look(away: &Away, clear: bool, run: &dyn Fn(&str) -> Result<probe::Answer, String>) -> (Reading, Duration) {
    let check = Duration::from_secs_f64(away.check_seconds);
    let needed = Duration::from_secs_f64(away.idle_minutes * 60.0);
    let present = |reason: String, pause: Duration| (Reading::Present(reason), pause.min(LONGEST_PAUSE).max(check));
    let idle = match run(&away.idle_command).and_then(|answer| parse_idle(&answer)) {
        Ok(idle) => idle,
        Err(reason) => return present(format!("unknown, counted as in use: {reason}"), LONGEST_PAUSE),
    };
    if idle < needed {
        return present("keyboard or mouse used recently".to_string(), needed - idle);
    }
    for command in away.in_use_commands.iter().filter(|_| !clear) {
        let reason = match run(command).map(|answer| (answer.code, answer.stdout)) {
            Ok((Some(1), _)) => continue,
            Ok((Some(0), said)) => match said.lines().next().map(str::trim).filter(|line| !line.is_empty()) {
                Some(line) => format!("in use: {line}"),
                None => "in use: an in_use_commands check says so".to_string(),
            },
            Ok((code, _)) => format!("unknown, counted as in use: an in_use_commands check failed ({code:?})"),
            Err(reason) => format!("unknown, counted as in use: an in_use_commands check gave {reason}"),
        };
        return present(reason, LONGEST_PAUSE);
    }
    (Reading::Away, check)
}

/// The shared limit in force for a reading taken `age` ago. `max_cores`
/// itself never changes: reservations are admitted against it, so one made
/// while nobody is there still fits when the limit drops back.
fn limit_for(settings: &AgentSlices, reading: Option<(&Reading, Duration)>) -> Option<(f64, String)> {
    let base = settings.max_cores?;
    let Some(away) = &settings.away else {
        return Some((base, String::new()));
    };
    let one_look = away.check_seconds + away.command_seconds * (1 + away.in_use_commands.len()) as f64;
    Some(match reading {
        None => (base, "not checked yet".to_string()),
        Some((Reading::Present(reason), _)) => (base, reason.clone()),
        Some((Reading::Away, age)) if age.as_secs_f64() > one_look + STALE_MARGIN_SECONDS => {
            (base, "unknown, counted as in use: the check stopped".to_string())
        }
        Some((Reading::Away, _)) => (away.max_cores, "nobody at the desktop".to_string()),
    })
}

/// Whether a reading taken `age` ago says that nobody is there.
fn nobody(settings: &AgentSlices, reading: Option<(&Reading, Duration)>) -> bool {
    let normal = AgentSlices { max_cores: Some(0.0), ..settings.clone() };
    settings.away.is_some() && limit_for(&normal, reading).is_some_and(|(cores, _)| cores > 0.0)
}

/// Whether a game runs, as `agent_memory.game_command` tells, looked at on
/// a thread of its own like the rest.
pub struct GameWatch {
    latest: Arc<Mutex<Option<(bool, Instant)>>>,
}

/// A command's answer: only a plain "no" means that no game runs.
fn says_game(answer: Result<probe::Answer, String>) -> bool {
    !answer.is_ok_and(|answer| answer.code == Some(1))
}

/// Ask now whether a game runs; an answer that cannot be had counts as one.
pub fn game_runs(memory: &AgentMemory) -> bool {
    let limit = Duration::from_secs_f64(memory.game_check_seconds.max(1.0));
    memory.game_command.as_ref().is_some_and(|command| says_game(probe::run(command, None, limit)))
}

impl GameWatch {
    pub fn start() -> GameWatch {
        let latest: Arc<Mutex<Option<(bool, Instant)>>> = Arc::default();
        let shared = latest.clone();
        let spawned = std::thread::Builder::new().name("loadgate-game".to_string()).spawn(move || loop {
            let memory = Config::load().ok().and_then(|config| config.agent_memory);
            let pause = memory.as_ref().map_or(LONGEST_PAUSE, |memory| Duration::from_secs_f64(memory.game_check_seconds));
            if let Some(command) = memory.and_then(|memory| memory.game_command) {
                let game = says_game(probe::run(&command, None, pause));
                *shared.lock().unwrap_or_else(|poison| poison.into_inner()) = Some((game, Instant::now()));
            }
            std::thread::sleep(pause);
        });
        if let Err(err) = spawned {
            eprintln!("cannot start the game check, so a game counts as running: {err}");
        }
        GameWatch { latest }
    }

    /// None: it cannot be told. Without a command there is no game.
    pub fn runs(&self, memory: &AgentMemory) -> Option<bool> {
        if memory.game_command.is_none() {
            return Some(false);
        }
        let (game, at) = (*self.latest.lock().unwrap_or_else(|poison| poison.into_inner()))?;
        let fresh = at.elapsed().as_secs_f64() <= 2.0 * memory.game_check_seconds + STALE_MARGIN_SECONDS;
        fresh.then_some(game)
    }
}

type Latest = Arc<Mutex<Option<(Reading, Instant)>>>;

/// Looks on a thread of its own, so a slow check never holds up a round of
/// the watcher, and wakes the watcher when the answer changes.
pub struct Monitor {
    latest: Latest,
    changed: Receiver<()>,
}

impl Monitor {
    pub fn start() -> Monitor {
        let latest: Latest = Arc::default();
        let (wake, changed) = channel();
        let shared = latest.clone();
        let mut clear_at: Option<Instant> = None;
        let spawned = std::thread::Builder::new().name("loadgate-presence".to_string()).spawn(move || loop {
            let settings = Config::load().ok().and_then(|config| config.agent_slices.away);
            let Some(away) = settings else {
                // Off, or a broken file: no reading, so the normal limit.
                *shared.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
                std::thread::sleep(LONGEST_PAUSE);
                continue;
            };
            let limit = Duration::from_secs_f64(away.command_seconds);
            let clear = clear_at.is_some_and(|at| at.elapsed() < IN_USE_EVERY);
            let (reading, pause) = look(&away, clear, &|command| probe::run(command, None, limit));
            clear_at = match (&reading, clear) {
                (Reading::Present(_), _) => None,
                (Reading::Away, true) => clear_at,
                (Reading::Away, false) => Some(Instant::now()),
            };
            let before = {
                let mut latest = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                latest.replace((reading.clone(), Instant::now()))
            };
            let was_away = before.is_some_and(|(reading, _)| reading == Reading::Away);
            if was_away != (reading == Reading::Away) && wake.send(()).is_err() {
                return; // the watcher is gone
            }
            std::thread::sleep(pause);
        });
        if let Err(err) = spawned {
            eprintln!("cannot start the desktop check, so the limit stays at max_cores: {err}");
        }
        Monitor { latest, changed }
    }

    /// The shared limit in force now and why; None without a shared limit.
    pub fn limit(&self, settings: &AgentSlices) -> Option<(f64, String)> {
        let latest = self.latest.lock().unwrap_or_else(|poison| poison.into_inner());
        limit_for(settings, latest.as_ref().map(|(reading, at)| (reading, at.elapsed())))
    }

    /// Whether nobody is at the desktop now.
    pub fn nobody(&self, settings: &AgentSlices) -> bool {
        let latest = self.latest.lock().unwrap_or_else(|poison| poison.into_inner());
        nobody(settings, latest.as_ref().map(|(reading, at)| (reading, at.elapsed())))
    }

    /// Wait out the pause between rounds, or less when the answer changes.
    pub fn pause(&self, interval: Duration) {
        if let Err(RecvTimeoutError::Disconnected) = self.changed.recv_timeout(interval) {
            std::thread::sleep(interval);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn away() -> Away {
        Away {
            max_cores: 15.0,
            idle_minutes: 10.0,
            idle_command: "idle".into(),
            in_use_commands: vec!["film".into(), "call".into()],
            check_seconds: 1.0,
            command_seconds: 2.0,
        }
    }

    fn settings() -> AgentSlices {
        AgentSlices { max_cores: Some(12.0), away: Some(away()), ..AgentSlices::default() }
    }

    fn said(code: i32, text: &str) -> Result<probe::Answer, String> {
        Ok(probe::Answer { code: Some(code), stdout: text.into() })
    }

    fn seen(idle: &str, film: i32, call: i32) -> (Reading, Duration) {
        look(&away(), false, &|command| match command {
            "idle" => said(0, idle),
            "film" => said(film, "mpv plays sound\n"),
            _ => said(call, ""),
        })
    }

    #[test]
    fn ten_idle_minutes_with_nothing_running_is_away_and_is_checked_every_second() {
        assert_eq!(seen("t 600000\n", 1, 1), (Reading::Away, Duration::from_secs(1)));
    }

    #[test]
    fn recent_input_is_present_until_it_could_first_be_away() {
        let (reading, pause) = seen("t 595000\n", 1, 1);
        assert!(matches!(reading, Reading::Present(_)));
        assert_eq!(pause, Duration::from_secs(5));
        assert_eq!(seen("t 0\n", 1, 1).1, LONGEST_PAUSE);
    }

    #[test]
    fn a_film_or_a_call_is_present_however_long_the_keyboard_is_idle() {
        assert_eq!(seen("t 9000000\n", 0, 1).0, Reading::Present("in use: mpv plays sound".into()));
        assert!(matches!(seen("t 9000000\n", 1, 0).0, Reading::Present(_)));
    }

    #[test]
    fn input_ends_it_even_between_in_use_checks() {
        let quick = |idle: &'static str| {
            look(&away(), true, &move |command| match command {
                "idle" => said(0, idle),
                other => panic!("{other} ran again"),
            })
            .0
        };
        assert_eq!(quick("t 700000\n"), Reading::Away);
        assert!(matches!(quick("t 12\n"), Reading::Present(_)));
    }

    #[test]
    fn whatever_cannot_be_read_counts_as_present() {
        for idle in ["", "none\n", "-5\n"] {
            assert!(matches!(seen(idle, 1, 1).0, Reading::Present(_)), "{idle:?}");
        }
        assert!(matches!(seen("t 9000000\n", 2, 1).0, Reading::Present(_)), "a check that fails");
        let failed = look(&away(), false, &|_| said(1, "t 9000000\n")).0;
        assert!(matches!(failed, Reading::Present(_)), "idle_command failing");
        let hung = look(&away(), false, &|_| Err("no answer within 2 s".into())).0;
        assert!(matches!(hung, Reading::Present(_)));
    }

    #[test]
    fn the_limit_is_raised_only_by_a_fresh_away_reading() {
        let limit = |reading: &Reading, age: u64| {
            limit_for(&settings(), Some((reading, Duration::from_secs(age)))).unwrap().0
        };
        assert_eq!(limit(&Reading::Away, 1), 15.0);
        assert_eq!(limit(&Reading::Away, 60), 12.0, "the check stopped");
        assert_eq!(limit(&Reading::Present("x".into()), 1), 12.0);
        assert_eq!(limit_for(&settings(), None).unwrap().0, 12.0);
        let off = AgentSlices { away: None, ..settings() };
        assert_eq!(limit_for(&off, Some((&Reading::Away, Duration::ZERO))).unwrap().0, 12.0);
        assert_eq!(limit_for(&AgentSlices::default(), None), None);
    }

    #[test]
    fn nobody_is_there_only_by_a_fresh_reading_also_without_a_core_limit() {
        let away = (&Reading::Away, Duration::from_secs(1));
        assert!(nobody(&settings(), Some(away)));
        assert!(nobody(&AgentSlices { max_cores: None, ..settings() }, Some(away)));
        assert!(!nobody(&settings(), Some((&Reading::Away, Duration::from_secs(60)))));
        assert!(!nobody(&settings(), Some((&Reading::Present("x".into()), Duration::ZERO))));
        assert!(!nobody(&settings(), None));
        assert!(!nobody(&AgentSlices { away: None, ..settings() }, Some(away)));
    }

    #[test]
    fn only_a_plain_no_means_that_no_game_runs() {
        assert!(!says_game(said(1, "")));
        assert!(says_game(said(0, "")));
        assert!(says_game(said(127, "")));
        assert!(says_game(Err("no answer within 3 s".into())));
    }
}
