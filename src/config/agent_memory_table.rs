//! The `[agent_memory]` table.

use super::{AgentSlices, Builds};
use serde::Deserialize;

/// `[agent_memory]`: one memory limit for the agent slices and the builds
/// slice together. See docs/design.md section "Shared memory limit". Sizes
/// are in GB as systemd counts them (1 GB = 1024^3 bytes).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentMemory {
    /// The limit while somebody uses the desktop.
    pub max_gb: f64,
    /// The limit while `game_command` says a game runs.
    pub game_max_gb: f64,
    /// The limit while nobody is there, as `[agent_slices.away]` tells.
    pub away_max_gb: f64,
    /// Exits 0 while a game runs, 1 while none does; anything else counts
    /// as a game. None: no game is looked for.
    pub game_command: Option<String>,
    /// How often `game_command` runs, and the longest it may take.
    pub game_check_seconds: f64,
    /// A heavy job starts only with this much left under the limit.
    pub job_start_gb: f64,
    /// `oom_score_adj` for the processes of heavy jobs and of agent
    /// sessions, so that whatever frees memory takes them in this order and
    /// before the programs of the person at the desktop. Only ever raised.
    pub job_oom_score: i32,
    pub session_oom_score: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawAgentMemory {
    max_gb: f64,
    game_max_gb: Option<f64>,
    away_max_gb: Option<f64>,
    game_command: Option<String>,
    game_check_seconds: Option<f64>,
    job_start_gb: Option<f64>,
    job_oom_score: Option<i32>,
    session_oom_score: Option<i32>,
}

impl RawAgentMemory {
    pub(super) fn resolve(self, builds: &Builds, slices: &AgentSlices) -> Result<AgentMemory, String> {
        if !builds.enabled() || slices.patterns.is_empty() {
            return Err("agent_memory needs builds.memory_max_gb and agent_slices.patterns: \
                        only the jobs in the builds slice are limited and ended"
                .to_string());
        }
        let size = |name: &str, value: f64| {
            if value.is_finite() && value > 0.0 {
                Ok(value)
            } else {
                Err(format!("agent_memory.{name} must be a number above 0, not {value}"))
            }
        };
        let max_gb = size("max_gb", self.max_gb)?;
        let game_max_gb = size("game_max_gb", self.game_max_gb.unwrap_or(max_gb))?;
        let away_max_gb = size("away_max_gb", self.away_max_gb.unwrap_or(max_gb))?;
        if game_max_gb > max_gb || max_gb > away_max_gb {
            return Err(format!(
                "agent_memory needs game_max_gb <= max_gb <= away_max_gb, not {game_max_gb}, {max_gb}, {away_max_gb}"
            ));
        }
        if self.away_max_gb.is_some() && slices.away.is_none() {
            return Err("agent_memory.away_max_gb needs the [agent_slices.away] table, which tells when nobody is there".to_string());
        }
        let game_command = self.game_command.filter(|command| !command.trim().is_empty());
        if self.game_max_gb.is_some() && game_command.is_none() {
            return Err("agent_memory.game_max_gb needs agent_memory.game_command".to_string());
        }
        let score = |name: &str, value: i32| {
            if (0..=1000).contains(&value) {
                Ok(value)
            } else {
                Err(format!("agent_memory.{name} must be 0 to 1000, not {value}"))
            }
        };
        let job_oom_score = score("job_oom_score", self.job_oom_score.unwrap_or(1000))?;
        let session_oom_score = score("session_oom_score", self.session_oom_score.unwrap_or(400))?;
        if session_oom_score > job_oom_score {
            return Err("agent_memory.session_oom_score must not be above job_oom_score: jobs go first".to_string());
        }
        Ok(AgentMemory {
            max_gb,
            game_max_gb,
            away_max_gb,
            game_command,
            game_check_seconds: size("game_check_seconds", self.game_check_seconds.unwrap_or(3.0))?,
            job_start_gb: size("job_start_gb", self.job_start_gb.unwrap_or(4.0))?,
            job_oom_score,
            session_oom_score,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    const BASE: &str = "[agent_slices]\npatterns = [\"a_*.slice\"]\nmax_cores = 4\n\
                        [agent_slices.away]\nmax_cores = 8\nidle_command = \"idle\"\n[builds]\nmemory_max_gb = 30\n";

    fn load(table: &str) -> Result<Config, String> {
        Config::from_toml(&format!("{BASE}[agent_memory]\n{table}"), 8)
    }

    #[test]
    fn the_three_limits_are_read_and_default_to_the_middle_one() {
        let full = load("max_gb = 26\ngame_max_gb = 20\naway_max_gb = 30\ngame_command = \"game\"").unwrap();
        let memory = full.agent_memory.unwrap();
        assert_eq!((memory.game_max_gb, memory.max_gb, memory.away_max_gb), (20.0, 26.0, 30.0));
        assert_eq!((memory.job_oom_score, memory.session_oom_score, memory.job_start_gb), (1000, 400, 4.0));
        let plain = load("max_gb = 26").unwrap().agent_memory.unwrap();
        assert_eq!((plain.game_max_gb, plain.away_max_gb), (26.0, 26.0));
        assert_eq!(Config::from_toml(BASE, 8).unwrap().agent_memory, None);
    }

    #[test]
    fn a_table_that_cannot_work_is_refused() {
        for (table, why) in [
            ("max_gb = 0", "above 0"),
            ("max_gb = 26\ngame_max_gb = 30\ngame_command = \"g\"", "game_max_gb <="),
            ("max_gb = 26\ngame_max_gb = 20", "game_command"),
            ("max_gb = 26\nsession_oom_score = 1200", "0 to 1000"),
            ("max_gb = 26\njob_oom_score = 300", "jobs go first"),
        ] {
            let error = load(table).unwrap_err();
            assert!(error.contains(why), "{table}: {error}");
        }
        let alone = Config::from_toml("[agent_memory]\nmax_gb = 26", 8).unwrap_err();
        assert!(alone.contains("builds.memory_max_gb"), "{alone}");
    }
}
