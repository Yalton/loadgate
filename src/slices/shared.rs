//! One memory limit for the agent slices and the builds slice together. See
//! docs/design.md section "Shared memory limit".
//!
//! The slices are siblings under the user manager, so no kernel limit can
//! hold them together. Only the heavy jobs, in the builds slice, may be
//! ended for memory: the watcher gives that slice what the agent sessions
//! leave of the shared limit, and a job starts only when there is room.
//! The watcher also marks the processes, so that whatever ends programs
//! when the whole machine is short takes jobs first, then sessions, and
//! only then the programs of the person at the desktop.

use super::builds::{self, GB};
use super::{matches, reservation};
use crate::config::{AgentMemory, AgentSlices, Config};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The limit the watcher keeps now, in GB, and why it is that one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    pub gb: f64,
    pub reason: String,
}

/// The limit for what is known now. `game`: None when it cannot be told,
/// which counts as a game.
pub fn limit_now(memory: &AgentMemory, game: Option<bool>, away: bool) -> Limit {
    let (gb, reason) = match game {
        Some(true) => (memory.game_max_gb, "a game runs"),
        None => (memory.game_max_gb, "it is unknown whether a game runs, which counts as one"),
        Some(false) if away => (memory.away_max_gb, "nobody is at the desktop"),
        Some(false) => (memory.max_gb, "the desktop is in use"),
    };
    Limit { gb, reason: reason.to_string() }
}

/// The bytes a cgroup holds that cannot be had back without ending or
/// swapping something: program memory, files in tmpfs such as /tmp, and
/// kernel memory. Page cache is left out: the kernel drops it when needed.
pub fn parse_held(memory_stat: &str) -> Option<u64> {
    let value = |key: &str| {
        memory_stat.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(' ')?.trim().parse::<u64>().ok())
    };
    let kernel = value("kernel").unwrap_or(0).saturating_sub(value("slab_reclaimable").unwrap_or(0));
    Some(value("anon")? + value("shmem").unwrap_or(0) + kernel)
}

fn held_gb(dir: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
    parse_held(&text).map(|bytes| bytes as f64 / GB)
}

/// The agent slices under the user manager's cgroup `dir`.
fn agent_slices(dir: &Path, settings: &AgentSlices) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with(".slice") && settings.patterns.iter().any(|pattern| matches(pattern, &name))
        })
        .map(|entry| entry.path())
        .collect()
}

/// What the shared limit looks like at one moment, in GB.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    pub limit: Limit,
    /// Held by the agent slices, their files in /tmp included.
    pub sessions: f64,
    /// Held by the heavy jobs in the builds slice.
    pub jobs: f64,
}

impl Look {
    /// Measure below the user manager's cgroup `dir`. A slice that does not
    /// exist or cannot be read holds nothing.
    pub fn take(dir: &Path, limit: Limit, settings: &AgentSlices) -> Look {
        let held = |slice: &PathBuf| held_gb(slice).unwrap_or(0.0);
        Look {
            limit,
            sessions: agent_slices(dir, settings).iter().map(held).sum(),
            jobs: settings.builds_slice.as_ref().map_or(0.0, |slice| held(&dir.join(slice))),
        }
    }

    /// What is left under the limit; below 0 when more is held than allowed.
    pub fn room(&self) -> f64 {
        self.limit.gb - self.sessions - self.jobs
    }

    pub fn describe(&self) -> String {
        format!(
            "all agents together may use {} GB while {}; their sessions, with their files in /tmp, hold {:.1} GB and heavy jobs {:.1} GB",
            self.limit.gb, self.limit.reason, self.sessions, self.jobs
        )
    }
}

/// The shared limit as a job about to start sees it: the limit from the
/// watcher's heartbeat, or the lowest one when no watcher runs. None when
/// the shared limit is off or there is no user manager.
pub fn look(config: &Config) -> Option<Look> {
    let memory = config.agent_memory.as_ref()?;
    let dir = super::locate().ok()?;
    let limit = watched_limit().unwrap_or_else(|| Limit {
        gb: memory.game_max_gb,
        reason: "no slice watcher tells which limit holds".to_string(),
    });
    Some(Look::take(&dir, limit, &config.agent_slices))
}

/// The limit a running watcher keeps.
pub fn watched_limit() -> Option<Limit> {
    let beat = reservation::read_heartbeat(&reservation::dir()?)?;
    beat.memory.clone().filter(|_| beat.fresh(crate::ledger::now()))
}

/// Differences below this share of the limit do not move the builds
/// slice's own limit, which would otherwise change every round; it is also
/// the least that slice gets, and what a job may still grow when the limit
/// has come down to what the jobs hold.
const STEP: f64 = 0.01;

/// Jobs count as done after this long without using the processor. Build
/// servers left behind by a build would otherwise keep an old limit alive.
const DONE_AFTER: Duration = Duration::from_secs(30);

/// The builds slice's own memory limit, in GB: what the sessions leave of
/// `limit`, at most `most`. It is lowered no further than to what the jobs
/// hold, so lowering it ends none of them; `now` is the one in force.
pub fn jobs_limit(limit: f64, most: f64, look: &Look, now: Option<f64>) -> f64 {
    let step = limit * STEP;
    let wanted = (limit - look.sessions).max(step).min(most);
    let Some(now) = now else { return wanted };
    if (wanted - now).abs() < step && now <= most {
        now
    } else if wanted < now {
        wanted.max((look.jobs + step).min(now)).min(most)
    } else {
        wanted
    }
}

/// Remembers, from round to round, the limit the running jobs started
/// under: when the shared limit drops because a game starts, they may
/// finish under the old one, while new jobs see the new one.
#[derive(Default)]
pub struct Keeper {
    started_under: Option<f64>,
    busy_at: Option<Instant>,
}

