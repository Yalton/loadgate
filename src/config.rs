//! Configuration: `~/.config/loadgate/config.toml`, see docs/design.md
//! section "Configuration". A missing file means defaults.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// 1-minute load average; heavy commands are denied at or above this.
    pub load_threshold: f64,
    /// 90th-percentile CPU seconds at which a signature can be heavy.
    pub heavy_cpu_seconds: f64,
    /// Average cores at which a signature can be heavy.
    pub heavy_cores: f64,
    /// Average cores at which a signature is saturating (advisory only).
    pub saturate_cores: f64,
    /// Prefix the deny message tells the agent to rerun with, e.g.
    /// `vapula run --`. None: only `loadgate capped` is suggested.
    pub offload_command: Option<String>,
    /// Default core quota for `loadgate capped`.
    pub capped_cores: u32,
    /// The `[agent_slices]` table: what `loadgate slices` applies.
    pub agent_slices: AgentSlices,
    /// The `[builds]` table: the memory limit for build commands.
    pub builds: Builds,
    /// The `[offload]` table: check commands that could run on a free host.
    pub offload: Offload,
}

/// `[offload]`: which check commands a free host could run instead of this
/// machine. See docs/design.md section "Offload".
#[derive(Debug, Clone, PartialEq)]
pub struct Offload {
    /// Off unless the file says `mode = "record"`: write down what would be
    /// sent, and run everything here as before.
    pub record: bool,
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
struct RawOffload {
    mode: Option<String>,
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
    fn resolve(self) -> Result<Offload, String> {
        let defaults = Offload::default();
        let record = match self.mode.as_deref() {
            None | Some("off") => false,
            Some("record") => true,
            Some(other) => return Err(format!("offload.mode must be \"off\" or \"record\", not \"{other}\"")),
        };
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

/// One systemd slice that every build command started through the meter
/// runs in, with a memory limit for all of them together, and the check
/// made before a build starts. See docs/design.md section "Builds slice".
/// Sizes are in GB as systemd counts them (1 GB = 1024^3 bytes).
#[derive(Debug, Clone, PartialEq)]
pub struct Builds {
    /// Slice unit name, directly under the user manager.
    pub slice: String,
    /// Hard limit for all builds together (MemoryMax). None: the feature is
    /// off, builds run where they are started and nothing is checked.
    pub memory_max_gb: Option<f64>,
    /// Swap the builds may use together (MemorySwapMax). None: no limit.
    pub swap_max_gb: Option<f64>,
    /// A build starts at once with at least this much memory available.
    pub start_free_gb: f64,
    /// A build is refused, after waiting, with less than this available.
    pub refuse_free_gb: f64,
    /// Memory pressure (`some avg10` of /proc/pressure/memory, percent) above
    /// which a build waits even with enough memory available.
    pub pressure_limit: f64,
    /// Longest a build waits for memory before it starts or is refused.
    pub wait_seconds: f64,
    /// How often memory is checked while a build waits.
    pub check_seconds: f64,
    /// Build signatures besides the compiled-in list in seeds.toml.
    pub signatures: Vec<String>,
    /// The slice watcher moves build processes it finds running in an agent
    /// slice, outside the builds slice, into it.
    pub move_running: bool,
    /// Build processes the watcher moves, with everything under them: a
    /// program name (`cargo`), or a name and one argument that must appear
    /// (`dotnet build`, `java org.gradle.launcher.daemon.bootstrap.GradleDaemon`);
    /// an argument matches whole or as the last part of a path.
    pub processes: Vec<String>,
    /// Programs the watcher never moves, nor anything under them: language
    /// servers, editors, game engines, launchers and terminals.
    pub never_move: Vec<String>,
    /// How often the watcher looks for build processes to move.
    pub move_every_seconds: f64,
}

/// Build processes moved by default, see `Builds::processes`.
pub const DEFAULT_PROCESSES: &[&str] = &[
    "cargo",
    "rustc",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ld",
    "ld.bfd",
    "ld.gold",
    "ld.lld",
    "ld.mold",
    "lld",
    "mold",
    "dotnet build",
    "dotnet test",
    "dotnet publish",
    "dotnet msbuild",
    "dotnet MSBuild.dll",
    "dotnet VBCSCompiler.dll",
    "dotnet csc.dll",
    "VBCSCompiler",
    "msbuild",
    "java org.gradle.launcher.daemon.bootstrap.GradleDaemon",
    "java org.gradle.wrapper.GradleWrapperMain",
    "java org.jetbrains.kotlin.daemon.KotlinCompileDaemon",
    "gradle",
    "mvn",
    "make",
    "ninja",
    "cmake",
];

/// Programs never moved by default, see `Builds::never_move`.
pub const DEFAULT_NEVER_MOVE: &[&str] = &[
    "rust-analyzer",
    "OmniSharp",
    "omnisharp",
    "csharp-ls",
    "Microsoft.CodeAnalysis.LanguageServer",
    "clangd",
    "code",
    "codium",
    "zed",
    "godot",
    "Godot",
    "steam",
    "gnome-terminal-server",
    "ptyxis",
    "ptyxis-agent",
    "kitty",
    "alacritty",
    "wezterm-gui",
    "konsole",
    "foot",
];

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| word.to_string()).collect()
}

impl Builds {
    pub fn enabled(&self) -> bool {
        self.memory_max_gb.is_some()
    }
}

impl Default for Builds {
    fn default() -> Builds {
        Builds {
            slice: "builds.slice".to_string(),
            memory_max_gb: None,
            swap_max_gb: None,
            start_free_gb: 16.0,
            refuse_free_gb: 8.0,
            pressure_limit: 10.0,
            wait_seconds: 60.0,
            check_seconds: 5.0,
            signatures: Vec::new(),
            move_running: true,
            processes: words(DEFAULT_PROCESSES),
            never_move: words(DEFAULT_NEVER_MOVE),
            move_every_seconds: 0.5,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBuilds {
    slice: Option<String>,
    memory_max_gb: Option<f64>,
    /// No longer used: builds are not slowed down before the hard limit,
    /// because a build that crawls for hours is worse than one stopped with
    /// a message. Accepted and ignored, so an older configuration still loads.
    #[allow(dead_code)]
    memory_high_gb: Option<toml::Value>,
    swap_max_gb: Option<f64>,
    start_free_gb: Option<f64>,
    refuse_free_gb: Option<f64>,
    pressure_limit: Option<f64>,
    wait_seconds: Option<f64>,
    check_seconds: Option<f64>,
    signatures: Option<Vec<String>>,
    move_running: Option<bool>,
    processes: Option<Vec<String>>,
    never_move: Option<Vec<String>>,
    move_every_seconds: Option<f64>,
}

impl RawBuilds {
    fn resolve(self) -> Result<Builds, String> {
        let defaults = Builds::default();
        let at_least = |name: &str, value: f64, least: f64| {
            if value.is_finite() && value >= least {
                Ok(value)
            } else {
                Err(format!("builds.{name} must be a number of at least {least}, not {value}"))
            }
        };
        let size = |name: &str, value: Option<f64>| value.map(|value| at_least(name, value, 0.0)).transpose();
        let memory_max_gb = size("memory_max_gb", self.memory_max_gb)?;
        let swap_max_gb = size("swap_max_gb", self.swap_max_gb)?;
        if memory_max_gb == Some(0.0) {
            return Err("builds.memory_max_gb must be above 0; leave it out to switch the builds slice off".to_string());
        }
        let start_free_gb = at_least("start_free_gb", self.start_free_gb.unwrap_or(defaults.start_free_gb), 0.0)?;
        let refuse_free_gb = at_least("refuse_free_gb", self.refuse_free_gb.unwrap_or(defaults.refuse_free_gb), 0.0)?;
        if refuse_free_gb > start_free_gb {
            return Err(format!(
                "builds.refuse_free_gb ({refuse_free_gb}) must not be above builds.start_free_gb ({start_free_gb})"
            ));
        }
        let slice = self.slice.unwrap_or(defaults.slice);
        let stem = slice.strip_suffix(".slice").unwrap_or("");
        if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!(
                "builds.slice must be letters, digits and underscores ending in .slice, not '{slice}'"
            ));
        }
        Ok(Builds {
            slice,
            memory_max_gb,
            swap_max_gb,
            start_free_gb,
            refuse_free_gb,
            pressure_limit: at_least("pressure_limit", self.pressure_limit.unwrap_or(defaults.pressure_limit), 0.0)?,
            wait_seconds: at_least("wait_seconds", self.wait_seconds.unwrap_or(defaults.wait_seconds), 0.0)?,
            check_seconds: at_least("check_seconds", self.check_seconds.unwrap_or(defaults.check_seconds), 0.1)?,
            signatures: self.signatures.unwrap_or_default(),
            move_running: self.move_running.unwrap_or(defaults.move_running),
            processes: self.processes.unwrap_or(defaults.processes),
            never_move: self.never_move.unwrap_or(defaults.never_move),
            move_every_seconds: at_least(
                "move_every_seconds",
                self.move_every_seconds.unwrap_or(defaults.move_every_seconds),
                0.1,
            )?,
        })
    }
}

/// Systemd user slices that hold agent sessions, whatever started them, and
/// the CPU settings `loadgate slices` keeps on them. See docs/design.md
/// section "Agent slices".
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSlices {
    /// Slice unit names; `*` matches any run of characters, `?` one.
    pub patterns: Vec<String>,
    /// CPUWeight for every matching slice (desktop applications have 100).
    pub cpu_weight: u32,
    /// One limit in cores for all matching slices together. None: no limit.
    pub max_cores: Option<f64>,
    /// Cores each matching slice keeps under the shared limit, so no agent
    /// session stalls; lowered when the slices cannot all have it.
    pub min_cores: f64,
    /// Per-slice ceilings inside the shared limit, keyed by pattern.
    pub slice_max_cores: BTreeMap<String, f64>,
    /// Most cores one `loadgate reserve` may take. None: two thirds of
    /// `max_cores`.
    pub reserve_max_cores: Option<f64>,
    /// Longest a reservation may last, in minutes; the command then keeps
    /// running at a normal share.
    pub reserve_max_minutes: f64,
    /// Reserved runs get the slice `<prefix>_<pid>.slice`, which the watcher
    /// knows whatever the patterns say. Underscores only: a dash would nest
    /// the slice under another one.
    pub reserve_slice_prefix: String,
    /// The builds slice when `[builds]` is on: the watcher keeps it like an
    /// agent slice, so builds stay inside the weight and the shared limit.
    /// Set from the `[builds]` table, not a key of `[agent_slices]`.
    pub builds_slice: Option<String>,
    /// A higher shared limit while nobody is at the desktop. None: off.
    pub away: Option<Away>,
}

/// `[agent_slices.away]`: the shared limit while nobody is at the desktop,
/// and the commands that tell. See docs/design.md section "Away from the
/// desktop".
#[derive(Debug, Clone, PartialEq)]
pub struct Away {
    /// The shared limit in cores while nobody is there.
    pub max_cores: f64,
    /// Minutes without keyboard or mouse before that.
    pub idle_minutes: f64,
    /// Prints the milliseconds since the last keyboard or mouse input as
    /// the last word of its output.
    pub idle_command: String,
    /// Each exits 0 when something shows somebody is there all the same (a
    /// film, a game, a call), 1 when not; anything else counts as 0.
    pub in_use_commands: Vec<String>,
    /// How often input is looked for while the higher limit is in force.
    pub check_seconds: f64,
    /// Longest one of the commands may take.
    pub command_seconds: f64,
}

impl AgentSlices {
    /// The most cores one reservation may take; None without a shared limit.
    pub fn reserve_ceiling(&self) -> Option<f64> {
        let limit = self.max_cores?;
        Some(self.reserve_max_cores.unwrap_or(limit * 2.0 / 3.0).min(limit))
    }
}

impl Default for AgentSlices {
    fn default() -> AgentSlices {
        AgentSlices {
            patterns: Vec::new(),
            cpu_weight: 20,
            max_cores: None,
            min_cores: 1.0,
            slice_max_cores: BTreeMap::new(),
            reserve_max_cores: None,
            reserve_max_minutes: 15.0,
            reserve_slice_prefix: "loadgate_reserve".to_string(),
            builds_slice: None,
            away: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAway {
    max_cores: f64,
    idle_command: String,
    idle_minutes: Option<f64>,
    in_use_commands: Option<Vec<String>>,
    check_seconds: Option<f64>,
    command_seconds: Option<f64>,
}

impl RawAway {
    fn resolve(self, normal: Option<f64>) -> Result<Away, String> {
        let Some(normal) = normal else {
            return Err("agent_slices.away needs agent_slices.max_cores, the limit it raises".to_string());
        };
        if !self.max_cores.is_finite() || self.max_cores < normal {
            return Err(format!(
                "agent_slices.away.max_cores must be at least agent_slices.max_cores ({normal}), not {}",
                self.max_cores
            ));
        }
        let within = |name: &str, value: f64, least: f64, most: f64| {
            if (least..=most).contains(&value) {
                Ok(value)
            } else {
                Err(format!("agent_slices.away.{name} must be {least} to {most}, not {value}"))
            }
        };
        let in_use_commands = self.in_use_commands.unwrap_or_default();
        if self.idle_command.trim().is_empty() || in_use_commands.iter().any(|command| command.trim().is_empty()) {
            return Err("agent_slices.away has an empty command".to_string());
        }
        Ok(Away {
            max_cores: self.max_cores,
            idle_minutes: within("idle_minutes", self.idle_minutes.unwrap_or(10.0), 0.05, 1440.0)?,
            idle_command: self.idle_command,
            in_use_commands,
            check_seconds: within("check_seconds", self.check_seconds.unwrap_or(1.0), 0.2, 60.0)?,
            command_seconds: within("command_seconds", self.command_seconds.unwrap_or(2.0), 0.1, 30.0)?,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgentSlices {
    patterns: Option<Vec<String>>,
    cpu_weight: Option<u32>,
    max_cores: Option<f64>,
    min_cores: Option<f64>,
    slice_max_cores: Option<BTreeMap<String, f64>>,
    reserve_max_cores: Option<f64>,
    reserve_max_minutes: Option<f64>,
    reserve_slice_prefix: Option<String>,
    away: Option<RawAway>,
}

impl RawAgentSlices {
    fn resolve(self) -> Result<AgentSlices, String> {
        let defaults = AgentSlices::default();
        let cpu_weight = self.cpu_weight.unwrap_or(defaults.cpu_weight);
        if !(1..=10000).contains(&cpu_weight) {
            return Err(format!("agent_slices.cpu_weight must be 1 to 10000, not {cpu_weight}"));
        }
        let positive = |name: &str, value: f64| {
            if value.is_finite() && value > 0.0 {
                Ok(value)
            } else {
                Err(format!("{name} must be a number of cores above 0, not {value}"))
            }
        };
        let max_cores = self.max_cores.map(|value| positive("agent_slices.max_cores", value)).transpose()?;
        let min_cores = positive("agent_slices.min_cores", self.min_cores.unwrap_or(defaults.min_cores))?;
        let slice_max_cores = self.slice_max_cores.unwrap_or_default();
        for (pattern, cores) in &slice_max_cores {
            positive(&format!("agent_slices.slice_max_cores.\"{pattern}\""), *cores)?;
        }
        let reserve_max_cores = self
            .reserve_max_cores
            .map(|value| positive("agent_slices.reserve_max_cores", value))
            .transpose()?;
        let reserve_max_minutes = positive(
            "agent_slices.reserve_max_minutes",
            self.reserve_max_minutes.unwrap_or(defaults.reserve_max_minutes),
        )?;
        let reserve_slice_prefix = self.reserve_slice_prefix.unwrap_or(defaults.reserve_slice_prefix);
        if reserve_slice_prefix.is_empty()
            || !reserve_slice_prefix.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "agent_slices.reserve_slice_prefix must be letters, digits and underscores, not '{reserve_slice_prefix}'"
            ));
        }
        Ok(AgentSlices {
            patterns: self.patterns.unwrap_or_default(),
            cpu_weight,
            max_cores,
            min_cores,
            slice_max_cores,
            reserve_max_cores,
            reserve_max_minutes,
            reserve_slice_prefix,
            builds_slice: None,
            away: self.away.map(|away| away.resolve(max_cores)).transpose()?,
        })
    }
}

/// The file as written; every key is optional.
#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    load_threshold: Option<f64>,
    heavy_cpu_seconds: Option<f64>,
    heavy_cores: Option<f64>,
    saturate_cores: Option<f64>,
    offload_command: Option<String>,
    capped_cores: Option<u32>,
    agent_slices: Option<RawAgentSlices>,
    builds: Option<RawBuilds>,
    offload: Option<RawOffload>,
}

#[derive(Debug)]
pub enum ConfigError {
    Read(PathBuf, std::io::Error),
    Parse(PathBuf, String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Read(path, err) => write!(f, "cannot read {}: {}", path.display(), err),
            ConfigError::Parse(path, err) => write!(f, "cannot parse {}: {}", path.display(), err),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Defaults for a machine with `cores` logical cores.
    pub fn defaults(cores: usize) -> Config {
        Config {
            load_threshold: 24.0,
            heavy_cpu_seconds: 120.0,
            heavy_cores: 3.0,
            saturate_cores: 0.75 * cores as f64,
            offload_command: None,
            capped_cores: 4,
            agent_slices: AgentSlices::default(),
            builds: Builds::default(),
            offload: Offload::default(),
        }
    }

    /// Parse the text of a config file; keys left out keep their defaults.
    pub fn from_toml(text: &str, cores: usize) -> Result<Config, String> {
        let raw: RawConfig = toml::from_str(text).map_err(|err| err.to_string())?;
        let defaults = Config::defaults(cores);
        let builds = raw.builds.unwrap_or_default().resolve()?;
        let mut agent_slices = raw.agent_slices.unwrap_or_default().resolve()?;
        // The builds slice gets a memory limit and takes moved builds; an
        // agent slice under it would put the agents under that limit.
        if let Some(pattern) = agent_slices
            .patterns
            .iter()
            .find(|pattern| builds.enabled() && crate::slices::matches(pattern, &builds.slice))
        {
            return Err(format!(
                "builds.slice '{}' matches the agent slice pattern '{pattern}'; give the builds a slice of their own",
                builds.slice
            ));
        }
        agent_slices.builds_slice = builds.enabled().then(|| builds.slice.clone());
        Ok(Config {
            load_threshold: raw.load_threshold.unwrap_or(defaults.load_threshold),
            heavy_cpu_seconds: raw.heavy_cpu_seconds.unwrap_or(defaults.heavy_cpu_seconds),
            heavy_cores: raw.heavy_cores.unwrap_or(defaults.heavy_cores),
            saturate_cores: raw.saturate_cores.unwrap_or(defaults.saturate_cores),
            offload_command: raw
                .offload_command
                .map(|command| command.trim().to_string())
                .filter(|command| !command.is_empty()),
            capped_cores: raw.capped_cores.unwrap_or(defaults.capped_cores),
            agent_slices,
            builds,
            offload: raw.offload.unwrap_or_default().resolve()?,
        })
    }

    /// Load from `path`. A missing file gives the defaults.
    pub fn load_from(path: &Path, cores: usize) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::from_toml(&text, cores)
                .map_err(|err| ConfigError::Parse(path.to_path_buf(), err)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Config::defaults(cores)),
            Err(err) => Err(ConfigError::Read(path.to_path_buf(), err)),
        }
    }

    /// Load from the default location for this user and machine.
    pub fn load() -> Result<Config, ConfigError> {
        let cores = machine_cores();
        match default_path() {
            Some(path) => Config::load_from(&path, cores),
            None => Ok(Config::defaults(cores)),
        }
    }
}

/// `$LOADGATE_CONFIG`, else `$XDG_CONFIG_HOME/loadgate/config.toml`, else
/// `~/.config/loadgate/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LOADGATE_CONFIG").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    config_path(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn config_path(xdg_config_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = match xdg_config_home {
        Some(dir) if dir.is_absolute() => dir,
        _ => home?.join(".config"),
    };
    Some(base.join("loadgate").join("config.toml"))
}

/// Logical cores of this machine; 1 if it cannot be determined.
pub fn machine_cores() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let config = Config::defaults(16);
        assert_eq!(config.load_threshold, 24.0);
        assert_eq!(config.heavy_cpu_seconds, 120.0);
        assert_eq!(config.heavy_cores, 3.0);
        assert_eq!(config.saturate_cores, 12.0);
        assert_eq!(config.offload_command, None);
        assert_eq!(config.capped_cores, 4);
    }

