//! `loadgate install-backstop`: a systemd user slice that keeps agent
//! sessions from taking the CPU the desktop wants. See docs/design.md
//! section "The backstop".
//!
//! It writes one unit file, reloads the user manager, and prints a shell
//! wrapper. It edits nothing else.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SLICE_NAME: &str = "agents.slice";
pub const DEFAULT_CPU_WEIGHT: u32 = 20;

/// First line of every unit file this command writes. A file without it was
/// written by someone else and is not overwritten without `--force`.
const MARKER: &str = "# Written by `loadgate install-backstop`.";

const USAGE: &str = "\
Usage: loadgate install-backstop [--max-cores N] [--cpu-weight N] [--allowed-cpus LIST] [--force]

  --max-cores N        Hard cap: all agent sessions together never use more
                       CPU time than N cores, even on an idle machine
                       (default: no cap)
  --cpu-weight N       CPU weight of agents.slice, 1 to 10000 (default 20;
                       desktop applications have 100)
  --allowed-cpus LIST  Cores agent sessions may use, e.g. 0-11, leaving the
                       rest to the desktop (default: no restriction)
  --force              Overwrite an agents.slice that loadgate did not write
";

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub cpu_weight: u32,
    pub allowed_cpus: Option<String>,
    /// Hard cap in cores (`CPUQuota`), for all sessions in the slice together.
    pub max_cores: Option<u32>,
    pub force: bool,
}

#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Options),
    Help,
}

#[derive(Debug)]
pub enum Error {
    Usage(String),
    NoConfigDir,
    ForeignUnit(PathBuf),
    Io(PathBuf, std::io::Error),
    Reload(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(message) => write!(f, "{message}\n\n{USAGE}"),
            Error::NoConfigDir => write!(f, "neither XDG_CONFIG_HOME nor HOME is set"),
            Error::ForeignUnit(path) => write!(
                f,
                "{} exists and was not written by loadgate; rerun with --force to replace it",
                path.display()
            ),
            Error::Io(path, err) => write!(f, "cannot write {}: {}", path.display(), err),
            Error::Reload(detail) => write!(
                f,
                "the unit file was written, but `systemctl --user daemon-reload` failed: {detail}"
            ),
        }
    }
}

pub fn parse_args(args: &[String]) -> Result<Parsed, Error> {
    let mut options = Options {
        cpu_weight: DEFAULT_CPU_WEIGHT,
        allowed_cpus: None,
        max_cores: None,
        force: false,
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let mut value = |name: &str| -> Result<String, Error> {
            inline
                .clone()
                .or_else(|| rest.next().cloned())
                .ok_or_else(|| Error::Usage(format!("{name} needs a value")))
        };
        match flag {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--force" => options.force = true,
            "--cpu-weight" => {
                let text = value("--cpu-weight")?;
                options.cpu_weight = match text.parse::<u32>() {
                    Ok(weight) if (1..=10000).contains(&weight) => weight,
                    _ => {
                        return Err(Error::Usage(format!(
                            "--cpu-weight must be a whole number from 1 to 10000, not '{text}'"
                        )))
                    }
                };
            }
            "--max-cores" => {
                let text = value("--max-cores")?;
                options.max_cores = match text.parse::<u32>() {
                    Ok(cores) if (1..=4096).contains(&cores) => Some(cores),
                    _ => {
                        return Err(Error::Usage(format!(
                            "--max-cores must be a whole number of cores, 1 or more, not '{text}'"
                        )))
                    }
                };
            }
            "--allowed-cpus" => {
                let text = value("--allowed-cpus")?;
                if !valid_cpu_list(&text) {
                    return Err(Error::Usage(format!(
                        "--allowed-cpus must be a list like 0-11 or 0,2,4-7, not '{text}'"
                    )));
                }
                options.allowed_cpus = Some(text);
            }
            other => return Err(Error::Usage(format!("unknown option '{other}'"))),
        }
    }
    Ok(Parsed::Run(options))
}

/// A systemd CPU list: comma-separated core numbers and ascending ranges.
fn valid_cpu_list(text: &str) -> bool {
    !text.is_empty()
        && text.split(',').all(|part| match part.split_once('-') {
            Some((low, high)) => match (low.parse::<u32>(), high.parse::<u32>()) {
                (Ok(low), Ok(high)) => low <= high,
                _ => false,
            },
            None => part.parse::<u32>().is_ok(),
        })
}

pub fn slice_unit(options: &Options) -> String {
    let idle = match options.max_cores {
        Some(cores) => format!("together they never use more than {cores} cores."),
        None => "on an idle machine they still get every core.".to_string(),
    };
    let mut unit = format!(
        "{MARKER}\n\
         # Agent sessions started inside this slice yield CPU to the desktop under\n\
         # contention; {idle}\n\
         \n\
         [Unit]\n\
         Description=Agent sessions (loadgate backstop)\n\
         \n\
         [Slice]\n\
         CPUWeight={}\n",
        options.cpu_weight
    );
    if let Some(cores) = options.max_cores {
        unit.push_str(&format!("CPUQuota={}%\n", cores * 100));
    }
    if let Some(cpus) = &options.allowed_cpus {
        unit.push_str(&format!("AllowedCPUs={cpus}\n"));
    }
    unit
}

