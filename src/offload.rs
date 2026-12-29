//! Which check commands (tests, lints, format checks) could run on a free
//! host instead of this machine. Record-only: the answer is written to
//! `offload.log` and every command runs here as before. See docs/design.md
//! section "Offload".
//!
//! Which files mark a repository as set up, which commands count and how a
//! free host is found all come from the `[offload]` table; nothing about a
//! particular pool is known here.

use crate::config::{Config, Offload};
use crate::ledger::{self, Ledger};
use crate::meter::Cost;
use crate::probe;
use crate::seed::{Rules, Source};
use crate::signature::{self, Exempt, Segment};
use crate::slices::{builds::listed_as, matches};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod log;

/// One check command in a repository that is set up for offloading.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub signature: String,
    /// The directory it runs in, when that is known.
    pub dir: PathBuf,
    /// It is the only costly part of its command, so the command's cost is
    /// its own.
    pub alone: bool,
    /// Why it could be sent, or why it runs here.
    pub verdict: Result<String, String>,
}

/// What a decision is made from, besides the command.
pub struct Context<'a> {
    pub config: &'a Config,
    pub ledger: &'a Ledger,
    /// Where the command was started.
    pub cwd: &'a Path,
}

/// The top of the working tree `dir` is in: a linked worktree's own
/// directory, not the main one's.
fn tree_top(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|ancestor| ancestor.join(".git").exists())
}

/// Judge every check command in `command`. Empty for the great majority of
/// commands: no check command, or a repository that is not set up.
pub fn judge(command: &str, context: &Context) -> Vec<Judged> {
    let settings = &context.config.offload;
    let root = signature::repository_root(context.cwd);
    let options = signature::Options {
        offload_command: context.config.offload_command.clone(),
        extra_trivial: Vec::new(),
        root: root.clone(),
    };
    let analysis = signature::analyze(command, &options);
    if !analysis.parsed {
        return Vec::new();
    }
    analysis
        .segments
        .iter()
        .filter(|segment| matches!(segment.exempt, None | Some(Exempt::LocalOverride)))
        .filter(|segment| settings.commands.iter().any(|listed| is_check(segment, listed)))
        .filter_map(|segment| {
            let dir = segment_dir(context.cwd, segment);
            let top = tree_top(&dir)?;
            if !top.join(&settings.marker).is_file() {
                return None;
            }
            let verdict = verdict(segment, &dir, top, context);
            let alone = analysis.segments.len() == 1;
            Some(Judged { signature: segment.signature.clone(), dir, alone, verdict })
        })
        .collect()
}

fn is_check(segment: &Segment, listed: &str) -> bool {
    let (options, words): (Vec<&str>, Vec<&str>) = listed.split_whitespace().partition(|word| word.starts_with('-'));
    listed_as(&segment.signature, &words.join(" "))
        && options.iter().all(|option| match &segment.place {
            Ok(place) => place.argv.iter().any(|word| word == option),
            // The signature alone does not say; the verdict gives the reason.
            Err(_) => true,
        })
}

fn segment_dir(cwd: &Path, segment: &Segment) -> PathBuf {
    let mut dir = cwd.to_path_buf();
    for target in segment.place.iter().flat_map(|place| &place.directories) {
        dir = signature::clean(&dir.join(target));
    }
    dir
}

fn verdict(segment: &Segment, dir: &Path, top: &Path, context: &Context) -> Result<String, String> {
    let settings = &context.config.offload;
    if segment.exempt == Some(Exempt::LocalOverride) {
        return Err("LOADGATE=local".to_string());
    }
    let place = segment.place.as_ref().map_err(|reason| reason.to_string())?;
    if let Some(name) = place.exports.iter().find(|name| !settings.local_variables.contains(name)) {
        return Err(format!("the command changes the shell's environment first: {name}"));
    }
    let argv = portable(&place.argv, settings);
    if let Some(word) = argv.iter().find(|word| settings.never_words.iter().any(|never| is_never(word, never))) {
        return Err(format!("a word on the never list: {word}"));
    }
    if let Some(word) = argv.iter().find(|word| leaves_tree(word, dir, top)) {
        return Err(format!("a path outside the working tree or tied to this machine: {word}"));
    }
    let why = expected_heavy(&segment.signature, top, context)?;
    // The checks that run git come last: few commands get here.
    if uses_ignored(&argv, dir) {
        return Err("it uses a file git ignores, which would not be copied".to_string());
    }
    match secret(top, &settings.secret_files) {
        Ok(None) => Ok(why),
        Ok(Some(file)) => Err(format!("the untracked file {file} may hold a secret")),
        Err(()) => Err("the untracked files could not be listed".to_string()),
    }
}