    #[test]
    fn saturate_cores_scales_with_the_machine() {
        assert_eq!(Config::defaults(8).saturate_cores, 6.0);
    }

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(Config::from_toml("", 16).unwrap(), Config::defaults(16));
    }

    #[test]
    fn spec_example_parses() {
        let text = r#"
load_threshold     = 24          # 1-minute load average
heavy_cpu_seconds  = 120
heavy_cores        = 3
saturate_cores     = 12
offload_command    = "vapula run --"
capped_cores       = 4
"#;
        let config = Config::from_toml(text, 4).unwrap();
        assert_eq!(config.saturate_cores, 12.0);
        assert_eq!(config.offload_command.as_deref(), Some("vapula run --"));
    }

    #[test]
    fn partial_file_overrides_only_its_keys() {
        let config = Config::from_toml("load_threshold = 30.5\ncapped_cores = 2\n", 16).unwrap();
        assert_eq!(config.load_threshold, 30.5);
        assert_eq!(config.capped_cores, 2);
        assert_eq!(config.heavy_cpu_seconds, 120.0);
        assert_eq!(config.saturate_cores, 12.0);
    }

    #[test]
    fn blank_offload_command_means_none() {
        let config = Config::from_toml("offload_command = \"  \"\n", 16).unwrap();
        assert_eq!(config.offload_command, None);
    }

    #[test]
    fn unknown_keys_are_ignored() {
        assert!(Config::from_toml("future_key = 1\n", 16).is_ok());
    }

    #[test]
    fn wrong_type_is_an_error() {
        assert!(Config::from_toml("load_threshold = \"high\"\n", 16).is_err());
    }

    #[test]
    fn missing_file_gives_defaults() {
        let path = Path::new("/nonexistent/loadgate/config.toml");
        assert_eq!(Config::load_from(path, 16).unwrap(), Config::defaults(16));
    }

    #[test]
    fn agent_slices_default_to_no_patterns_and_no_limit() {
        let slices = Config::defaults(16).agent_slices;
        assert!(slices.patterns.is_empty());
        assert_eq!(slices.cpu_weight, 20);
        assert_eq!(slices.max_cores, None);
        assert_eq!(slices.min_cores, 1.0);
    }

    #[test]
    fn agent_slices_table_parses() {
        let text = r#"
[agent_slices]
patterns = ["agents.slice", "ide_daemon_*.slice"]
cpu_weight = 25
max_cores = 12
min_cores = 0.5

[agent_slices.slice_max_cores]
"agents.slice" = 8
"#;
        let slices = Config::from_toml(text, 16).unwrap().agent_slices;
        assert_eq!(slices.patterns, ["agents.slice", "ide_daemon_*.slice"]);
        assert_eq!(slices.cpu_weight, 25);
        assert_eq!(slices.max_cores, Some(12.0));
        assert_eq!(slices.min_cores, 0.5);
        assert_eq!(slices.slice_max_cores.get("agents.slice"), Some(&8.0));
    }

    #[test]
    fn away_is_off_by_default_and_parses() {
        assert_eq!(Config::defaults(16).agent_slices.away, None);
        let text = "[agent_slices]\nmax_cores = 12\n[agent_slices.away]\nmax_cores = 15\nidle_command = \"idle\"\n";
        let slices = Config::from_toml(text, 16).unwrap().agent_slices;
        assert_eq!(slices.reserve_ceiling(), Some(8.0), "reservations keep to the normal limit");
        let away = slices.away.unwrap();
        assert_eq!((away.max_cores, away.idle_minutes, away.check_seconds), (15.0, 10.0, 1.0));
        assert!(away.in_use_commands.is_empty());
    }

    #[test]
    fn bad_agent_slices_values_are_rejected() {
        for bad in [
            "[agent_slices.away]\nmax_cores = 15\nidle_command = \"idle\"\n",
            "[agent_slices]\nmax_cores = 12\n[agent_slices.away]\nmax_cores = 10\nidle_command = \"idle\"\n",
            "[agent_slices]\nmax_cores = 12\n[agent_slices.away]\nmax_cores = 15\n",
            "[agent_slices]\nmax_cores = 12\n[agent_slices.away]\nmax_cores = 15\nidle_command = \" \"\n",
            "[agent_slices]\nmax_cores = 12\n[agent_slices.away]\nmax_cores = 15\nidle_command = \"i\"\nidle_minutes = 0\n",
            "[agent_slices]\ncpu_weight = 0\n",
            "[agent_slices]\nmax_cores = 0\n",
            "[agent_slices]\nmin_cores = -1\n",
            "[agent_slices]\nmax_core = 4\n",
            "[agent_slices.slice_max_cores]\n\"a.slice\" = 0\n",
            "[agent_slices]\nreserve_max_cores = 0\n",
            "[agent_slices]\nreserve_max_minutes = -5\n",
            "[agent_slices]\nreserve_slice_prefix = \"a-b\"\n",
            "[agent_slices]\nreserve_slice_prefix = \"\"\n",
        ] {
            assert!(Config::from_toml(bad, 16).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn reservation_limits_default_to_two_thirds_and_fifteen_minutes() {
        let mut slices = Config::defaults(16).agent_slices;
        assert_eq!(slices.reserve_ceiling(), None);
        assert_eq!(slices.reserve_max_minutes, 15.0);
        assert_eq!(slices.reserve_slice_prefix, "loadgate_reserve");
        slices.max_cores = Some(12.0);
        assert_eq!(slices.reserve_ceiling(), Some(8.0));
        let text = "[agent_slices]\nmax_cores = 6\nreserve_max_cores = 9\nreserve_max_minutes = 5\nreserve_slice_prefix = \"t_res\"\n";
        let slices = Config::from_toml(text, 16).unwrap().agent_slices;
        assert_eq!(slices.reserve_ceiling(), Some(6.0), "never above the shared limit");
        assert_eq!(slices.reserve_max_minutes, 5.0);
        assert_eq!(slices.reserve_slice_prefix, "t_res");
    }

    #[test]
    fn builds_are_off_by_default_and_keep_the_report_start_values() {
        let config = Config::defaults(16);
        assert!(!config.builds.enabled());
        assert_eq!(config.builds.slice, "builds.slice");
        assert_eq!(config.builds.start_free_gb, 16.0);
        assert_eq!(config.builds.refuse_free_gb, 8.0);
        assert_eq!(config.builds.pressure_limit, 10.0);
        assert_eq!(config.builds.wait_seconds, 60.0);
        assert_eq!(config.builds.check_seconds, 5.0);
        assert!(config.builds.move_running);
        assert_eq!(config.builds.move_every_seconds, 0.5);
        assert!(config.builds.processes.iter().any(|p| p == "cargo"));
        assert!(config.builds.never_move.iter().any(|p| p == "rust-analyzer"));
        assert_eq!(config.agent_slices.builds_slice, None);
    }

    #[test]
    fn builds_table_parses_and_joins_the_watched_slices() {
        let text = "[builds]\nmemory_max_gb = 30\nmemory_high_gb = 24\nswap_max_gb = 2\nsignatures = [\"just build\"]\n";
        let config = Config::from_toml(text, 16).unwrap();
        assert!(config.builds.enabled());
        assert_eq!(config.builds.memory_max_gb, Some(30.0));
        assert_eq!(config.builds.swap_max_gb, Some(2.0));
        assert_eq!(config.builds.signatures, ["just build"]);
        assert_eq!(config.agent_slices.builds_slice.as_deref(), Some("builds.slice"));
    }

    #[test]
    fn bad_builds_values_are_rejected() {
        for bad in [
            "[builds]\nmemory_max_gb = 0\n",
            "[builds]\nmemory_max_gb = -1\n",
            "[builds]\nstart_free_gb = 4\nrefuse_free_gb = 8\n",
            "[builds]\ncheck_seconds = 0\n",
            "[builds]\nmove_every_seconds = 0.01\n",
            "[builds]\nslice = \"a-b.slice\"\n",
            "[builds]\nslice = \"builds\"\n",
            "[builds]\nmemory_maximum = 3\n",
            "[agent_slices]\npatterns = [\"agents.slice\"]\n[builds]\nmemory_max_gb = 30\nslice = \"agents.slice\"\n",
            "[agent_slices]\npatterns = [\"agent_*.slice\"]\n[builds]\nmemory_max_gb = 30\nslice = \"agent_builds.slice\"\n",
        ] {
            assert!(Config::from_toml(bad, 16).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn file_on_disk_is_loaded() {
        let dir = std::env::temp_dir().join(format!("loadgate-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "load_threshold = 20\n").unwrap();
        let config = Config::load_from(&path, 16).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(config.load_threshold, 20.0);
    }

    #[test]
    fn malformed_file_reports_its_path() {
        let dir = std::env::temp_dir().join(format!("loadgate-test-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "load_threshold = = 3\n").unwrap();
        let err = Config::load_from(&path, 16).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(err.to_string().contains("config.toml"));
    }

    #[test]
    fn config_path_prefers_xdg_then_home() {
        assert_eq!(
            config_path(Some("/x".into()), Some("/home/u".into())),
            Some(PathBuf::from("/x/loadgate/config.toml"))
        );
        assert_eq!(
            config_path(None, Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.config/loadgate/config.toml"))
        );
        assert_eq!(
            config_path(Some("relative".into()), Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.config/loadgate/config.toml"))
        );
        assert_eq!(config_path(None, None), None);
    }

    #[test]
    fn config_offload_is_off_until_it_says_record_with_its_commands() {
        let offload = |text: &str| Config::from_toml(text, 16).map(|config| config.offload);
        assert!(!offload("").unwrap().record);
        assert!(!offload("[offload]\nmarker = \"pool.toml\"\n").unwrap().record);
        assert!(offload("[offload]\nmode = \"record\"\n").is_err());
        assert!(offload("[offload]\nmode = \"send\"\nmarker = \"a\"\nfree_command = \"b\"\n").is_err());
        let on = offload("[offload]\nmode = \"record\"\nmarker = \"a\"\nfree_command = \"b\"\n").unwrap();
        assert!(on.record && on.commands.iter().any(|command| command == "cargo test"));
        assert!(offload("[offload]\ncommand_seconds = 0\n").is_err());
        assert!(offload("[offload]\nunknown = 1\n").is_err());
    }
}
