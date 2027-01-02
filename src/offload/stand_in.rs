//! Stand-ins: links named like `cargo` or `flock` that lead to loadgate and
//! come first in the PATH of an agent's command, so a check is seen with its
//! final words wherever it is started, scripts included. A link whose target
//! is gone is passed over by the PATH search, so nothing depends on loadgate
//! being there.

use crate::ledger;
use crate::slices::reserve::quote;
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

/// The startup files zsh looks for in `ZDOTDIR`.
const ZSH_FILES: &[&str] = &[".zshenv", ".zprofile", ".zshrc", ".zlogin"];

/// The settings, as shell text, that keep the stand-ins in `stand_ins` first
/// in the PATH of shells an agent's command starts: a user's startup files
/// often put a directory in front again. Those shells read loadgate's files
/// in place of the user's, and these read the user's first. None when the
/// files cannot be written.
pub fn keep_first(stand_ins: &Path) -> Option<String> {
    let dir = stand_ins.with_file_name("shells");
    let text = |path: &Path| quote(&[path.to_string_lossy().into_owned()]);
    let (own, first) = (text(&dir), text(stand_ins));
    std::fs::create_dir_all(&dir).ok()?;
    let write = |name: &str, content: String| {
        let file = dir.join(name);
        // Written only when it differs: another session may be reading it.
        std::fs::read_to_string(&file).is_ok_and(|now| now == content) || ledger::replace(&file, &content).is_ok()
    };
    for name in ZSH_FILES {
        // Without the agent's command around it, as in a terminal it opened,
        // the shell gets the user's own setting back.
        let content = format!(
            "# Written by loadgate; read by zsh in commands of agents only.\n\
             ZDOTDIR=${{LOADGATE_ZDOTDIR:-$HOME}}\n\
             [[ -r $ZDOTDIR/{name} ]] && source $ZDOTDIR/{name}\n\
             if [[ -d /proc/${{LOADGATE_METER:-none}} ]]; then\n\
             PATH={first}:$PATH\n\
             export LOADGATE_ZDOTDIR=$ZDOTDIR ZDOTDIR={own}\n\
             fi\n"
        );
        if !write(name, content) {
            return None;
        }
    }
    let bash = format!(
        "# Written by loadgate; read by bash in commands of agents only.\n\
         [ -r \"$LOADGATE_BASH_ENV\" ] && . \"$LOADGATE_BASH_ENV\"\n\
         [ -d \"/proc/${{LOADGATE_METER:-none}}\" ] && PATH={first}:$PATH\n"
    );
    let bash_env = dir.join("bash_env");
    write("bash_env", bash).then(|| {
        format!(
            "LOADGATE_ZDOTDIR=\"${{LOADGATE_ZDOTDIR:-${{ZDOTDIR:-$HOME}}}}\" ZDOTDIR={own} LOADGATE_BASH_ENV=\"${{LOADGATE_BASH_ENV:-$BASH_ENV}}\" BASH_ENV={} ",
            text(&bash_env)
        )
    })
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
const NOT_CARRIED: &[&str] = &["_", "PWD", "OLDPWD", "SHLVL", "PATH", "ZDOTDIR", "BASH_ENV"];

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
    fn only_variables_the_command_set_are_found() {
        let pairs = |list: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            list.iter().map(|(name, value)| (name.into(), value.into())).collect()
        };
        let now = pairs(&[("HOME", "/h"), ("SEED", "2"), ("NEW", "a b"), ("SHLVL", "3")]);
        let set = changed(b"HOME=/h\0SEED=1\0SHLVL=2\0", now.into_iter()).unwrap();
        assert_eq!(set, [("SEED".to_string(), "2".to_string()), ("NEW".to_string(), "a b".to_string())]);
    }
}
