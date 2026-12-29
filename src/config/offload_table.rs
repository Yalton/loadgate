//! The `[offload]` table.

use super::words;
use serde::Deserialize;

/// `[offload]`: which check commands a free host could run instead of this
/// machine. See docs/design.md section "Offload".
#[derive(Debug, Clone, PartialEq)]
pub struct Offload {
    /// Off unless the file says `mode = "record"`: write down what would be
    /// sent, and run everything here as before.
    pub record: bool,
    /// `mode = "send"`: also send the commands of `projects`.
    pub send: bool,
    /// Repositories whose commands are sent, by the name of their main
    /// directory; `*` matches any run of characters.
    pub projects: Vec<String>,
    /// Runs the words after it on another host, with a copy of the working
    /// tree: a program and its arguments. `{host}` becomes the free host.
    pub command: String,
    /// Exit statuses that, together with a line of error output starting
    /// with `failure_prefix`, mean the pool failed and not the command.
    pub failure_codes: Vec<i32>,
    pub failure_prefix: String,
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
    /// Exits 0 and prints the host as its last word when one is free. Runs
    /// in the command's directory.
    pub free_command: String,
    /// Must exit 0 as well, when given.
    pub extra_command: Option<String>,
    /// How long an answer of `extra_command` is used again.
    pub extra_cache_seconds: f64,
    /// Longest either command may take.
    pub command_seconds: f64,
}

const OFFLOAD_COMMANDS: &[&str] = &[
    "cargo test",
    "cargo nextest run",
    "cargo clippy",
    "cargo fmt --check",
    "dotnet test",
    "dotnet format --verify-no-changes",
    "pytest",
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
    "gpu",
    "cuda",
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
            send: false,
            projects: Vec::new(),
            command: String::new(),
            failure_codes: vec![69, 70, 75],
            failure_prefix: String::new(),
            marker: String::new(),
            commands: words(OFFLOAD_COMMANDS),
            never_words: words(OFFLOAD_NEVER_WORDS),
            secret_files: words(OFFLOAD_SECRET_FILES),
            local_variables: words(OFFLOAD_LOCAL_VARIABLES),
            program_directories: words(OFFLOAD_PROGRAM_DIRECTORIES),
            min_cpu_seconds: 120.0,
            free_command: String::new(),
            extra_command: None,
            extra_cache_seconds: 10.0,
            command_seconds: 10.0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOffload {
    mode: Option<String>,
    projects: Option<Vec<String>>,
    command: Option<String>,
    failure_codes: Option<Vec<i32>>,
    failure_prefix: Option<String>,
    marker: Option<String>,
    commands: Option<Vec<String>>,
    never_words: Option<Vec<String>>,
    secret_files: Option<Vec<String>>,
    local_variables: Option<Vec<String>>,
    program_directories: Option<Vec<String>>,
    min_cpu_seconds: Option<f64>,
    free_command: Option<String>,
    extra_command: Option<String>,
    extra_cache_seconds: Option<f64>,
    command_seconds: Option<f64>,
}

impl RawOffload {
    pub fn resolve(self) -> Result<Offload, String> {
        let defaults = Offload::default();
        let (record, send) = match self.mode.as_deref() {
            None | Some("off") => (false, false),
            Some("record") => (true, false),
            Some("send") => (true, true),
            Some(other) => {
                return Err(format!("offload.mode must be \"off\", \"record\" or \"send\", not \"{other}\""))
            }
        };
        let command = self.command.unwrap_or_default();
        if send && command.trim().is_empty() {
            return Err("offload.mode \"send\" needs offload.command".to_string());
        }
        let marker = self.marker.unwrap_or_default();
        let free_command = self.free_command.unwrap_or_default();
        if record && (marker.trim().is_empty() || free_command.trim().is_empty()) {
            return Err("offload.mode needs offload.marker and offload.free_command".to_string());
        }
        let within = |name: &str, value: Option<f64>, default: f64, least: f64, most: f64| {
            let value = value.unwrap_or(default);
            if (least..=most).contains(&value) {
                Ok(value)
            } else {
                Err(format!("offload.{name} must be {least} to {most}, not {value}"))
            }
        };
        Ok(Offload {
            record,
            send,
            projects: self.projects.unwrap_or_default(),
            command,
            failure_codes: self.failure_codes.unwrap_or(defaults.failure_codes),
            failure_prefix: self.failure_prefix.unwrap_or_default(),
            marker,
            commands: self.commands.unwrap_or(defaults.commands),
            never_words: self.never_words.unwrap_or(defaults.never_words),
            secret_files: self.secret_files.unwrap_or(defaults.secret_files),
            local_variables: self.local_variables.unwrap_or(defaults.local_variables),
            program_directories: self.program_directories.unwrap_or(defaults.program_directories),
            min_cpu_seconds: within("min_cpu_seconds", self.min_cpu_seconds, defaults.min_cpu_seconds, 0.0, 86400.0)?,
            free_command,
            extra_command: self.extra_command.filter(|command| !command.trim().is_empty()),
            extra_cache_seconds: within(
                "extra_cache_seconds",
                self.extra_cache_seconds,
                defaults.extra_cache_seconds,
                0.0,
                3600.0,
            )?,
            command_seconds: within("command_seconds", self.command_seconds, defaults.command_seconds, 0.1, 60.0)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    #[test]
    fn config_offload_is_off_until_it_says_record_with_its_commands() {
        let offload = |text: &str| Config::from_toml(text, 16).map(|config| config.offload);
        assert!(!offload("").unwrap().record);
        assert!(!offload("[offload]\nmarker = \"pool.toml\"\n").unwrap().record);
        assert!(offload("[offload]\nmode = \"record\"\n").is_err());
        assert!(offload("[offload]\nmode = \"send\"\nmarker = \"a\"\nfree_command = \"b\"\n").is_err(), "no command");
        let on = offload("[offload]\nmode = \"record\"\nmarker = \"a\"\nfree_command = \"b\"\n").unwrap();
        assert!(on.record && on.commands.iter().any(|command| command == "cargo test"));
        assert!(offload("[offload]\ncommand_seconds = 0\n").is_err());
        assert!(offload("[offload]\nunknown = 1\n").is_err());
    }
}
