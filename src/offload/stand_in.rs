//! Stand-ins: links named like `cargo` or `flock` that lead to loadgate and
//! come first in the PATH of an agent's command, so a check is seen with its
//! final words wherever it is started, scripts included. A link whose target
//! is gone is passed over by the PATH search, so nothing depends on loadgate
//! being there.

use crate::ledger;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn directory() -> Option<PathBuf> {
    ledger::state_dir().map(|dir| dir.join("stand-ins"))
}

/// The directory with one link per name, put right when it is not. None
/// when that fails: the command then runs without stand-ins.
pub fn prepare(names: &[String], loadgate: &Path) -> Option<PathBuf> {
    if names.is_empty() {
        return None;
    }
    let dir = directory()?;
    let points_here = |link: &Path| std::fs::read_link(link).is_ok_and(|target| target == loadgate);
    let mut missing = names.iter().map(|name| dir.join(name)).filter(|link| !points_here(link)).peekable();
    if missing.peek().is_some() {
        std::fs::create_dir_all(&dir).ok()?;
        for link in missing {
            // Made aside and renamed: another session may be using it.
            let aside = dir.join(format!(".{}.{}", link.file_name()?.to_string_lossy(), std::process::id()));
            let made = std::os::unix::fs::symlink(loadgate, &aside).and_then(|()| std::fs::rename(&aside, &link));
            if made.is_err() {
                let _ = std::fs::remove_file(&aside);
                return None;
            }
        }
    }
    Some(dir)
}

/// The program `name` stands in front of: the next one in PATH that is not
/// loadgate itself.
pub fn real_program(name: &OsStr) -> Option<PathBuf> {
    let own = directory();
    let path = std::env::var_os("PATH")?;
    let found = std::env::split_paths(&path)
        .filter(|dir| Some(dir) != own.as_ref())
        .map(|dir| if dir.as_os_str().is_empty() { PathBuf::from(".") } else { dir }.join(name))
        .filter(|file| std::fs::metadata(file).is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0))
        .find(|file| !is_loadgate(file));
    found
}

fn is_loadgate(file: &Path) -> bool {
    file.canonicalize().is_ok_and(|target| {
        let name = target.file_name().unwrap_or_default().to_string_lossy().into_owned();
        name.starts_with("loadgate") || std::env::current_exe().is_ok_and(|own| own == target)
    })
}

/// `flock [OPTIONS] LOCK COMMAND...`: the lock and the command. None for the
/// other forms (`flock 9`, `flock LOCK -c TEXT`) and for options not known
/// here.
pub fn under_flock(args: &[String]) -> Option<(&str, &[String])> {
    let mut rest = args;
    while let Some(option) = rest.first().filter(|word| word.starts_with('-')) {
        let taken = match option.as_str() {
            "-w" | "--wait" | "--timeout" | "-E" | "--conflict-exit-code" => 2,
            "-s" | "--shared" | "-x" | "-e" | "--exclusive" | "-n" | "--nb" | "--nonblock" | "-o" | "--close" | "-F"
            | "--no-fork" | "--verbose" => 1,
            other if other.starts_with("--wait=") || other.starts_with("--timeout=") => 1,
            _ => return None,
        };
        rest = rest.get(taken..)?;
    }
    match rest {
        [lock, command @ ..] if command.first().is_some_and(|word| !word.starts_with('-')) => Some((lock, command)),
        _ => None,
    }
}

/// The locks this process was started with, as `flock` leaves them to the
/// command under it.
pub fn held_lock() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/proc/self/fdinfo").ok()?;
    entries.flatten().find_map(|entry| {
        let text = std::fs::read_to_string(entry.path()).ok()?;
        let held = text.lines().any(|line| line.starts_with("lock:") && line.contains("FLOCK"));
        held.then(|| std::fs::read_link(Path::new("/proc/self/fd").join(entry.file_name())).unwrap_or_default())
    })
}

