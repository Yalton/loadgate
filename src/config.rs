//! Configuration: `~/.config/loadgate/config.toml`, see docs/design.md
//! section "Configuration". A missing file means defaults.

use serde::Deserialize;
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
}

#[derive(Debug)]
pub enum ConfigError {
    Read(PathBuf, std::io::Error),
    Parse(PathBuf, toml::de::Error),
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
        }
    }

    /// Parse the text of a config file; keys left out keep their defaults.
    pub fn from_toml(text: &str, cores: usize) -> Result<Config, toml::de::Error> {
        let raw: RawConfig = toml::from_str(text)?;
        let defaults = Config::defaults(cores);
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
}
