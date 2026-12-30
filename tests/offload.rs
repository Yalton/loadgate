//! End-to-end checks of offloading: a real shell, stand-ins in its PATH, a
//! script that plays cargo and one that plays the pool.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_loadgate");

/// A state directory with a repository `app` that is set up, removed when
/// dropped.
struct Pool(PathBuf);

const GOOD_POOL: &str = "HOST_NAME=$1; export HOST_NAME; shift; exec \"$@\" 2>&1";

impl Pool {
    fn new(name: &str, settings: &str, pool: &str) -> Pool {
        let state = std::env::temp_dir().join(format!("loadgate-pool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        for dir in ["config/loadgate", "bin", "app/sub", "app/tools", "app/.venv/bin"] {
            std::fs::create_dir_all(state.join(dir)).unwrap();
        }
        let state = state.canonicalize().unwrap();
        let config = format!(
            "[offload]\nmin_cpu_seconds = 0\nstand_ins = [\"cargo\", \"flock\"]\nmarker = \"pool.toml\"\nfree_command = \"echo box-1\"\n\
             projects = [\"app\"]\ncommand = \"{0}/bin/pool {{host}}\"\nfailure_prefix = \"pool:\"\nskip_locks = [\"{0}/build.lock\"]\n{settings}\n",
            state.display()
        );
        std::fs::write(state.join("config/loadgate/config.toml"), config).unwrap();
        std::fs::write(state.join("app/pool.toml"), "").unwrap();
        std::fs::write(
            state.join("app/.loadgate.toml"),
            "heavy = [\"cargo test\", \"pytest\"]\n[offload]\nprefix = \"./prepare\"\nprogram_directories = [\".venv/bin\"]\n",
        )
        .unwrap();
        let tell = "echo \"${0##*/} $* in ${PWD##*/} on ${HOST_NAME:-here} mode=$MODE jobs=$CARGO_BUILD_JOBS\"";
        let cargo = format!("{tell}; sleep \"${{SLEEP:-0}}\"; exit 7");
        for (file, text) in [
            ("bin/cargo", cargo.as_str()),
            ("bin/pytest", cargo.as_str()),
            ("app/.venv/bin/pytest", cargo.as_str()),
            ("app/tools/all", "cargo test --all"),
            ("app/prepare", "exec env -u CARGO_BUILD_JOBS \"$@\""),
            // For shells that have no `time` of their own.
            ("bin/time", "shift; exec \"$@\""),
            ("bin/pool", pool),
        ] {
            std::fs::write(state.join(file), format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(state.join(file), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(Command::new("git").args(["init", "-q"]).current_dir(state.join("app")).status().unwrap().success());
        Pool(state)
    }

    fn sending(name: &str, pool: &str) -> Pool {
        Pool::new(name, "mode = \"send\"\nonly_when_busy = false", pool)
    }

    fn loadgate(&self, args: &[&str]) -> Command {
        self.command(BINARY, args)
    }

    /// A program, to be started in the repository.
    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .env("PATH", format!("{}:{}", self.0.join("bin").display(), std::env::var("PATH").unwrap()))
            .env("LOADGATE_STATE_DIR", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("SHELL", "/bin/sh")
            .env_remove("LOADGATE_CONFIG")
            .env_remove("LOADGATE_OFFLOAD")
            .env_remove("LOADGATE_METER")
            .env_remove("LOADGATE")
            .env_remove("CARGO_BUILD_JOBS")
            .current_dir(self.0.join("app"))
            .stdin(Stdio::null());
        command
    }

    /// Run `command` as an agent would, with one stream for both outputs.
    fn run(&self, command: &str) -> (Option<i32>, String) {
        // Ended after a while, so that a lock that is never given up fails
        // the test and does not hold it.
        let command = format!("{{ {command}\n}} 2>&1");
        let Output { status, stdout, .. } =
            self.command("timeout", &["20", BINARY, "metered", &command]).output().unwrap();
        (status.code(), String::from_utf8_lossy(&stdout).into_owned())
    }

    fn lines(&self, file: &str) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(self.0.join(file)).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn last(&self) -> serde_json::Value {
        self.lines("offload.log").pop().expect("nothing was logged")
    }

    /// As the watcher would leave it.
    fn load(&self, busy: bool) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let load = format!(
            "{{\"at\":{now},\"used\":9.0,\"held_back\":4.0,\"average\":4.0,\"limit\":12.0,\"free_gb\":40.0,\"reserved\":false,\"busy\":{busy}}}"
        );
        std::fs::write(self.0.join("load.json"), load).unwrap();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn record_mode_logs_the_decision_and_changes_nothing() {
    let pool = Pool::new("record", "mode = \"record\"", GOOD_POOL);
    pool.load(true);
    // Reached by a script, by name.
    let (code, output) = pool.run("SLEEP=1.5 tools/all");
    assert_eq!((code, output.as_str()), (Some(7), "cargo test --all in app on here mode= jobs=\n"));
    let line = pool.last();
    assert_eq!((&line["send"], &line["host"], &line["status"]), (&true.into(), &"box-1".into(), &7.into()), "{line}");
    assert_eq!((&line["cmd"], &line["load"]["used"]), (&"cargo test --all".into(), &9.0.into()));

    pool.load(false);
    pool.run("SLEEP=0.3 cargo test");
    assert_eq!(pool.last()["reason"], "this machine is not busy");
    std::fs::remove_file(pool.0.join("load.json")).unwrap();
    pool.run("SLEEP=0.3 cargo test");
    assert_eq!(pool.last()["reason"], "this machine is not busy", "nobody knows how busy it is");

    // The watched command teaches the ledger as before.
    assert_eq!(pool.lines("runs.log").last().unwrap()["target"], "cargo test");
    let report = pool.loadgate(&["offload"]).output().unwrap();
    assert!(String::from_utf8_lossy(&report.stdout).contains("1 would have been sent"));
}

#[test]
fn what_ties_a_check_to_this_machine_is_seen_when_it_starts() {
    let pool = Pool::new("ties", "mode = \"record\"\nonly_when_busy = false", GOOD_POOL);
    for (command, reason) in [
        ("LOADGATE=local cargo test", "LOADGATE=local"),
        ("yes | head -1 | cargo test", "it reads input from here"),
        ("cargo test 2>/dev/null", "its two outputs go to different places"),
        ("export KEEP=/srv/data; cargo test", "a variable with a path outside the working tree: KEEP"),
        ("API_TOKEN=x cargo test", "a variable that may hold a secret: API_TOKEN"),
        ("time -p cargo test", "its command times something"),
        ("flock other.lock cargo test", "it takes a lock that must be kept"),
        ("flock ../build.lock tools/all", "it runs under a lock"),
        ("exec 9>../build.lock; flock 9; cargo test", "it runs under a lock"),
        ("X='a b'; cargo test --test $X /srv", "a path outside the working tree"),
    ] {
        let (_, output) = pool.run(&format!("export SLEEP=0.3; {command}"));
        let line = pool.last();
        assert!(line["reason"].as_str().unwrap().starts_with(reason), "{command}: {line} {output}");
        assert_eq!(line["send"], false);
    }
    assert_eq!(pool.lines("offload.log").len(), 10, "each is looked at once");
}

#[test]
fn a_check_under_a_lock_that_may_be_skipped_is_picked_once() {
    let pool = Pool::sending("lock", GOOD_POOL);
    let held = "exec 8>../build.lock; flock -n 8; flock ../build.lock cargo test 8>&-";
    let (code, output) = pool.run(held);
    assert_eq!(code, Some(7), "{output}");
    assert!(output.contains("cargo test in app on box-1"), "{output}");
    let lines = pool.lines("offload.log");
    assert_eq!(lines.len(), 1);
    assert!(lines[0]["lock"].as_str().unwrap().ends_with("/build.lock"), "{}", lines[0]);

    // When the pool fails, the lock is taken as if nothing had happened.
    let pool = Pool::sending("lock-back", "echo 'pool: no room' >&2; exit 75");
    let (code, output) = pool.run("flock -n ../build.lock cargo test");
    assert!(code == Some(7) && output.contains("on here"), "{output}");
    let (code, _) = pool.run("exec 8>../build.lock; flock -n 8; flock -n -E 5 ../build.lock cargo test 8>&-");
    assert_eq!(code, Some(5));
}

#[test]
fn send_mode_runs_a_picked_part_on_the_host() {
    let pool = Pool::sending("send", GOOD_POOL);
    let (_, output) = pool.run("cd sub && MODE='a b' CARGO_BUILD_JOBS=2 cargo test 'x y' 2>&1 | sed 's/^/> /'; echo after");
    let lines: Vec<&str> = output.lines().collect();
    // The pipe stays here, the part's own variable goes along, the one that
    // only concerns this machine does not.
    assert_eq!(lines[1..], ["> cargo test x y in sub on box-1 mode=a b jobs=", "after"], "{output}");
    assert!(lines[0].contains("running on box-1") && lines[0].contains("LOADGATE=local"), "{output}");
    assert_eq!((&pool.last()["send"], &pool.last()["host"]), (&true.into(), &"box-1".into()));
    // What it cost here says nothing about the command.
    assert!(pool.lines("runs.log")[0]["target"].is_null());

    // A program called by its path is found under its name there.
    let (code, output) = pool.run("../app/.venv/bin/pytest -q");
    assert!(code == Some(7) && output.contains("pytest -q in app on box-1"), "{output}");

    let (code, output) = pool.run("LOADGATE=local cargo test");
    assert!(code == Some(7) && output.contains("on here"), "{output}");
    assert_eq!(pool.lines("runs.log").last().unwrap()["target"], "cargo test");
}

#[test]
fn it_falls_back_once_and_only_when_the_pool_itself_failed() {
    let pool = Pool::sending("fallback", "echo asked >> \"$0.log\"; echo 'pool: no room' >&2; exit 75");
    let (code, output) = pool.run("CARGO_BUILD_JOBS=2 cargo test");
    assert_eq!(code, Some(7));
    assert!(output.contains("running it here") && output.ends_with("cargo test in app on here mode= jobs=2\n"), "{output}");
    assert_eq!(std::fs::read_to_string(pool.0.join("bin/pool.log")).unwrap(), "asked\n");
    assert_eq!(pool.last()["send"], false);

    // The same status from the command, without the pool's line, is its own.
    let pool = Pool::sending("own-status", "echo ran; exit 75");
    let (code, output) = pool.run("cargo test");
    assert!(code == Some(75) && output.ends_with("ran\n"), "{output}");
}

#[test]
fn the_real_program_runs_whatever_is_wrong_with_loadgate() {
    let pool = Pool::sending("broken", GOOD_POOL);
    pool.run("true");
    let link = pool.0.join("stand-ins/cargo");
    let cargo = |setup: &dyn Fn(&mut Command)| {
        let mut command = Command::new("sh");
        command
            .args(["-c", "cargo test"])
            .env("PATH", format!("{}:{}:/usr/bin:/bin", pool.0.join("stand-ins").display(), pool.0.join("bin").display()))
            .env("LOADGATE_STATE_DIR", &pool.0)
            .env("XDG_CONFIG_HOME", pool.0.join("config"))
            .env_remove("LOADGATE_CONFIG")
            .env_remove("LOADGATE_METER")
            .current_dir(pool.0.join("app"))
            .stdin(Stdio::null());
        setup(&mut command);
        let output = command.output().unwrap();
        (output.status.code(), String::from_utf8_lossy(&output.stdout).contains("cargo test in app on here"))
    };
    assert!(link.is_symlink());
    assert_eq!(cargo(&|_| {}), (Some(7), true), "outside an agent's command");
    assert!(!pool.0.join("offload.log").exists(), "it is not even looked at there");
    std::fs::write(pool.0.join("config/loadgate/config.toml"), "[offload\n").unwrap();
    assert_eq!(cargo(&|_| {}), (Some(7), true), "a broken configuration");
    assert_eq!(cargo(&|command| { command.env_remove("LOADGATE_STATE_DIR").env_remove("HOME"); }), (Some(7), true));
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("/nowhere/loadgate", &link).unwrap();
    assert_eq!(cargo(&|_| {}), (Some(7), true), "loadgate is gone");
}

/// Killed outright, the sender leaves no run behind on the host.
#[test]
fn the_run_ends_when_the_sender_is_killed() {
    let pool = Pool::sending("killed", "trap 'echo stopped > \"$0.end\"; exit 1' TERM; echo started; sleep 20 & wait");
    let output = std::fs::File::create(pool.0.join("output")).unwrap();
    // Its own process stands in for the meter: nothing was set since.
    let mut sender = pool
        .command("sh", &["-c", &format!("LOADGATE_METER=$$ exec {BINARY} offload run -- cargo test")])
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .unwrap();
    let wait_for = |done: &dyn Fn() -> bool| (0..100).any(|_| done() || { std::thread::sleep(std::time::Duration::from_millis(50)); false });
    let started = || std::fs::read_to_string(pool.0.join("output")).is_ok_and(|text| text.contains("started"));
    assert!(wait_for(&started), "{:?} {:?}", std::fs::read_to_string(pool.0.join("output")), pool.lines("offload.log"));
    sender.kill().unwrap();
    sender.wait().unwrap();
    assert!(wait_for(&|| Path::new(&pool.0.join("bin/pool.end")).exists()), "the run was left behind");
}