/// Shell function (bash and zsh) that starts `claude` inside the slice, so
/// the owner types the same command as before.
pub fn wrapper() -> String {
    format!(
        "claude() {{\n\
         \x20   if command -v systemd-run >/dev/null 2>&1; then\n\
         \x20       systemd-run --user --scope --quiet --slice={SLICE_NAME} -- claude \"$@\"\n\
         \x20   else\n\
         \x20       command claude \"$@\"\n\
         \x20   fi\n\
         }}\n"
    )
}

/// `$XDG_CONFIG_HOME/systemd/user`, else `~/.config/systemd/user`.
pub fn unit_dir(xdg_config_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = match xdg_config_home {
        Some(dir) if dir.is_absolute() => dir,
        _ => home?.join(".config"),
    };
    Some(base.join("systemd").join("user"))
}

#[derive(Debug, PartialEq)]
pub enum Written {
    Created,
    Replaced,
    Unchanged,
}

/// Write the slice unit into `dir`, atomically.
pub fn write_unit(dir: &Path, options: &Options) -> Result<(PathBuf, Written), Error> {
    let path = dir.join(SLICE_NAME);
    let unit = slice_unit(options);
    let outcome = match std::fs::read_to_string(&path) {
        Ok(existing) if existing == unit => return Ok((path, Written::Unchanged)),
        Ok(existing) if !existing.starts_with(MARKER) && !options.force => {
            return Err(Error::ForeignUnit(path))
        }
        Ok(_) => Written::Replaced,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Written::Created,
        Err(err) => return Err(Error::Io(path, err)),
    };
    std::fs::create_dir_all(dir).map_err(|err| Error::Io(dir.to_path_buf(), err))?;
    let temporary = dir.join(format!(".{SLICE_NAME}.{}.tmp", std::process::id()));
    std::fs::write(&temporary, &unit).map_err(|err| Error::Io(temporary.clone(), err))?;
    std::fs::rename(&temporary, &path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        Error::Io(path.clone(), err)
    })?;
    Ok((path, outcome))
}

