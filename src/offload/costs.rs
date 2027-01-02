//! What each exact check command cost here, run by run. The ledger's
//! signatures (`cargo test`) hold small filtered runs and whole suites
//! together; agents repeat the same words often enough to tell them apart.

use crate::ledger;
use crate::slices::builds::listed_as;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

/// Options that only ask the program about itself.
const ASKING: &[&str] = &["--version", "-V", "--help", "-h"];

/// Options that pick single tests.
const PICKING: &[&str] = &["-k", "-run", "--run", "--filter", "--test", "--lf", "--last-failed"];

/// Options whose next word is a value and picks nothing.
const WITH_VALUE: &[&str] = &[
    "-p", "--package", "-F", "--features", "--target", "--target-dir", "--manifest-path", "--profile", "--config", "-c",
    "-j", "--jobs", "-n", "--color", "--exclude", "-o", "-W", "--rootdir", "-s", "-t", "-timeout", "-count", "-tags", "--timeout",
];

/// More words than this are not one short test.
const FEW: usize = 3;

/// Whether an entry of `offload.heavy` for `signature` takes these words for
/// heavy: any words when it ends in ` *`, else a whole suite. `args` are the
/// words after the program.
pub fn is_suite(entry: &str, signature: &str, args: &[String], dir: &Path) -> bool {
    if args.iter().any(|word| ASKING.contains(&word.as_str())) {
        return false;
    }
    let (kind, any) = entry.strip_suffix(" *").map_or((entry, false), |kind| (kind, true));
    listed_as(signature, kind) && (any || !picks_few(signature, args, dir))
}

fn picks_few(signature: &str, args: &[String], dir: &Path) -> bool {
    let mut picked = 0;
    let mut before = "";
    for word in args {
        let option = word.split('=').next().unwrap_or(word);
        if PICKING.contains(&option) {
            return true;
        }
        let value = WITH_VALUE.contains(&std::mem::replace(&mut before, word));
        // `test` of `cargo test`, `discover` of unittest, a number, a
        // directory, `./...` and a project file name no single test.
        let broad = value
            || word.starts_with('-')
            || signature.split(' ').any(|part| part == word)
            || word == "discover"
            || word.parse::<f64>().is_ok()
            || word.ends_with("...")
            || [".sln", ".slnx", ".csproj"].iter().any(|end| word.ends_with(end))
            || dir.join(word).is_dir();
        picked += usize::from(!broad);
    }
    (1..=FEW).contains(&picked)
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suite_is_told_from_a_single_test() {
        let dir = std::env::temp_dir();
        std::fs::create_dir_all(dir.join("loadgate-suite-tests")).unwrap();
        let suite = |entry: &str, command: &str| {
            let words: Vec<String> = command.split(' ').map(str::to_string).collect();
            let signature = if words.len() > 1 && words[0] != "pytest" && words[0] != "blender" { words[..2].join(" ") } else { words[0].clone() };
            is_suite(entry, &signature, &words[1..], &dir)
        };
        for whole in ["cargo test", "cargo test --release --workspace -j 4", "cargo test -p app -- --nocapture", "cargo test --features a,b"] {
            assert!(suite("cargo test", whole), "{whole}");
        }
        for single in ["cargo test one_name", "cargo test --test one", "cargo test -- one_name", "cargo test --help", "cargo clippy"] {
            assert!(!suite("cargo test", single), "{single}");
        }
        for whole in ["pytest", "pytest -q -x", "pytest loadgate-suite-tests", "pytest -n 8 .", "pytest a.py b.py c.py d.py"] {
            assert!(suite("pytest", whole), "{whole}");
        }
        for single in ["pytest tests/a.py", "pytest -q tests/a.py::test_one", "pytest -k one", "pytest tests/a.py -p no:cacheprovider"] {
            assert!(!suite("pytest", single), "{single}");
        }
        assert!(suite("go test", "go test ./...") && suite("go test", "go test -race -count=1 ./..."));
        assert!(!suite("go test", "go test -run TestOne ./...") && !suite("go test", "go test -run=TestOne ./a"));
        assert!(suite("dotnet test", "dotnet test App.sln") && !suite("dotnet test", "dotnet test --filter Name=One"));
        assert!(suite("blender *", "blender -b --python cut.py") && !suite("blender *", "blender --version"));
        assert!(suite("cargo build *", "cargo build --bin one"));
    }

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
