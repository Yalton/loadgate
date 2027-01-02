//! The `[offload]` table.

use super::words;
use serde::Deserialize;

/// Set to `off` for the processes under a command that was looked at: what
/// they start is not looked at again.
pub const STAY_VARIABLE: &str = "LOADGATE_OFFLOAD";

/// Names the reason (`offload.reasons`) why a heavy command has to run here.
pub const HERE_VARIABLE: &str = "LOADGATE_HERE";

/// `[offload]`: heavy check commands belong on another host. See
/// docs/design.md section "Offload".
#[derive(Debug, Clone, PartialEq)]
pub struct Offload {
    /// Off unless the file says `mode = "record"`: write down what would be
    /// refused, and run everything here as before.
    pub record: bool,
    /// `mode = "refuse"`: refuse a heavy command here and name the one that
    /// runs it on another host.
    pub refuse: bool,
    /// What an agent is told to put in front of the command; the top-level
    /// `offload_command` when empty.
    pub command: String,
    /// Why a heavy command may run here all the same.
    pub reasons: Vec<Reason>,
    /// Until the day before this date a repository without `marker` may run
    /// its heavy commands here. None: always.
    pub marker_needed_from: Option<String>,
    /// How long a command that has to wait for a game to end does so before
    /// it is refused.
    pub game_wait_seconds: f64,
    /// A repository is set up for offloading when it has this file.
    pub marker: String,
    /// Check commands, as signatures. A word starting with `-` must be
    /// among the command's words: `cargo fmt --check`.
    pub commands: Vec<String>,
    /// Words that keep a command here. One starting with `-` matches a whole
    /// option, any other a part of a word (`gpu` matches `tests/gpu_blur`).
    pub never_words: Vec<String>,
    /// Untracked files that must not leave this machine, by file name; `*`
    /// matches any run of characters. A repository with one runs here.
    pub secret_files: Vec<String>,
    /// Variables that only say how to run on this machine: they are left
    /// out when a command is sent. Any other variable the command sets goes
    /// with it.
    pub local_variables: Vec<String>,
    /// Directories whose programs the other host has under the same name:
    /// a program called by its full path there is sent as its name.
    pub program_directories: Vec<String>,
    /// CPU seconds a command must be expected to take.
    pub min_cpu_seconds: f64,
    /// Commands taken for heavy whatever they cost before, as signatures: as
    /// a whole suite (`pytest`, not `pytest a.py`), or with any words when
    /// the entry ends in ` *` (`blender *`).
    pub heavy: Vec<String>,
    /// Programs that are looked at wherever an agent's command starts them
    /// by name, scripts included: links with these names to loadgate go in
    /// front of the command's PATH. Empty: none.
    pub stand_ins: Vec<String>,
}

/// One entry of `[[offload.reasons]]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reason {
    /// What an agent writes: `LOADGATE_HERE=name`.
    pub name: String,
    /// The reason in words: "it needs the graphics card or a display".
    pub text: String,
    /// The last day it holds, as 2027-01-31. None: no end.
    pub until: Option<String>,
    /// A command with this reason does not start while a game runs.
    #[serde(default)]
    pub waits_for_game: bool,
    /// It also stands for what loadgate finds itself: a path outside the
    /// working tree, a file git ignores, an option that writes files here.
    #[serde(default)]
    pub for_files: bool,
    /// Commands that have this reason without naming it, as signatures, and
    /// words that give it to a check command (as in `never_words`).
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub words: Vec<String>,
}

impl Reason {
    /// Whether it holds on `day` (2027-01-31).
    pub fn holds(&self, day: &str) -> bool {
        self.until.as_deref().is_none_or(|until| day <= until)
    }
}

const OFFLOAD_COMMANDS: &[&str] = &[
    "cargo test",
    "cargo nextest run",
    "cargo clippy",
    "cargo fmt --check",
    "dotnet test",
    "dotnet format --verify-no-changes",
    "pytest",
    "unittest",
    "ruff check",
    "ruff format --check",
    "mypy",
    "pyright",
    "go test",
    "go vet",
    "golangci-lint run",
    "npm test",
    "npm run lint",
    "eslint",
    "tsc --noEmit",
    "prettier --check",
];

/// Options that write files somebody wants here, change the sources, or
/// choose tests that need this machine.
const OFFLOAD_NEVER_WORDS: &[&str] = &[
    "--fix",
    "--write",
    "--bless",
    "--snapshot-update",
    "--no-run",
    "--ignored",
    "--include-ignored",
    "--junitxml",
    "--junit-xml",
    "--basetemp",
    "--results-directory",
    "--logger",
    "--output",
    "--out",
    "--pdb",
    "--watch",
];

const OFFLOAD_SECRET_FILES: &[&str] = &[
    ".env", ".env.*", "*.env", "*.pem", "*.key", "*.p12", "*.pfx", "*.keystore", "*.jks", "id_rsa*", "id_ed25519*",
    "id_ecdsa*", ".netrc", ".npmrc", ".pypirc", "*credential*", "*secret*", "*token*", "*password*", "*.kdbx",
];

