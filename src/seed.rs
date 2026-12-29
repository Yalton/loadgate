//! Classes known without measuring: the seed list compiled into the binary
//! and a repository's `.loadgate.toml`. See docs/design.md section "The
//! ledger".
//!
//! Order of authority, strongest first:
//! 1. the repository file's `light` list (always light);
//! 2. measurements, once a signature has `MEASURED_RUNS` kept runs;
//! 3. the repository file's `heavy` list, then the seed list;
//! 4. measurements from fewer runs.

use crate::config::Config;
use crate::ledger::{Class, Entry};
use serde::Deserialize;
use std::path::Path;

const SEEDS: &str = include_str!("seeds.toml");

/// Kept runs at which measurements override a seed or a repository's
/// `heavy` entry.
pub const MEASURED_RUNS: usize = 3;

pub const REPOSITORY_FILE: &str = ".loadgate.toml";

#[derive(Debug, Default, Deserialize)]
struct RawRules {
    #[serde(default)]
    heavy: Vec<String>,
    #[serde(default)]
    light: Vec<String>,
    #[serde(default)]
    offload: RawTravel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawTravel {
    prefix: String,
    commands: Vec<String>,
    never_words: Vec<String>,
    variables: Vec<String>,
    program_directories: Vec<String>,
}

/// The `[offload]` table of a repository's file: what its check commands
/// need on another host, besides the user's own settings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Travel {
    /// Words in front of every command sent, for example a script that
    /// prepares the host.
    pub prefix: Vec<String>,
    /// More check commands, as signatures.
    pub commands: Vec<String>,
    /// More words that keep a command here.
    pub never_words: Vec<String>,
    /// Variables that go along although they are `local_variables` for the
    /// other repositories; `*` matches any run of characters.
    pub variables: Vec<String>,
    /// Directories, from the top of the tree, whose programs the other host
    /// has under the same name.
    pub program_directories: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawBuilds {
    #[serde(default)]
    build: Vec<String>,
}

/// The compiled-in build signatures (`build` in seeds.toml), normalised.
pub fn build_signatures() -> Vec<String> {
    normalise(toml::from_str::<RawBuilds>(SEEDS).unwrap_or_default().build)
}

/// Where a class came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Measured,
    Seed,
    Repository,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Measured => "measured",
            Source::Seed => "seed",
            Source::Repository => "repository file",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rules {
    pub seed_heavy: Vec<String>,
    pub repository_heavy: Vec<String>,
    pub repository_light: Vec<String>,
    pub travel: Travel,
}

/// Signatures are compared with single spaces between words.
fn normalise(signatures: Vec<String>) -> Vec<String> {
    signatures
        .into_iter()
        .map(|signature| signature.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|signature| !signature.is_empty())
        .collect()
}

impl Rules {
    /// No seeds and no repository file: measurements only.
    #[cfg(test)]
    pub fn none() -> Rules {
        Rules::default()
    }

    /// The compiled-in seed list alone.
    pub fn seeds() -> Rules {
        let raw: RawRules = toml::from_str(SEEDS).unwrap_or_default();
        Rules { seed_heavy: normalise(raw.heavy), ..Rules::default() }
    }

    /// The seed list plus the text of a repository's `.loadgate.toml`.
    pub fn with_repository_text(text: &str) -> Result<Rules, toml::de::Error> {
        let raw: RawRules = toml::from_str(text)?;
        Ok(Rules {
            repository_heavy: normalise(raw.heavy),
            repository_light: normalise(raw.light),
            travel: Travel {
                prefix: raw.offload.prefix.split_whitespace().map(str::to_string).collect(),
                commands: normalise(raw.offload.commands),
                never_words: raw.offload.never_words,
                variables: raw.offload.variables,
                program_directories: raw.offload.program_directories,
            },
            ..Rules::seeds()
        })
    }

