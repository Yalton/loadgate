//! How busy this machine is for agents: what the slice watcher sees each
//! round, kept in one small file that other loadgate processes read.

use super::builds::slice_path;
use super::{is_reserve_slice, parse_usage_usec, Slice};
use crate::config::{AgentSlices, Busy};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const FILE: &str = "load.json";

/// An older record says nothing about now: the watcher is not running.
const STALE_SECONDS: f64 = 30.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Load {
    /// Unix seconds.
    pub at: f64,
    /// Cores the agent slices used since the round before.
    pub used: f64,
    /// Threads that were ready to run and held back by a slice's limit, and
    /// the average of that over `average_seconds`.
    pub held_back: f64,
    pub average: f64,
    /// The shared limit in force, in cores.
    pub limit: Option<f64>,
    pub free_gb: Option<f64>,
    /// A `loadgate reserve` run holds a part of the limit.
    pub reserved: bool,
    pub busy: bool,
}

/// `throttled_usec` of a cgroup's cpu.stat: how long its runnable threads
/// were held back by its quota, summed over the CPUs they waited on.
fn parse_throttled_usec(cpu_stat: &str) -> Option<u64> {
    cpu_stat.lines().find_map(|line| line.strip_prefix("throttled_usec "))?.trim().parse().ok()
}

/// The watcher's memory from one round to the next.
#[derive(Debug, Default)]
pub struct Gauge {
    /// Per slice: CPU time used and held back, in microseconds.
    counters: HashMap<String, (u64, u64)>,
    last: Load,
    /// Since when the threads held back have been few.
    calm_since: Option<f64>,
}

impl Gauge {
    /// One round: read the slices, write the file. None of it may disturb
    /// the watcher, so failures are dropped.
    pub fn round(&mut self, dir: &Path, slices: &[Slice], settings: &AgentSlices, limit: Option<f64>, busy: &Busy) {
        let mut counters = HashMap::new();
        for slice in slices {
            let Ok(text) = std::fs::read_to_string(slice_path(dir, &slice.name).join("cpu.stat")) else { continue };
            // A reserved run is held to its own cores on purpose.
            let held = if is_reserve_slice(settings, &slice.name) { 0 } else { parse_throttled_usec(&text).unwrap_or(0) };
            counters.insert(slice.name.clone(), (parse_usage_usec(&text).unwrap_or(0), held));
        }
        let reserved = slices.iter().any(|slice| is_reserve_slice(settings, &slice.name));
        let free_gb = super::builds::free_gb();
        let load = self.step(crate::ledger::now(), counters, Load { limit, free_gb, reserved, ..Load::default() }, busy);
        if let (Some(file), Ok(text)) = (file(), serde_json::to_string(&load)) {
            let _ = crate::ledger::replace(&file, &text);
        }
    }

    /// The load at `now`, from the counters and what `seen` says besides.
    fn step(&mut self, now: f64, counters: HashMap<String, (u64, u64)>, seen: Load, rule: &Busy) -> Load {
        let passed = now - self.last.at;
        let first = self.last.at == 0.0 || passed <= 0.0;
        let mut load = Load { at: now, busy: self.last.busy, average: self.last.average, ..seen };
        if !first {
            for (name, (used, held)) in &counters {
                let Some((used_before, held_before)) = self.counters.get(name) else { continue };
                load.used += used.saturating_sub(*used_before) as f64 / 1e6 / passed;
                load.held_back += held.saturating_sub(*held_before) as f64 / 1e6 / passed;
            }
            let weight = if rule.average_seconds > 0.0 { 1.0 - (-passed / rule.average_seconds).exp() } else { 1.0 };
            load.average += (load.held_back - load.average) * weight;
        }
        self.calm_since = if load.average < rule.calm_threads { self.calm_since.or(Some(now)) } else { None };
        let short_of_memory = load.free_gb.is_some_and(|free| free < rule.free_gb);
        if load.average >= rule.threads || short_of_memory {
            load.busy = true;
        } else if self.calm_since.is_some_and(|since| now - since >= rule.calm_seconds) {
            load.busy = false;
        }
        self.counters = counters;
        self.last = load;
        load
    }
}

fn file() -> Option<PathBuf> {
    crate::ledger::state_dir().map(|dir| dir.join(FILE))
}

/// The load as last written; None when the watcher does not run.
pub fn current() -> Option<Load> {
    let load: Load = serde_json::from_str(&std::fs::read_to_string(file()?).ok()?).ok()?;
    ((crate::ledger::now() - load.at).abs() <= STALE_SECONDS).then_some(load)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rounds three seconds apart with this many threads held back; the
    /// busy answer after each.
    fn rounds(gauge: &mut Gauge, start: f64, held_back: f64, count: usize, free_gb: f64) -> Vec<bool> {
        (1..=count)
            .map(|round| {
                let (used, held) = gauge.counters.get("a.slice").copied().unwrap_or_default();
                let counters = HashMap::from([("a.slice".to_string(), (used + 6_000_000, held + (held_back * 3e6) as u64))]);
                let seen = Load { free_gb: Some(free_gb), ..Load::default() };
                gauge.step(start + 3.0 * round as f64, counters, seen, &Busy::default()).busy
            })
            .collect()
    }

    #[test]
    fn load_is_busy_after_a_while_and_calm_only_after_longer() {
        let mut gauge = Gauge::default();
        assert_eq!(rounds(&mut gauge, 1000.0, 0.0, 3, 40.0), [false; 3]);
        assert_eq!(gauge.last.used, 2.0);
        let entering = rounds(&mut gauge, 1009.0, 5.0, 10, 40.0);
        assert!(!entering[0] && entering[9], "one round is not enough: {entering:?}");
        let short_pause = rounds(&mut gauge, 1039.0, 0.0, 10, 40.0);
        assert_eq!(short_pause, [true; 10], "a pause of 30 s");
        assert!(!rounds(&mut gauge, 1069.0, 0.0, 30, 40.0)[29]);
        assert!(rounds(&mut gauge, 1159.0, 0.0, 1, 3.0)[0], "short of memory");
    }

    #[test]
    fn throttled_time_is_read_from_cpu_stat() {
        assert_eq!(parse_throttled_usec("usage_usec 5\nnr_throttled 2\nthrottled_usec 77\n"), Some(77));
        assert_eq!(parse_throttled_usec("usage_usec 5\n"), None);
    }
}
