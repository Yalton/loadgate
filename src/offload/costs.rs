//! What each exact check command cost here, run by run. The ledger's
//! signatures (`cargo test`) hold small filtered runs and whole suites
//! together; agents repeat the same words often enough to tell them apart.

use crate::ledger;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

const FILE: &str = "offload-costs.json";
const KEPT_RUNS: usize = 5;
const KEPT_COMMANDS: usize = 1000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Known {
    /// When it last ran, for dropping the oldest.
    t: f64,
    cpu: Vec<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Costs(BTreeMap<String, Known>);

fn key(root: &str, words: &str) -> String {
    format!("{root}\t{words}")
}

fn file() -> Option<PathBuf> {
    ledger::state_dir().map(|dir| dir.join(FILE))
}

impl Costs {
    pub fn load() -> Costs {
        file()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Two commands that end together can lose one of the two runs; the
    /// next run makes up for it.
    pub fn save(&self) {
        if let (Some(file), Ok(text)) = (file(), serde_json::to_string(self)) {
            let _ = ledger::replace(&file, &text);
        }
    }

    pub fn add(&mut self, root: &str, words: &str, t: f64, cpu: f64) {
        let known = self.0.entry(key(root, words)).or_default();
        known.t = t;
        known.cpu.push(cpu);
        if known.cpu.len() > KEPT_RUNS {
            known.cpu.remove(0);
        }
        if self.0.len() > KEPT_COMMANDS {
            let oldest = self.0.iter().min_by(|a, b| a.1.t.total_cmp(&b.1.t)).map(|(key, _)| key.clone());
            oldest.and_then(|key| self.0.remove(&key));
        }
    }

    /// The median cost and the number of runs it is from.
    pub fn median(&self, root: &str, words: &str) -> Option<(f64, usize)> {
        let runs = &self.0.get(&key(root, words))?.cpu;
        median(runs.clone()).map(|cpu| (cpu, runs.len()))
    }
}

pub fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_keep_the_last_runs_of_each_command() {
        let mut costs = Costs::default();
        for cpu in [900.0, 900.0, 900.0, 5.0, 5.0, 5.0] {
            costs.add("/r", "cargo test a", cpu, cpu);
        }
        assert_eq!(costs.median("/r", "cargo test a"), Some((5.0, KEPT_RUNS)));
        assert_eq!(costs.median("/other", "cargo test a"), None);
        for t in 0..KEPT_COMMANDS {
            costs.add("/r", &format!("cargo test {t}"), 1000.0 + t as f64, 1.0);
        }
        assert_eq!(costs.0.len(), KEPT_COMMANDS);
        assert_eq!(costs.median("/r", "cargo test a"), None, "the oldest went");
    }
}