/// The words as another machine can run them: without the variables that
/// only concern this one, and with a program from `program_directories` by its
/// name.
fn portable(argv: &[String], settings: &Offload) -> Vec<String> {
    let mut in_front = true;
    let mut words = Vec::new();
    for word in argv {
        if in_front {
            match word.split_once('=') {
                Some((name, _)) if settings.local_variables.iter().any(|local| local == name) => continue,
                Some(_) => {}
                None if word == "env" => {}
                None => {
                    in_front = false;
                    words.push(bare_name(word, &settings.program_directories).unwrap_or_else(|| word.clone()));
                    continue;
                }
            }
        }
        words.push(word.clone());
    }
    words
}

/// `/usr/bin/cargo` is `cargo` when `/usr/bin` is one of `directories`.
fn bare_name(program: &str, directories: &[String]) -> Option<String> {
    let path = Path::new(program);
    let home = std::env::var("HOME").unwrap_or_default();
    let listed = |directory: &String| match directory.strip_prefix("~/") {
        Some(rest) => path.parent() == Some(&Path::new(&home).join(rest)),
        None => path.parent() == Some(Path::new(directory)),
    };
    let name = path.file_name()?;
    directories.iter().any(listed).then(|| name.to_string_lossy().into_owned())
}

fn is_never(word: &str, never: &str) -> bool {
    if never.starts_with('-') {
        return word == never || word.strip_prefix(never).is_some_and(|rest| rest.starts_with('='));
    }
    word.split(|c: char| !c.is_alphanumeric()).any(|part| part.eq_ignore_ascii_case(never))
}

/// Whether a word, or a value after `=` in it, is an absolute path or leads
/// out of the tree through `..`.
fn leaves_tree(word: &str, dir: &Path, top: &Path) -> bool {
    std::iter::once(word).chain(word.match_indices('=').map(|(at, _)| &word[at + 1..])).any(|piece| {
        let climbs = Path::new(piece).components().any(|part| part == std::path::Component::ParentDir);
        (piece.starts_with('/') && piece != "/dev/null")
            || (climbs && !signature::clean(&dir.join(piece)).starts_with(top))
    })
}

/// Why the command is expected to cost at least `min_cpu_seconds`, or why
/// not. A list (seeds, the repository's file) decides until there are
/// enough measurements, then the median of the kept runs does. The gate's
/// class is not used for that: it asks for several cores at once, which a
/// command held back by the shared limit does not reach.
fn expected_heavy(signature: &str, top: &Path, context: &Context) -> Result<String, String> {
    let root = signature::repository_root(top);
    let root_text = root.as_deref().map(|root| root.to_string_lossy().into_owned());
    let entry = context.ledger.find(root_text.as_deref(), signature);
    let rules = Rules::load(Some(top));
    match rules.classify(signature, entry, context.config) {
        None => Err("never measured and on no list".to_string()),
        Some((class, Source::Repository | Source::Seed)) => {
            if class == ledger::Class::Light {
                Err("listed as light".to_string())
            } else {
                Ok("listed as heavy".to_string())
            }
        }
        Some((_, Source::Measured)) => {
            let mut cpu: Vec<f64> = entry.iter().flat_map(|entry| &entry.runs).map(|run| run.cpu).collect();
            cpu.sort_by(f64::total_cmp);
            let median = cpu.get(cpu.len() / 2).copied().unwrap_or(0.0);
            let text = format!("median of {} runs is {median:.0} CPU s", cpu.len());
            if median >= context.config.offload.min_cpu_seconds { Ok(text) } else { Err(format!("light: {text}")) }
        }
    }
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).stdin(Stdio::null()).stderr(Stdio::null());
    command
}

/// Whether the program or an argument is a file that git ignores.
fn uses_ignored(argv: &[String], dir: &Path) -> bool {
    let files: Vec<&String> =
        argv.iter().filter(|word| !word.starts_with('-') && dir.join(word).exists()).collect();
    if files.is_empty() {
        return false;
    }
    let status = git(dir).args(["check-ignore", "-q", "--"]).args(files).stdout(Stdio::null()).status();
    // 1 means none is ignored; an error is no proof of that.
    !matches!(status.map(|status| status.code()), Ok(Some(1)))
}

/// The first untracked file, not ignored, whose name looks like a secret.
fn secret(top: &Path, patterns: &[String]) -> Result<Option<String>, ()> {
    let output = git(top).args(["ls-files", "-z", "-o", "--exclude-standard"]).output().map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .split('\0')
        .find(|file| {
            let name = file.rsplit('/').next().unwrap_or(file).to_lowercase();
            !name.is_empty() && patterns.iter().any(|pattern| matches(pattern, &name))
        })
        .map(str::to_string))
}