/// Why this process's input and outputs could not be those of a run on
/// another host: that one has no input, and one stream for both outputs.
pub fn streams_differ() -> Option<&'static str> {
    let look = |fd: i32| {
        // SAFETY: fstat fills the zeroed struct it is given.
        unsafe {
            let mut data: libc::stat = std::mem::zeroed();
            (libc::fstat(fd, &mut data) == 0).then_some((data.st_dev, data.st_ino))
        }
    };
    let null = std::fs::metadata("/dev/null").ok().map(|data| {
        use std::os::unix::fs::MetadataExt;
        (data.dev() as libc::dev_t, data.ino() as libc::ino_t)
    });
    // SAFETY: isatty only looks at the descriptor.
    let terminal = unsafe { libc::isatty(0) } == 1;
    if look(0).is_some_and(|input| !terminal && Some(input) != null) {
        return Some("it reads input from here");
    }
    (look(1) != look(2)).then_some("its two outputs go to different places")
}

/// Whether the agent's command this process belongs to still runs. A
/// stand-in can be started by others: a build tool may have kept its path,
/// or a service the PATH it was started with.
pub fn under_a_meter() -> bool {
    std::env::var("LOADGATE_METER")
        .ok()
        .filter(|meter| meter.parse::<u32>().is_ok())
        .and_then(|meter| std::fs::read_to_string(format!("/proc/{meter}/comm")).ok())
        .is_some_and(|name| name.starts_with("loadgate"))
}

/// Shell bookkeeping, beside loadgate's own variables.
const NOT_CARRIED: &[&str] = &["_", "PWD", "OLDPWD", "SHLVL", "PATH"];

/// The variables that the agent's command set, as this process sees them:
/// those that differ from the environment of the meter, process `meter`.
pub fn set_variables(meter: &str) -> Result<Vec<(String, String)>, String> {
    let unknown = || "what its command changed in the environment is not known".to_string();
    let meter: u32 = meter.parse().map_err(|_| unknown())?;
    let before = std::fs::read(format!("/proc/{meter}/environ")).map_err(|_| unknown())?;
    changed(&before, std::env::vars_os())
}

fn changed(before: &[u8], now: impl Iterator<Item = (OsString, OsString)>) -> Result<Vec<(String, String)>, String> {
    use std::os::unix::ffi::OsStrExt;
    let before: std::collections::HashSet<&[u8]> = before.split(|byte| *byte == 0).collect();
    let mut set = Vec::new();
    for (name, value) in now {
        let line = [name.as_bytes(), b"=", value.as_bytes()].concat();
        let own = name.as_bytes().starts_with(b"LOADGATE");
        if before.contains(&line[..]) || own || NOT_CARRIED.iter().any(|known| name == *known) {
            continue;
        }
        match (name.into_string(), value.into_string()) {
            (Ok(name), Ok(value)) => set.push((name, value)),
            _ => return Err("it sets a variable that is not text".to_string()),
        }
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flock_is_followed_only_in_its_plain_form() {
        let under = |text: &str| {
            let args: Vec<String> = text.split(' ').map(str::to_string).collect();
            under_flock(&args).map(|(lock, command)| format!("{lock}|{}", command.join(" ")))
        };
        assert_eq!(under("-w 5 --nonblock /l cargo test -p x").as_deref(), Some("/l|cargo test -p x"));
        for other in ["9", "-n 9", "/l", "/l -c x", "-u 9", "--fcntl /l cargo test", "-w"] {
            assert_eq!(under(other), None, "{other}");
        }
    }

    #[test]
    fn only_variables_the_command_set_are_found() {
        let pairs = |list: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            list.iter().map(|(name, value)| (name.into(), value.into())).collect()
        };
        let now = pairs(&[("HOME", "/h"), ("SEED", "2"), ("NEW", "a b"), ("SHLVL", "3")]);
        let set = changed(b"HOME=/h\0SEED=1\0SHLVL=2\0", now.into_iter()).unwrap();
        assert_eq!(set, [("SEED".to_string(), "2".to_string()), ("NEW".to_string(), "a b".to_string())]);
    }
}
