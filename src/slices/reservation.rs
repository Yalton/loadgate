//! The state `loadgate reserve` and `loadgate slices watch` share, in the
//! `reserve` directory under the loadgate state directory. See
//! docs/design.md section "Reserved runs".
//!
//! - `reservation.json`: what is reserved, written by `loadgate reserve`.
//! - `lock`: `loadgate reserve` holds an open-file-description write lock
//!   on it for as long as the reservation lasts. The kernel drops the lock
//!   when that process dies however it dies, so a reservation is live only
//!   while the lock is held and its deadline has not passed. This also
//!   keeps to one reservation at a time.
//! - `watcher.json`: written by the watcher every round. It shows that a
//!   watcher is running, and answers the reservation: acknowledged once the
//!   other slices are lowered, or ended with a reason.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

const RESERVATION_FILE: &str = "reservation.json";
const WATCHER_FILE: &str = "watcher.json";
const LOCK_FILE: &str = "lock";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub id: String,
    /// The `loadgate reserve` process holding the lock.
    pub pid: u32,
    pub slice: String,
    pub cores: f64,
    /// Unix seconds.
    pub started: f64,
    /// Unix seconds; the reservation ends here even if the lock is held.
    pub deadline: f64,
    /// The command, for `slices status` and the busy message.
    pub command: String,
}

/// A reservation the watcher could not keep, with the reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub pid: u32,
    /// Unix seconds of the round that wrote this.
    pub at: f64,
    pub interval_seconds: u64,
    /// Id of the reservation the watcher has put in force: the other slices
    /// add up to at most `max_cores` minus the reserved cores, and the
    /// reserved slice has exactly its cores.
    pub acknowledged: Option<String>,
    pub ended: Option<Ended>,
    /// The shared limit this round kept, in cores, and why it is that one
    /// when `[agent_slices.away]` is on.
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(default)]
    pub limit_reason: Option<String>,
    /// The shared memory limit in force, with `[agent_memory]`.
    #[serde(default)]
    pub memory: Option<super::shared::Limit>,
}

impl Heartbeat {
    /// Whether the watcher that wrote this is still going: its last round is
    /// no older than three intervals and a few seconds.
    pub fn fresh(&self, now: f64) -> bool {
        now - self.at <= 3.0 * self.interval_seconds as f64 + 5.0
    }
}

/// `<state dir>/reserve`; None without a home directory.
pub fn dir() -> Option<PathBuf> {
    crate::ledger::state_dir().map(|dir| dir.join("reserve"))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Write through a temporary file and a rename, so a reader never sees half.
fn write_json<T: Serialize>(dir: &Path, name: &str, value: &T) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    crate::ledger::replace(&dir.join(name), &serde_json::to_string(value)?)
}

pub fn read_reservation(dir: &Path) -> Option<Reservation> {
    read_json(&dir.join(RESERVATION_FILE))
}

pub fn write_reservation(dir: &Path, reservation: &Reservation) -> std::io::Result<()> {
    write_json(dir, RESERVATION_FILE, reservation)
}

pub fn remove_reservation(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(RESERVATION_FILE));
}

pub fn read_heartbeat(dir: &Path) -> Option<Heartbeat> {
    read_json(&dir.join(WATCHER_FILE))
}

pub fn write_heartbeat(dir: &Path, heartbeat: &Heartbeat) -> std::io::Result<()> {
    write_json(dir, WATCHER_FILE, heartbeat)
}

fn whole_file_lock(kind: libc::c_int) -> libc::flock {
    // SAFETY: flock is plain data; all zero is a valid value.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = kind as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock
}

fn open_lock(dir: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(dir)?;
    // Rust opens files close-on-exec, so the command never inherits the lock.
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
}

/// The lock that makes a reservation live; dropping it ends the reservation.
#[derive(Debug)]
pub struct Hold {
    _file: File,
}

impl Hold {
    /// Take the lock without waiting; None when another process holds it.
    pub fn try_take(dir: &Path) -> std::io::Result<Option<Hold>> {
        let file = open_lock(dir)?;
        let lock = whole_file_lock(libc::F_WRLCK);
        // SAFETY: fcntl on a descriptor this function owns, with a valid flock.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) } == 0 {
            return Ok(Some(Hold { _file: file }));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::EACCES) => Ok(None),
            _ => Err(err),
        }
    }
}

/// Whether some process holds the reservation lock. Only looks: taking the
/// lock, even for a moment, could turn away a `loadgate reserve` starting
/// at that moment.
pub fn held(dir: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(dir.join(LOCK_FILE)) else {
        return false;
    };
    let mut lock = whole_file_lock(libc::F_WRLCK);
    // SAFETY: fcntl on a descriptor this function owns, with a valid flock.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut lock) } != 0 {
        return false;
    }
    lock.l_type != libc::F_UNLCK as libc::c_short
}

/// The reservation in force: written, its lock held, its deadline ahead.
/// A record whose lock nobody holds is left over from a process that died;
/// it is removed.
pub fn live(dir: &Path, now: f64) -> Option<Reservation> {
    let reservation = read_reservation(dir)?;
    if !held(dir) {
        remove_reservation(dir);
        return None;
    }
    (now < reservation.deadline).then_some(reservation)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loadgate-reservation-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn reservation(deadline: f64) -> Reservation {
        Reservation {
            id: "1-2".into(),
            pid: 1,
            slice: "t_res_1.slice".into(),
            cores: 4.0,
            started: 100.0,
            deadline,
            command: "game --bench".into(),
        }
    }

    /// Wait until nobody holds the lock. Other tests in this process start
    /// children; a child forked while a lock file is open keeps a copy of
    /// its descriptor until it execs, and with it the lock, for a moment
    /// after this test has dropped its hold.
    fn released(dir: &Path) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while held(dir) {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn reservation_lock_is_exclusive_and_ends_with_its_holder() {
        let dir = scratch("lock");
        assert!(!held(&dir));
        let hold = Hold::try_take(&dir).unwrap().expect("free lock");
        assert!(held(&dir));
        // A second open file description is refused, even in this process.
        assert!(Hold::try_take(&dir).unwrap().is_none());
        drop(hold);
        assert!(released(&dir));
        assert!(Hold::try_take(&dir).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reservation_is_live_only_while_held_and_before_its_deadline() {
        let dir = scratch("live");
        let hold = Hold::try_take(&dir).unwrap().unwrap();
        write_reservation(&dir, &reservation(200.0)).unwrap();
        assert_eq!(live(&dir, 150.0), Some(reservation(200.0)));
        assert_eq!(live(&dir, 200.0), None, "past the deadline");
        drop(hold);
        assert!(released(&dir));
        assert_eq!(live(&dir, 150.0), None, "holder gone");
        assert_eq!(read_reservation(&dir), None, "the leftover record is removed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn heartbeat_round_trips_and_goes_stale() {
        let dir = scratch("heartbeat");
        let beat = Heartbeat {
            pid: 9,
            at: 1000.0,
            interval_seconds: 3,
            acknowledged: Some("1-2".into()),
            ended: None,
            limit: Some(12.0),
            limit_reason: None,
            memory: None,
        };
        write_heartbeat(&dir, &beat).unwrap();
        assert_eq!(read_heartbeat(&dir), Some(beat.clone()));
        assert!(beat.fresh(1014.0));
        assert!(!beat.fresh(1014.5));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