/// Ask the configured commands for a free host; Err says why there is none.
fn free_host(settings: &Offload, dir: &Path) -> Result<String, String> {
    let limit = Duration::from_secs_f64(settings.command_seconds);
    if let Some(command) = &settings.extra_command {
        if !extra_passes(command, settings.extra_cache_seconds, dir, limit) {
            return Err("the extra check did not pass".to_string());
        }
    }
    let answer = probe::run(&settings.free_command, Some(dir), limit)
        .map_err(|reason| format!("the check for a free host failed: {reason}"))?;
    match (answer.code, answer.stdout.split_whitespace().last()) {
        (Some(0), Some(host)) => Ok(host.to_string()),
        _ => Err("no host is free".to_string()),
    }
}

/// The extra check, with its last answer kept in the state directory so
/// that many sessions do not ask at once.
fn extra_passes(command: &str, keep_seconds: f64, dir: &Path, limit: Duration) -> bool {
    let file = ledger::state_dir().map(|state| state.join("offload-extra.json"));
    let now = ledger::now();
    let kept = file
        .as_ref()
        .and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|text| serde_json::from_str::<(f64, String, bool)>(&text).ok())
        .filter(|(t, asked, _)| asked == command && (0.0..keep_seconds).contains(&(now - t)));
    if let Some((_, _, passed)) = kept {
        return passed;
    }
    let passed = probe::run(command, Some(dir), limit).is_ok_and(|answer| answer.code == Some(0));
    if let (Some(file), Ok(text)) = (file, serde_json::to_string(&(now, command, passed))) {
        // Written aside and renamed, so a reader never sees half of it.
        let aside = file.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&aside, text).and_then(|()| std::fs::rename(&aside, &file)).is_err() {
            let _ = std::fs::remove_file(&aside);
        }
    }
    passed
}

type Findings = Vec<(Judged, Option<Result<String, String>>)>;

/// The meter's observer: in record mode, look at the command while it runs
/// and log the decision with the cost.
pub fn observe(command: &str, cwd: Option<PathBuf>) -> Box<dyn FnOnce(Cost)> {
    let watch = Watch::start(command, cwd);
    Box::new(move |cost| watch.finish(cost))
}

/// Works out, beside a running command, whether it would have been sent.
/// The command neither waits for it nor learns of it.
struct Watch {
    command: String,
    cwd: PathBuf,
    findings: Arc<Mutex<Findings>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    fn start(command: &str, cwd: Option<PathBuf>) -> Watch {
        let findings = Arc::new(Mutex::new(Findings::new()));
        let cwd = cwd.unwrap_or_default();
        let thread = {
            let (command, cwd, findings) = (command.to_string(), cwd.clone(), findings.clone());
            std::thread::Builder::new().spawn(move || look(&command, &cwd, &findings)).ok()
        };
        Watch { command: command.to_string(), cwd, findings, thread }
    }