impl Keeper {
    /// The limit the running jobs count against. `busy`: the jobs use the
    /// processor now. `highest`: what jobs found running at the start of the
    /// watcher may have started under.
    pub fn limit(&mut self, limit: f64, highest: f64, busy: bool, now: Instant) -> f64 {
        if busy {
            self.busy_at = Some(now);
        }
        let working = self.busy_at.is_some_and(|at| now.duration_since(at) < DONE_AFTER);
        let kept = match self.started_under {
            _ if !working => limit,
            None => highest,
            Some(before) => before.max(limit),
        };
        self.started_under = Some(kept);
        kept
    }
}

/// Raise `oom_score_adj` of every process in the builds slice and in the
/// agent slices. It is never lowered, which would need privileges, and
/// children inherit it. Returns how many processes were changed.
pub fn mark(dir: &Path, memory: &AgentMemory, settings: &AgentSlices) -> usize {
    let sessions = agent_slices(dir, settings).into_iter().map(|slice| (slice, memory.session_oom_score));
    let jobs = settings.builds_slice.iter().map(|slice| (dir.join(slice), memory.job_oom_score));
    jobs.chain(sessions)
        .map(|(slice, score)| builds::pids_under(&slice).into_iter().filter(|&pid| raise(pid, score)).count())
        .sum()
}

fn raise(pid: u32, score: i32) -> bool {
    let file = format!("/proc/{pid}/oom_score_adj");
    let now = std::fs::read_to_string(&file).ok().and_then(|text| text.trim().parse::<i32>().ok());
    now.is_some_and(|now| now < score) && std::fs::write(&file, score.to_string()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> AgentMemory {
        AgentMemory {
            max_gb: 26.0,
            game_max_gb: 20.0,
            away_max_gb: 30.0,
            game_command: Some("game".into()),
            game_check_seconds: 3.0,
            job_start_gb: 4.0,
            job_oom_score: 1000,
            session_oom_score: 400,
        }
    }

    fn held(limit: f64, sessions: f64, jobs: f64) -> Look {
        Look { limit: Limit { gb: limit, reason: "a game runs".into() }, sessions, jobs }
    }

    #[test]
    fn a_game_comes_before_everything_and_an_unknown_answer_counts_as_one() {
        let gb = |game, away| limit_now(&memory(), game, away).gb;
        assert_eq!(gb(Some(true), false), 20.0);
        assert_eq!(gb(Some(true), true), 20.0);
        assert_eq!(gb(None, true), 20.0);
        assert_eq!(gb(Some(false), false), 26.0);
        assert_eq!(gb(Some(false), true), 30.0);
    }

    #[test]
    fn tmp_files_count_and_page_cache_does_not() {
        let stat = "anon 1000\nfile 9000\nkernel 500\nkernel_stack 7\nshmem 2000\nslab_reclaimable 300\nslab 400\n";
        assert_eq!(parse_held(stat), Some(3200));
        assert_eq!(parse_held("anon 5\n"), Some(5));
        assert_eq!(parse_held(""), None);
    }

    #[test]
    fn jobs_get_what_the_sessions_leave() {
        assert_eq!(jobs_limit(26.0, 30.0, &held(26.0, 10.0, 0.0), None), 16.0);
        assert_eq!(jobs_limit(30.0, 12.0, &held(30.0, 10.0, 0.0), None), 12.0, "never above the builds limit");
        assert_eq!(jobs_limit(26.0, 30.0, &held(26.0, 10.1, 0.0), Some(16.0)), 16.0, "a small change is left alone");
        assert_eq!(jobs_limit(26.0, 30.0, &held(26.0, 8.0, 3.0), Some(16.0)), 18.0);
    }

    #[test]
    fn sessions_over_the_limit_leave_the_least_and_lowering_never_cuts_into_a_job() {
        assert_eq!(jobs_limit(20.0, 30.0, &held(20.0, 25.0, 0.0), Some(16.0)), 0.2);
        assert_eq!(jobs_limit(20.0, 30.0, &held(20.0, 15.0, 9.0), Some(16.0)), 9.2);
        // The next round does not let it creep up again.
        assert_eq!(jobs_limit(20.0, 30.0, &held(20.0, 15.0, 9.19), Some(9.2)), 9.2);
    }

    #[test]
    fn running_jobs_finish_under_the_limit_they_started_with() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut keeper = Keeper::default();
        assert_eq!(keeper.limit(30.0, 30.0, false, at(0)), 30.0);
        assert_eq!(keeper.limit(30.0, 30.0, true, at(3)), 30.0);
        assert_eq!(keeper.limit(20.0, 30.0, true, at(6)), 30.0, "a game starts beside a job");
        assert_eq!(keeper.limit(20.0, 30.0, false, at(20)), 30.0, "a pause is not the end");
        assert_eq!(keeper.limit(20.0, 30.0, false, at(40)), 20.0);
        assert_eq!(keeper.limit(20.0, 30.0, true, at(43)), 20.0, "a job started during the game");
        let mut found_running = Keeper::default();
        assert_eq!(found_running.limit(20.0, 30.0, true, at(0)), 30.0);
    }

    #[test]
    fn a_score_is_raised_and_never_lowered() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let score = || std::fs::read_to_string(format!("/proc/{}/oom_score_adj", child.id())).unwrap().trim().parse::<i32>();
        let before = score().unwrap();
        let higher = (before + 1000) / 2;
        assert_eq!(raise(child.id(), higher), higher > before);
        assert_eq!(score().unwrap(), higher.max(before));
        assert!(!raise(child.id(), 0), "lowering is refused");
        assert_eq!(score().unwrap(), higher.max(before));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
