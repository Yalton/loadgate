//! `loadgate slices install`: the systemd user unit that runs the watcher.

use super::{systemctl, Error};
use std::path::{Path, PathBuf};

const UNIT_NAME: &str = "loadgate-slices.service";
const MARKER: &str = "# Written by `loadgate slices install`.";

fn unit_text(exe: &Path) -> String {
    format!(
        "{MARKER}\n\
         # Keeps the CPU weight, and the shared core limit when one is set, on every\n\
         # user slice matching [agent_slices] in the loadgate configuration.\n\
         \n\
         [Unit]\n\
         Description=Low CPU weight for agent slices (loadgate)\n\
         \n\
         [Service]\n\
         ExecStart={} slices watch\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display()
    )
}

/// Write the unit into `dir` unless someone else's unit is there.
fn write_unit(dir: &Path, exe: &Path, force: bool) -> Result<PathBuf, Error> {
    let path = dir.join(UNIT_NAME);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if !existing.starts_with(MARKER) && !force {
            return Err(Error::ForeignUnit(path));
        }
    }
    std::fs::create_dir_all(dir).map_err(|err| Error::Io(dir.to_path_buf(), err))?;
    std::fs::write(&path, unit_text(exe)).map_err(|err| Error::Io(path.clone(), err))?;
    Ok(path)
}

pub(super) fn install(force: bool) -> Result<bool, Error> {
    let dir = crate::backstop::unit_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
    .ok_or(Error::NoConfigDir)?;
    let exe = std::env::current_exe().map_err(|err| Error::Io(PathBuf::from("loadgate"), err))?;
    let path = write_unit(&dir, &exe, force)?;
    println!("Wrote {}", path.display());
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT_NAME])?;
    systemctl(&["restart", UNIT_NAME])?;
    println!("Enabled and started {UNIT_NAME}. Check it with `loadgate slices status`.");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_runs_the_watcher_and_restarts() {
        let text = unit_text(Path::new("/opt/bin/loadgate"));
        assert!(text.starts_with(MARKER));
        assert!(text.contains("\nExecStart=/opt/bin/loadgate slices watch\n"));
        assert!(text.contains("\nRestart=always\n"));
        assert!(text.contains("\nWantedBy=default.target\n"));
    }

    #[test]
    fn unit_someone_else_wrote_is_kept_unless_forced() {
        let dir = std::env::temp_dir().join(format!("loadgate-slices-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(UNIT_NAME), "[Service]\n").unwrap();
        let exe = Path::new("/opt/bin/loadgate");
        assert!(matches!(
            write_unit(&dir, exe, false),
            Err(Error::ForeignUnit(_))
        ));
        write_unit(&dir, exe, true).unwrap();
        assert!(write_unit(&dir, exe, false).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