    /// The command has ended: write down what was found, with its cost.
    fn finish(self, cost: Cost) {
        // A very short command can end before the look at it does.
        for _ in 0..20 {
            if self.thread.as_ref().is_none_or(|thread| thread.is_finished() || cost.wall > 1.0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let findings = match self.findings.lock() {
            Ok(mut findings) => std::mem::take(&mut *findings),
            Err(_) => return,
        };
        for (judged, host) in findings {
            let line = log::Line::new(&self.command, &self.cwd, judged, host, cost);
            log::append(&line);
        }
    }
}

fn look(command: &str, cwd: &Path, findings: &Mutex<Findings>) {
    let Ok(config) = Config::load() else { return };
    if !config.offload.record {
        return;
    }
    let ledger = ledger::state_dir().and_then(|dir| ledger::load(&dir)).unwrap_or_default();
    let judged = judge(command, &Context { config: &config, ledger: &ledger, cwd });
    let dir = judged.iter().find(|judged| judged.verdict.is_ok()).map(|judged| judged.dir.clone());
    if let Ok(mut findings) = findings.lock() {
        *findings = judged.into_iter().map(|judged| (judged, None)).collect();
    }
    let Some(dir) = dir else { return };
    let host = free_host(&config.offload, &dir);
    if let Ok(mut findings) = findings.lock() {
        for (judged, answer) in findings.iter_mut() {
            if judged.verdict.is_ok() {
                *answer = Some(host.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Entry, Run};

    /// A git repository with the marker file, removed when dropped.
    struct Repository(PathBuf);

    impl Repository {
        fn new(name: &str) -> Repository {
            let dir = std::env::temp_dir().join(format!("loadgate-offload-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("sub/tests")).unwrap();
            let dir = dir.canonicalize().unwrap();
            assert!(git(&dir).args(["init", "-q"]).status().unwrap().success());
            std::fs::write(dir.join("pool.toml"), "").unwrap();
            std::fs::write(dir.join(".gitignore"), "built/\n").unwrap();
            Repository(dir)
        }

        fn judge(&self, command: &str, cpu: &[f64]) -> Vec<Judged> {
            let mut config = Config::defaults(16);
            config.offload.marker = "pool.toml".to_string();
            let entry = |signature: &str| Entry {
                root: Some(self.0.to_string_lossy().into_owned()),
                signature: signature.to_string(),
                runs: cpu.iter().map(|&cpu| Run { t: 0.0, cpu, wall: cpu, memory: None }).collect(),
            };
            let entries = ["cargo test", "cargo fmt", "pytest"].map(entry).to_vec();
            let ledger = Ledger { entries, ..Ledger::default() };
            judge(command, &Context { config: &config, ledger: &ledger, cwd: &self.0 })
        }

        fn sent(&self, command: &str) -> bool {
            self.judge(command, &[300.0; 3]).iter().any(|judged| judged.verdict.is_ok())
        }
    }

    impl Drop for Repository {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn heavy_checks_of_a_marked_repository_are_picked() {
        let repository = Repository::new("picked");
        for command in [
            "cargo test",
            "cd sub && cargo test --test one 2>&1 | tail -5",
            "timeout 600 flock /tmp/build.lock env CARGO_TARGET_DIR=/var/tmp/t RUST_LOG=info /usr/bin/cargo test",
            "export PATH=/opt/x:$PATH && cargo test",
            "cargo fmt --all --check",
            "cd sub/tests && cargo test ../other",
        ] {
            assert!(repository.sent(command), "{command}: {:?}", repository.judge(command, &[300.0; 3]));
        }
        let judged = repository.judge("cd sub && cargo test; cargo build", &[300.0; 3]);
        assert_eq!(judged[0].dir, repository.0.join("sub"));
        assert!(!judged[0].alone);
    }

    #[test]
    fn commands_tied_to_this_machine_stay() {
        let repository = Repository::new("stay");
        std::fs::create_dir_all(repository.0.join("built")).unwrap();
        std::fs::write(repository.0.join("built/pytest"), "").unwrap();
        for command in [
            "LOADGATE=local cargo test",
            "loadgate reserve --cores 4 -- cargo test",
            "cargo build",
            "cargo fmt",
            "cargo test -- --ignored",
            "cargo test gpu_blur",
            "cargo test --manifest-path /srv/x/Cargo.toml",
            "cargo test --config=../../x.toml",
            "cd / && cargo test",
            "SECRET_DIR=/srv/keys cargo test",
            "export SEED=1; cargo test",
            "cargo test $FILTER",
            "cat list | cargo test",
            "pytest built/pytest",
        ] {
            assert!(!repository.sent(command), "{command}");
        }
        std::fs::remove_file(repository.0.join("pool.toml")).unwrap();
        assert_eq!(repository.judge("cargo test", &[300.0; 3]), []);
    }

    #[test]
    fn only_commands_expected_to_be_heavy_are_picked() {
        let repository = Repository::new("heavy");
        let picked = |command: &str, cpu: &[f64]| repository.judge(command, cpu)[0].verdict.is_ok();
        assert!(picked("cargo test", &[]), "on the seed list");
        assert!(!picked("pytest", &[]), "nothing known");
        assert!(!picked("cargo test", &[5.0, 5.0, 900.0]), "one big run among small ones");
        assert!(picked("cargo test", &[5.0, 200.0, 900.0]));
        std::fs::write(repository.0.join(".loadgate.toml"), "light = [\"cargo test\"]\n").unwrap();
        assert!(!picked("cargo test", &[900.0; 8]));
    }

    #[test]
    fn an_untracked_file_that_may_be_a_secret_keeps_the_command_here() {
        let repository = Repository::new("secret");
        std::fs::create_dir_all(repository.0.join("built")).unwrap();
        std::fs::write(repository.0.join("built/.env"), "").unwrap();
        assert!(repository.sent("cargo test"), "an ignored file is not copied");
        std::fs::write(repository.0.join("sub/Server.PEM"), "").unwrap();
        let verdict = repository.judge("cargo test", &[300.0; 3]).remove(0).verdict;
        assert!(verdict.unwrap_err().contains("sub/Server.PEM"));
    }

    #[test]
    fn a_free_host_needs_both_commands_to_agree() {
        let ask = |free: &str| {
            free_host(&Offload { free_command: free.to_string(), ..Offload::default() }, &std::env::temp_dir())
        };
        assert_eq!(ask("echo host: box-1"), Ok("box-1".to_string()));
        assert!(ask("echo box-1; exit 1").is_err());
        assert!(ask("true").is_err(), "no name");
    }
}