fn daemon_reload() -> Result<(), Error> {
    let output = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output()
        .map_err(|err| Error::Reload(err.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Reload(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// True when the user manager may set `AllowedCPUs` (the cpuset controller
/// is delegated to it). None when that cannot be determined.
fn cpuset_delegated() -> Option<bool> {
    let own = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = own.lines().find_map(|line| line.strip_prefix("0::"))?;
    let end = path.find(".service")? + ".service".len();
    let manager = &path[..end];
    if !manager.contains("/user@") {
        return None;
    }
    let controllers =
        std::fs::read_to_string(format!("/sys/fs/cgroup{manager}/cgroup.controllers")).ok()?;
    Some(controllers.split_whitespace().any(|name| name == "cpuset"))
}

pub fn run(args: &[String]) -> Result<(), Error> {
    let options = match parse_args(args)? {
        Parsed::Help => {
            print!("{USAGE}");
            return Ok(());
        }
        Parsed::Run(options) => options,
    };
    let dir = unit_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
    .ok_or(Error::NoConfigDir)?;

    let (path, outcome) = write_unit(&dir, &options)?;
    let verb = match outcome {
        Written::Created => "Wrote",
        Written::Replaced => "Replaced",
        Written::Unchanged => "Already up to date:",
    };
    println!("{verb} {}", path.display());
    daemon_reload()?;
    println!("Reloaded the systemd user manager.");

    if options.allowed_cpus.is_some() && cpuset_delegated() == Some(false) {
        println!(
            "\nWarning: AllowedCPUs will have no effect. The cpuset controller is not\n\
             delegated to your user manager. As root, create\n\
             /etc/systemd/system/user@.service.d/delegate.conf containing\n\
             \n\
             \x20   [Service]\n\
             \x20   Delegate=cpu cpuset io memory pids\n\
             \n\
             then run `systemctl daemon-reload` and log in again."
        );
    }

    println!(
        "\nNothing else was changed. To start agent sessions inside the slice, add\n\
         this to your shell rc file (~/.zshrc or ~/.bashrc) and open a new shell:\n\
         \n{}\n\
         Sessions already running stay where they are. To check a new one:\n\
         \n\
         \x20   cat /proc/<claude pid>/cgroup     # should contain {SLICE_NAME}\n\
         \n\
         To remove the backstop: delete {} and the function,\n\
         then run `systemctl --user daemon-reload`.",
        wrapper(),
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backstop_max_cores_becomes_a_cpu_quota() {
        let Parsed::Run(options) = parse_args(&["--max-cores".to_string(), "8".to_string()]).unwrap() else {
            panic!("help")
        };
        assert_eq!(options.max_cores, Some(8));
        let unit = slice_unit(&options);
        assert!(unit.contains("\nCPUQuota=800%\n"), "{unit}");
        assert!(unit.contains("never use more than 8 cores"));
        assert!(unit.contains("\nCPUWeight=20\n"));
        for bad in ["0", "x", "1.5", "-2"] {
            assert!(parse_args(&[format!("--max-cores={bad}")]).is_err(), "{bad}");
        }
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    fn options(args_in: &[&str]) -> Options {
        match parse_args(&args(args_in)).unwrap() {
            Parsed::Run(options) => options,
            Parsed::Help => panic!("unexpected help"),
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loadgate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn defaults_are_weight_20_and_no_cpu_restriction() {
        let parsed = options(&[]);
        assert_eq!(parsed.cpu_weight, 20);
        assert_eq!(parsed.allowed_cpus, None);
        assert!(!parsed.force);
    }

    #[test]
    fn flags_parse_in_both_forms() {
        let parsed = options(&["--cpu-weight", "50", "--allowed-cpus=0-11", "--force"]);
        assert_eq!(parsed.cpu_weight, 50);
        assert_eq!(parsed.allowed_cpus.as_deref(), Some("0-11"));
        assert!(parsed.force);
        assert_eq!(options(&["--cpu-weight=7"]).cpu_weight, 7);
    }

    #[test]
    fn help_flag_is_recognised() {
        assert_eq!(parse_args(&args(&["--help"])).unwrap(), Parsed::Help);
    }

    #[test]
    fn bad_arguments_are_rejected() {
        for bad in [
            &["--cpu-weight", "0"][..],
            &["--cpu-weight", "10001"],
            &["--cpu-weight", "low"],
            &["--cpu-weight"],
            &["--allowed-cpus", "all"],
            &["--allowed-cpus", "5-2"],
            &["--allowed-cpus", "0,,3"],
            &["--allowed-cpus", "0 3"],
            &["--bogus"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn cpu_lists_systemd_accepts_are_valid() {
        for good in ["0", "0-11", "0,2,4-7", "3,3"] {
            assert!(valid_cpu_list(good), "rejected {good}");
        }
    }

    #[test]
    fn unit_has_the_weight_and_no_cpu_line_by_default() {
        let unit = slice_unit(&options(&[]));
        assert!(unit.starts_with(MARKER));
        assert!(unit.contains("[Slice]\nCPUWeight=20\n"));
        assert!(!unit.contains("AllowedCPUs"));
        assert!(unit.lines().all(|line| line == line.trim_start()));
    }

    #[test]
    fn unit_carries_allowed_cpus_when_given() {
        let unit = slice_unit(&options(&["--cpu-weight", "35", "--allowed-cpus", "0-11"]));
        assert!(unit.contains("CPUWeight=35\n"));
        assert!(unit.ends_with("AllowedCPUs=0-11\n"));
    }

    #[test]
    fn wrapper_starts_claude_in_the_slice_and_falls_back() {
        let text = wrapper();
        assert!(text.starts_with("claude() {\n"));
        assert!(text.contains("systemd-run --user --scope --quiet --slice=agents.slice -- claude \"$@\""));
        assert!(text.contains("command claude \"$@\""));
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn unit_dir_prefers_xdg_then_home() {
        assert_eq!(
            unit_dir(Some("/x".into()), Some("/home/u".into())),
            Some(PathBuf::from("/x/systemd/user"))
        );
        assert_eq!(
            unit_dir(None, Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.config/systemd/user"))
        );
        assert_eq!(unit_dir(None, None), None);
    }

    #[test]
    fn write_creates_then_reports_unchanged_then_replaces() {
        let dir = scratch("unit");
        let first = options(&[]);
        let (path, outcome) = write_unit(&dir, &first).unwrap();
        assert_eq!(outcome, Written::Created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), slice_unit(&first));

        assert_eq!(write_unit(&dir, &first).unwrap().1, Written::Unchanged);

        let second = options(&["--cpu-weight", "40"]);
        assert_eq!(write_unit(&dir, &second).unwrap().1, Written::Replaced);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), slice_unit(&second));

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from(SLICE_NAME)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_unit_someone_else_wrote_is_kept_unless_forced() {
        let dir = scratch("foreign");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SLICE_NAME);
        std::fs::write(&path, "[Slice]\nCPUWeight=90\n").unwrap();

        let err = write_unit(&dir, &options(&[])).unwrap_err();
        assert!(matches!(err, Error::ForeignUnit(_)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[Slice]\nCPUWeight=90\n");

        let forced = options(&["--force"]);
        assert_eq!(write_unit(&dir, &forced).unwrap().1, Written::Replaced);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), slice_unit(&forced));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
