//! End-to-end checks of offloading: a real shell, stand-ins in its PATH, a
//! script that plays cargo, and a file that plays a game.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BINARY: &str = env!("CARGO_BIN_EXE_loadgate");

/// A state directory with a repository `app` that is set up, removed when
/// dropped.
struct Pool(PathBuf);

const REASONS: &str = r#"
[[offload.reasons]]
name = "display"
text = "it needs a screen"
waits_for_game = true
words = ["gpu"]
commands = ["shoot"]

[[offload.reasons]]
name = "missing"
text = "the servers lack a program or file"
until = "2999-01-31"
for_files = true

[[offload.reasons]]
name = "past"
text = "over"
until = "2020-01-31"
"#;

impl Pool {
    fn new(name: &str, settings: &str) -> Pool {
        let state = std::env::temp_dir().join(format!("loadgate-pool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        for dir in ["config/loadgate", "bin", "app/sub", "app/tools", "app/.venv/bin"] {
            std::fs::create_dir_all(state.join(dir)).unwrap();
        }
        let state = state.canonicalize().unwrap();
        let config = format!(
            "[offload]\nmin_cpu_seconds = 0\nstand_ins = [\"cargo\", \"flock\", \"shoot\"]\nmarker = \"pool.toml\"\ncommand = \"pool run --\"\n{settings}\n\
             [builds]\nmemory_max_gb = 1000\nstart_free_gb = 0\nrefuse_free_gb = 0\npressure_limit = 100\nsignatures = [\"none\"]\n[agent_slices]\npatterns = [\"none-*.slice\"]\n[agent_memory]\nmax_gb = 1000\njob_start_gb = 0.1\ngame_check_seconds = 0.1\ngame_command = \"test -e {}/game\"\n{REASONS}",
            state.display()
        );
        std::fs::write(state.join("config/loadgate/config.toml"), config).unwrap();
        std::fs::write(state.join("app/pool.toml"), "").unwrap();
        std::fs::write(
            state.join("app/.loadgate.toml"),
            "heavy = [\"cargo test\", \"pytest\"]\n[offload]\nprefix = \"./prepare\"\nprogram_directories = [\".venv/bin\"]\n",
        )
        .unwrap();
        let tell = "echo \"${0##*/} $* in ${PWD##*/} mode=$MODE\"";
        let cargo = format!("{tell}; sleep \"${{SLEEP:-0}}\"; exit 7");
        for (file, text) in [
            ("bin/cargo", cargo.as_str()),
            ("bin/shoot", cargo.as_str()),
            ("app/.venv/bin/pytest", cargo.as_str()),
            ("app/tools/all", "cargo test --all"),
        ] {
            std::fs::write(state.join(file), format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(state.join(file), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(Command::new("git").args(["init", "-q"]).current_dir(state.join("app")).status().unwrap().success());
        Pool(state)
    }

    fn refusing(name: &str) -> Pool {
        Pool::new(name, "mode = \"refuse\"")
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
            .env("HOME", &self.0)
            .env_remove("LOADGATE_CONFIG")
            .env_remove("LOADGATE_OFFLOAD")
            .env_remove("LOADGATE_HERE")
            .env_remove("GIT_EXEC_PATH")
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
        let Output { status, stdout, stderr } =
            self.command("timeout", &["20", BINARY, "metered", &command]).output().unwrap();
        // What loadgate says before the command begins comes first.
        (status.code(), format!("{}{}", String::from_utf8_lossy(&stderr), String::from_utf8_lossy(&stdout)))
    }

    fn lines(&self, file: &str) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(self.0.join(file)).unwrap_or_default();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn last(&self) -> serde_json::Value {
        self.lines("offload.log").pop().expect("nothing was logged")
    }

    fn refused(&self, command: &str) -> String {
        let (code, output) = self.run(command);
        assert!(code == Some(75) && !output.contains(" in app"), "{command}: {code:?} {output}");
        assert_eq!(self.last()["refused"], true);
        output
    }

    fn runs(&self, command: &str) -> String {
        let (code, output) = self.run(command);
        assert!(code == Some(7) && output.contains(" in app mode="), "{command}: {code:?} {output}");
        output
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn record_mode_logs_the_decision_and_changes_nothing() {
    let pool = Pool::new("record", "mode = \"record\"");
    let (code, output) = pool.run("SLEEP=0.3 tools/all");
    assert_eq!((code, output.as_str()), (Some(7), "cargo test --all in app mode=\n"));
    let line = pool.last();
    assert_eq!((&line["send"], &line["refused"], &line["status"]), (&true.into(), &false.into(), &7.into()), "{line}");
    // The watched command teaches the ledger as before.
    pool.run("cargo test");
    assert_eq!(pool.lines("runs.log").last().unwrap()["target"], "cargo test");
    let report = pool.loadgate(&["offload"]).output().unwrap();
    assert!(String::from_utf8_lossy(&report.stdout).contains("2 belong on a server"));
}

#[test]
fn a_heavy_check_is_refused_with_the_command_for_a_server() {
    let pool = Pool::refusing("refuse");
    let output = pool.refused("cargo test 'x y'");
    assert!(output.contains("Run it there: pool run -- ./prepare cargo test 'x y'\n"), "{output}");
    assert!(output.contains("LOADGATE_HERE=display (it needs a screen)") && output.contains("until 2999-01-31"), "{output}");
    assert!(!output.contains("LOADGATE_HERE=past"), "{output}");
    // What did not run teaches the ledger nothing.
    assert!(pool.lines("runs.log").iter().all(|line| line["target"].is_null()));

    // Started by a script, in another directory, with a variable.
    let output = pool.refused("cd sub && MODE='a b' ../tools/all");
    assert!(output.contains("/app/sub && pool run -- ../prepare env 'MODE=a b' cargo test --all\n"), "{output}");
    for command in ["LOADGATE=local cargo test", "flock ../build.lock cargo test", ".venv/bin/pytest -q", "LOADGATE_HERE=past cargo test", "LOADGATE_HERE=whim cargo test"] {
        pool.refused(command);
    }
    assert!(pool.refused("LOADGATE_HERE=whim cargo test").contains("LOADGATE_HERE=whim is not a reason"));
}

#[test]
fn a_reason_of_the_settings_lets_it_run_here_and_is_logged() {
    let pool = Pool::refusing("reasons");
    for (command, reason) in [
        ("LOADGATE_HERE=missing tools/all", "named missing: the servers lack"),
        ("cargo test gpu_blur", "found display: it needs a screen"),
        ("cargo test --config /srv/x.toml", "a path outside the working tree"),
        ("KEEP=/srv/data cargo test", "a variable with a path outside the working tree: KEEP"),
        ("GIT_EXEC_PATH=/x cargo test", "started by a git hook"),
    ] {
        pool.runs(command);
        assert!(pool.last()["reason"].as_str().unwrap().starts_with(reason), "{command}: {}", pool.last());
    }
    assert!(pool.run("cargo build").1.contains("cargo build"), "not a check");
}

#[test]
fn a_suite_the_settings_list_is_refused_at_its_first_start_and_a_single_test_runs() {
    let pool = Pool::new("suites", "mode = \"refuse\"\nheavy = [\"cargo test\", \"pytest\", \"shoot *\"]");
    std::fs::write(pool.0.join("app/.loadgate.toml"), "").unwrap();
    assert!(pool.refused("cargo test --all").contains("pool run -- cargo test --all\n"));
    pool.runs("cargo test one_name");
    // Its cost before does not count: one cheap run with a named reason.
    pool.runs("LOADGATE_HERE=missing cargo test");
    pool.refused("cargo test");
    assert!(pool.refused("cd .. && cargo test").contains("in no git working tree"));
}

/// A user's startup files often put a directory in front of the PATH again.
#[test]
fn a_new_shell_keeps_the_stand_ins_and_the_users_startup_files() {
    let pool = Pool::new("shells", "mode = \"refuse\"\nheavy = [\"cargo test\", \"pytest\"]");
    std::fs::write(pool.0.join("app/.loadgate.toml"), "").unwrap();
    let first = format!("PATH={}:$PATH; export MODE=mine\n", pool.0.join("bin").display());
    for file in [".zshenv", ".zprofile", ".bash_profile"] {
        std::fs::write(pool.0.join(file), &first).unwrap();
    }
    for shell in ["bash -c", "bash -lc", "zsh -c", "zsh -lc"] {
        if Command::new(shell.split(' ').next().unwrap()).arg("--version").output().is_err() {
            continue;
        }
        pool.refused(&format!("{shell} 'cargo test'"));
        pool.refused(&format!("{shell} '{shell} \"cargo test --all\"'"));
        // Another name for each shell: here a second run of the same words is heavy.
        let single = pool.runs(&format!("{shell} 'cargo test {}'", shell.replace(' ', "_")));
        assert!(single.contains("mode=mine") || shell == "bash -c", "{shell} did not read the user's file: {single}");
    }
    // A virtual environment goes before the stand-ins too.
    std::fs::write(pool.0.join("app/.venv/bin/activate"), "PATH=$PWD/.venv/bin:$PATH\n").unwrap();
    pool.refused(". .venv/bin/activate && pytest -q");
    pool.runs(". .venv/bin/activate && pytest -q one.py");
}

/// Programs that fetch or choose the tool they run.
#[test]
fn a_suite_behind_a_runner_is_refused() {
    let pool = Pool::new("runners", "mode = \"refuse\"\nheavy = [\"pytest\", \"tsc *\"]");
    std::fs::write(pool.0.join("app/.loadgate.toml"), "").unwrap();
    for command in ["uv run pytest", "uv run --extra dev pytest -q", "uv run python -m pytest", "uvx pytest", "npx tsc --noEmit", "npx --yes tsc -b", "npm exec -- tsc", "pnpm exec tsc"] {
        pool.refused(&format!("'{BINARY}' offload run -- {command}"));
    }
}

#[test]
fn heavy_jobs_with_a_named_reason_run_one_at_a_time() {
    let pool = Pool::new("turns", "mode = \"refuse\"\nheavy = [\"cargo test\"]");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| pool.runs("SLEEP=2 LOADGATE_HERE=missing cargo test"));
        std::thread::sleep(std::time::Duration::from_millis(900));
        let single = std::time::Instant::now();
        pool.run("LOADGATE_HERE=missing cargo fmt");
        assert!(single.elapsed().as_secs_f64() < 1.0, "only heavy jobs wait");
        let second = pool.runs("LOADGATE_HERE=missing cargo test --all");
        assert!(second.contains("waiting for another heavy job"), "{second}");
        assert!(!first.join().unwrap().contains("waiting for another"));
    });
}

#[test]
fn a_project_without_the_pool_file_is_refused_from_the_day_on() {
    for (day, refused) in [("2999-01-31", false), ("2020-01-31", true)] {
        let pool = Pool::new(&format!("marker-{day}"), &format!("mode = \"refuse\"\nmarker_needed_from = \"{day}\""));
        std::fs::remove_file(pool.0.join("app/pool.toml")).unwrap();
        let output = if refused { pool.refused("cargo test") } else { pool.runs("cargo test") };
        assert!(output.contains("this project has no pool.toml"), "{output}");
    }
}

#[test]
fn what_needs_the_screen_starts_when_the_game_has_ended() {
    let pool = Pool::refusing("game");
    let game = pool.0.join("game");
    for command in ["cargo test gpu_blur", "shoot main", "LOADGATE_HERE=display tools/all"] {
        std::fs::write(&game, "").unwrap();
        let (output, ended) = std::thread::scope(|scope| {
            let job = scope.spawn(|| pool.runs(command));
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let waiting = !job.is_finished();
            std::fs::remove_file(&game).unwrap();
            (job.join().unwrap(), waiting)
        });
        assert!(ended, "{command} did not wait: {output}");
        let at = |text: &str| output.find(text).unwrap_or_else(|| panic!("{command}: {output}"));
        assert!(at("waiting for the game") < at("the game has ended") && at("the game has ended") < at(" in app"), "{output}");
    }

    let pool = Pool::new("long-game", "mode = \"refuse\"\ngame_wait_seconds = 0.5");
    std::fs::write(pool.0.join("game"), "").unwrap();
    assert!(pool.refused("shoot main").contains("a game still runs"));
    // A whole command that names the reason does not begin at all.
    let (code, output) = pool.run("echo begun; LOADGATE_HERE=display ./own-viewer");
    assert!(code == Some(75) && !output.contains("begun"), "{output}");
    pool.runs("LOADGATE_HERE=missing cargo test");
}

#[test]
fn the_real_program_runs_whatever_is_wrong_with_loadgate() {
    let pool = Pool::refusing("broken");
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
        (output.status.code(), String::from_utf8_lossy(&output.stdout).contains("cargo test in app"))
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