const OFFLOAD_LOCAL_VARIABLES: &[&str] =
    &["PATH", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS", "CARGO_INCREMENTAL", "RUST_TEST_THREADS", "MAKEFLAGS"];

const OFFLOAD_PROGRAM_DIRECTORIES: &[&str] = &["/bin", "/usr/bin", "/usr/local/bin", "~/.cargo/bin"];

impl Default for Offload {
    fn default() -> Offload {
        Offload {
            record: false,
            refuse: false,
            command: String::new(),
            reasons: Vec::new(),
            marker_needed_from: None,
            game_wait_seconds: 600.0,
            marker: String::new(),
            commands: words(OFFLOAD_COMMANDS),
            never_words: words(OFFLOAD_NEVER_WORDS),
            secret_files: words(OFFLOAD_SECRET_FILES),
            local_variables: words(OFFLOAD_LOCAL_VARIABLES),
            program_directories: words(OFFLOAD_PROGRAM_DIRECTORIES),
            min_cpu_seconds: 120.0,
            heavy: Vec::new(),
            stand_ins: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOffload {
    mode: Option<String>,
    command: Option<String>,
    reasons: Option<Vec<Reason>>,
    marker_needed_from: Option<String>,
    game_wait_seconds: Option<f64>,
    marker: Option<String>,
    commands: Option<Vec<String>>,
    never_words: Option<Vec<String>>,
    secret_files: Option<Vec<String>>,
    local_variables: Option<Vec<String>>,
    program_directories: Option<Vec<String>>,
    min_cpu_seconds: Option<f64>,
    heavy: Option<Vec<String>>,
    stand_ins: Option<Vec<String>>,
}

impl RawOffload {
    pub fn resolve(self) -> Result<Offload, String> {
        let defaults = Offload::default();
        let (record, refuse) = match self.mode.as_deref() {
            None | Some("off") => (false, false),
            Some("record") => (true, false),
            Some("refuse") => (true, true),
            Some(other) => {
                return Err(format!("offload.mode must be \"off\", \"record\" or \"refuse\", not \"{other}\""))
            }
        };
        let marker = self.marker.unwrap_or_default();
        if record && marker.trim().is_empty() {
            return Err("offload.mode needs offload.marker".to_string());
        }
        let reasons = self.reasons.unwrap_or_default();
        if let Some(reason) = reasons.iter().find(|reason| !is_reason_name(&reason.name)) {
            return Err(format!("a name in offload.reasons is letters, digits, - and _, not \"{}\"", reason.name));
        }
        let dates = reasons.iter().filter_map(|reason| reason.until.as_ref()).chain(&self.marker_needed_from);
        if let Some(date) = dates.into_iter().find(|date| !is_date(date)) {
            return Err(format!("a date in [offload] is written as 2027-01-31, not \"{date}\""));
        }
        let within = |name: &str, value: Option<f64>, default: f64, least: f64, most: f64| {
            let value = value.unwrap_or(default);
            if (least..=most).contains(&value) {
                Ok(value)
            } else {
                Err(format!("offload.{name} must be {least} to {most}, not {value}"))
            }
        };
        let stand_ins = self.stand_ins.unwrap_or_default();
        if let Some(name) = stand_ins.iter().find(|name| !is_stand_in_name(name)) {
            return Err(format!("offload.stand_ins holds program names, not \"{name}\""));
        }
        Ok(Offload {
            record,
            refuse,
            command: self.command.unwrap_or_default(),
            reasons,
            marker_needed_from: self.marker_needed_from,
            game_wait_seconds: within("game_wait_seconds", self.game_wait_seconds, defaults.game_wait_seconds, 0.0, 86400.0)?,
            marker,
            commands: self.commands.unwrap_or(defaults.commands),
            never_words: self.never_words.unwrap_or(defaults.never_words),
            secret_files: self.secret_files.unwrap_or(defaults.secret_files),
            local_variables: self.local_variables.unwrap_or(defaults.local_variables),
            program_directories: self.program_directories.unwrap_or(defaults.program_directories),
            min_cpu_seconds: within("min_cpu_seconds", self.min_cpu_seconds, defaults.min_cpu_seconds, 0.0, 86400.0)?,
            heavy: self.heavy.unwrap_or_default(),
            stand_ins,
        })
    }
}

fn is_reason_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

/// 2027-01-31: days in this form compare as text.
fn is_date(text: &str) -> bool {
    text.len() == 10 && text.bytes().enumerate().all(|(at, byte)| if at == 4 || at == 7 { byte == b'-' } else { byte.is_ascii_digit() })
}

/// A plain file name that is not one of loadgate's own.
fn is_stand_in_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("loadgate")
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    #[test]
    fn config_offload_is_off_until_it_says_record_or_refuse() {
        let offload = |text: &str| Config::from_toml(text, 16).map(|config| config.offload);
        assert!(!offload("").unwrap().record);
        assert!(!offload("[offload]\nmarker = \"pool.toml\"\n").unwrap().record);
        assert!(offload("[offload]\nmode = \"record\"\n").is_err(), "no marker");
        let on = offload("[offload]\nmode = \"record\"\nmarker = \"a\"\n").unwrap();
        assert!(on.record && !on.refuse && on.commands.iter().any(|command| command == "cargo test"));
        assert!(offload("[offload]\nmode = \"refuse\"\nmarker = \"a\"\n").unwrap().refuse);
        assert!(offload("[offload]\nunknown = 1\n").is_err());
        assert!(offload("[offload]\nstand_ins = [\"../cargo\"]\n").is_err());
        assert!(offload("[offload]\nmarker_needed_from = \"31.1.2027\"\n").is_err());
    }

    #[test]
    fn config_offload_reasons_hold_until_their_last_day() {
        let reason = |rest: &str| {
            let text = format!("[[offload.reasons]]\nname = \"display\"\ntext = \"a screen\"\n{rest}\n");
            Config::from_toml(&text, 16).map(|mut config| config.offload.reasons.remove(0))
        };
        assert!(reason("").unwrap().holds("2999-01-01"));
        let dated = reason("until = \"2027-01-31\"").unwrap();
        assert!(dated.holds("2027-01-31") && !dated.holds("2027-02-01"));
        assert!(reason("until = \"soon\"").is_err());
        assert!(reason("end = 1").is_err());
    }
}