    /// The seed list plus `ROOT/.loadgate.toml`. A missing file is not an
    /// error; an unreadable or malformed one is, with the path in the text.
    pub fn load_checked(root: Option<&Path>) -> Result<Rules, String> {
        let path = match root {
            Some(root) => root.join(REPOSITORY_FILE),
            None => return Ok(Rules::seeds()),
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => Rules::with_repository_text(&text)
                .map_err(|err| format!("cannot parse {}: {}", path.display(), err.message())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Rules::seeds()),
            Err(err) => Err(format!("cannot read {}: {err}", path.display())),
        }
    }

    /// As `load_checked`, but a bad repository file is ignored: the gate
    /// must not block or fail because of it.
    pub fn load(root: Option<&Path>) -> Rules {
        Rules::load_checked(root).unwrap_or_else(|_| Rules::seeds())
    }

    /// The class of `signature` and where it came from; None when nothing
    /// is known about it. `entry` is its ledger entry in this repository.
    pub fn classify(&self, signature: &str, entry: Option<&Entry>, config: &Config) -> Option<(Class, Source)> {
        let listed = |list: &[String]| list.iter().any(|listed| listed == signature);
        if listed(&self.repository_light) {
            return Some((Class::Light, Source::Repository));
        }
        let measured = entry.filter(|entry| !entry.runs.is_empty());
        if let Some(entry) = measured.filter(|entry| entry.runs.len() >= MEASURED_RUNS) {
            return Some((entry.class(config), Source::Measured));
        }
        let declared = if listed(&self.repository_heavy) {
            Some(Source::Repository)
        } else if listed(&self.seed_heavy) {
            Some(Source::Seed)
        } else {
            None
        };
        let early = measured.map(|entry| entry.class(config));
        match (declared, early) {
            // Too few runs to clear a declared signature, but enough to
            // know it also fills the machine.
            (Some(_), Some(Class::Saturating)) => Some((Class::Saturating, Source::Measured)),
            (Some(source), _) => Some((Class::Heavy, source)),
            (None, Some(class)) => Some((class, Source::Measured)),
            (None, None) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Run;

    fn config() -> Config {
        Config::defaults(16)
    }

    /// An entry with `count` identical runs of `cores` cores for `wall` s.
    fn entry(signature: &str, count: usize, cores: f64, wall: f64) -> Entry {
        Entry {
            root: Some("/repo".to_string()),
            signature: signature.to_string(),
            runs: (0..count).map(|i| Run { t: i as f64, cpu: cores * wall, wall, memory: None }).collect(),
        }
    }

    fn rules() -> Rules {
        Rules::with_repository_text("heavy = [\"tools/full-sweep\"]\nlight = [\"cargo  test\", \"tools/quick\"]\n").unwrap()
    }

    #[test]
    fn seed_list_ships_the_four_obvious_signatures() {
        assert_eq!(Rules::seeds().seed_heavy, ["dotnet test", "cargo test", "godot --headless", "pytest -n"]);
    }

    #[test]
    fn seed_list_ships_build_signatures_without_making_them_heavy() {
        let builds = build_signatures();
        for expected in ["cargo build", "dotnet build", "msbuild", "./gradlew", "make", "cmake"] {
            assert!(builds.iter().any(|build| build == expected), "missing {expected}");
        }
        assert_eq!(Rules::seeds().classify("cargo build", None, &config()), None);
    }

    #[test]
    fn seed_marks_a_never_measured_signature_heavy() {
        let rules = Rules::seeds();
        assert_eq!(rules.classify("dotnet test", None, &config()), Some((Class::Heavy, Source::Seed)));
        assert_eq!(rules.classify("dotnet build", None, &config()), None);
        assert_eq!(Rules::none().classify("dotnet test", None, &config()), None);
    }

    #[test]
    fn seed_holds_until_three_measured_runs() {
        let rules = Rules::seeds();
        for count in 1..MEASURED_RUNS {
            let light = entry("dotnet test", count, 1.0, 5.0);
            assert_eq!(
                rules.classify("dotnet test", Some(&light), &config()),
                Some((Class::Heavy, Source::Seed)),
                "{count} run(s)"
            );
        }
        let light = entry("dotnet test", MEASURED_RUNS, 1.0, 5.0);
        assert_eq!(rules.classify("dotnet test", Some(&light), &config()), Some((Class::Light, Source::Measured)));
        let heavy = entry("dotnet test", MEASURED_RUNS, 8.0, 600.0);
        assert_eq!(rules.classify("dotnet test", Some(&heavy), &config()), Some((Class::Heavy, Source::Measured)));
    }

    #[test]
    fn seed_early_saturating_measurement_is_reported() {
        let full = entry("dotnet test", 1, 15.0, 600.0);
        assert_eq!(
            Rules::seeds().classify("dotnet test", Some(&full), &config()),
            Some((Class::Saturating, Source::Measured))
        );
    }

    #[test]
    fn seed_unlisted_signature_is_classed_by_its_measurements_from_the_first_run() {
        let heavy = entry("tools/burn", 1, 8.0, 600.0);
        assert_eq!(Rules::seeds().classify("tools/burn", Some(&heavy), &config()), Some((Class::Heavy, Source::Measured)));
        let light = entry("tools/burn", 1, 1.0, 2.0);
        assert_eq!(Rules::seeds().classify("tools/burn", Some(&light), &config()), Some((Class::Light, Source::Measured)));
    }

    #[test]
    fn seed_repository_light_overrides_everything() {
        let rules = rules();
        // Over the seed.
        assert_eq!(rules.classify("cargo test", None, &config()), Some((Class::Light, Source::Repository)));
        // Over heavy measurements, however many.
        let heavy = entry("cargo test", 8, 14.0, 600.0);
        assert_eq!(rules.classify("cargo test", Some(&heavy), &config()), Some((Class::Light, Source::Repository)));
        let heavy = entry("tools/quick", 8, 14.0, 600.0);
        assert_eq!(rules.classify("tools/quick", Some(&heavy), &config()), Some((Class::Light, Source::Repository)));
        // Over the same file's heavy list.
        let both = Rules::with_repository_text("heavy = [\"x\"]\nlight = [\"x\"]\n").unwrap();
        assert_eq!(both.classify("x", None, &config()), Some((Class::Light, Source::Repository)));
    }

    #[test]
    fn seed_repository_heavy_acts_like_a_seed() {
        let rules = rules();
        assert_eq!(rules.classify("tools/full-sweep", None, &config()), Some((Class::Heavy, Source::Repository)));
        let light = entry("tools/full-sweep", MEASURED_RUNS, 1.0, 5.0);
        assert_eq!(rules.classify("tools/full-sweep", Some(&light), &config()), Some((Class::Light, Source::Measured)));
        // Other seeds still apply beside the file.
        assert_eq!(rules.classify("dotnet test", None, &config()), Some((Class::Heavy, Source::Seed)));
    }

    #[test]
    fn seed_repository_file_parsing() {
        assert_eq!(Rules::with_repository_text("").unwrap(), Rules::seeds());
        assert!(Rules::with_repository_text("future_key = 1\n").is_ok());
        assert!(Rules::with_repository_text("light = \"cargo test\"\n").is_err());
        assert!(Rules::with_repository_text("light = [").is_err());
    }

    #[test]
    fn seed_repository_file_is_read_from_the_root() {
        let dir = std::env::temp_dir().join(format!("loadgate-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Rules::load_checked(Some(&dir)).unwrap(), Rules::seeds());
        std::fs::write(dir.join(REPOSITORY_FILE), "light = [\"dotnet test\"]\n").unwrap();
        let loaded = Rules::load(Some(&dir));
        std::fs::write(dir.join(REPOSITORY_FILE), "light = [\n").unwrap();
        let broken = Rules::load_checked(Some(&dir));
        let ignored = Rules::load(Some(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(loaded.repository_light, ["dotnet test"]);
        assert!(broken.unwrap_err().contains(".loadgate.toml"));
        assert_eq!(ignored, Rules::seeds(), "a broken file falls back to the seeds");
        assert_eq!(Rules::load(None), Rules::seeds());
    }
}
