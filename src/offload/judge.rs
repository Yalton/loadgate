//! Whether one check command could run on another host: its words, what it
//! costs, the files it needs, and whether a host is free.

use super::costs::{self, Costs};
use crate::config::{Config, Offload};
use crate::ledger::{self, Ledger};
use crate::probe;
use crate::seed::{Rules, Source, MEASURED_RUNS};
use crate::signature::{self, Exempt, Segment};
use crate::slices::{builds::listed_as, matches, reserve::quote};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// One check command of a working tree that is set up for offloading.
pub struct Work<'a> {
    pub signature: &'a str,
    /// The words as they were given here.
    pub argv: &'a [String],
    pub dir: &'a Path,
    /// The top of the working tree.
    pub top: &'a Path,
    pub rules: &'a Rules,
}

/// What a decision is made from, besides the command.
pub struct Context<'a> {
    pub config: &'a Config,
    pub ledger: &'a Ledger,
    pub costs: &'a Costs,
}

/// The top of the working tree `dir` is in: a linked worktree's own
/// directory, not the main one's.
pub fn tree_top(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|ancestor| ancestor.join(".git").exists())
}

/// Whether a command is on the user's list of check commands or the
/// repository's. `argv` is None when its words are not known.
pub fn is_listed(signature: &str, argv: Option<&[String]>, settings: &Offload, rules: &Rules) -> bool {
    settings.commands.iter().chain(&rules.travel.commands).any(|listed| {
        let (options, words): (Vec<&str>, Vec<&str>) = listed.split_whitespace().partition(|word| word.starts_with('-'));
        listed_as(signature, &words.join(" "))
            && argv.is_none_or(|argv| options.iter().all(|option| argv.iter().any(|word| word == option)))
    })
}

impl Work<'_> {
    pub fn root(&self) -> String {
        signature::repository_root(self.top).unwrap_or_default().to_string_lossy().into_owned()
    }

    /// The words as another machine can run them, in the same directory of
    /// its copy: without the variables that only concern this machine, with a
    /// program both have by its name, and paths in the tree relative.
    pub fn remote_words(&self, settings: &Offload) -> Vec<String> {
        let mut in_front = true;
        let mut words = Vec::new();
        for word in self.argv {
            if in_front {
                match word.split_once('=') {
                    Some((name, _)) if is_local(name, settings, self.rules) => continue,
                    Some(_) => {}
                    None if word == "env" => {}
                    None => {
                        in_front = false;
                        words.push(self.bare_name(word, settings).unwrap_or_else(|| self.relative(word)));
                        continue;
                    }
                }
            }
            words.push(self.relative(word));
        }
        words
    }

    /// `/usr/bin/cargo` is `cargo` when `/usr/bin` is a directory whose
    /// programs the other host has too.
    fn bare_name(&self, program: &str, settings: &Offload) -> Option<String> {
        if !program.contains('/') {
            return None;
        }
        let path = signature::clean(&self.dir.join(program));
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        let mut directories = settings
            .program_directories
            .iter()
            .map(|directory| directory.strip_prefix("~/").map_or(PathBuf::from(directory), |rest| home.join(rest)))
            .chain(self.rules.travel.program_directories.iter().map(|directory| self.top.join(directory)));
        let parent = path.parent()?;
        directories.any(|directory| directory == parent).then(|| path.file_name())?.map(|name| name.to_string_lossy().into_owned())
    }

    /// The word with an absolute path into the working tree, alone or after
    /// a `=`, written from the directory the command runs in.
    pub fn relative(&self, word: &str) -> String {
        let (head, path) = match word.find("=/") {
            Some(at) => word.split_at(at + 1),
            None => ("", word),
        };
        let Some(inside) = Path::new(path).strip_prefix(self.top).ok().filter(|_| path.starts_with('/')) else {
            return word.to_string();
        };
        let mut from = self.dir;
        let mut climbed = PathBuf::new();
        while !self.top.join(inside).starts_with(from) && from != self.top {
            climbed.push("..");
            from = from.parent().unwrap_or(self.top);
        }
        let rest = self.top.join(inside).strip_prefix(from).map(Path::to_path_buf).unwrap_or_default();
        let relative = climbed.join(rest);
        let text = if relative.as_os_str().is_empty() { ".".to_string() } else { relative.to_string_lossy().into_owned() };
        format!("{head}{text}")
    }

    /// Ok says why the command is worth sending and its result can be the
    /// same there; Err why it stays here. Looks at nothing but the command and
    /// its repository.
    pub fn fit(&self, context: &Context) -> Result<String, String> {
        let settings = &context.config.offload;
        let argv = self.remote_words(settings);
        let mut never = settings.never_words.iter().chain(&self.rules.travel.never_words);
        if let Some((word, _)) = never.find_map(|never| argv.iter().find(|word| is_never(word, never)).map(|word| (word, never))) {
            return Err(format!("a word on the never list: {word}"));
        }
        if let Some(word) = argv.iter().find(|word| leaves_tree(word, self.dir, self.top)) {
            return Err(format!("a path outside the working tree or tied to this machine: {word}"));
        }
        let why = self.expected_heavy(&argv, context)?;
        // The checks that run git come last: few commands get here.
        if uses_ignored(&argv, self.dir) {
            return Err("it uses a file git ignores, which would not be copied".to_string());
        }
        match secret(self.top, &settings.secret_files) {
            Ok(None) => Ok(why),
            Ok(Some(file)) => Err(format!("an untracked file may hold a secret: {file}")),
            Err(()) => Err("the untracked files could not be listed".to_string()),
        }
    }

    /// Why the command is expected to cost at least `min_cpu_seconds`, or
    /// why not. The repository's own lists come first, then the runs of the
    /// very same words, then those of its signature once there are enough. The
    /// compiled-in list is not enough: a small filtered test would be sent on
    /// its word.
    fn expected_heavy(&self, argv: &[String], context: &Context) -> Result<String, String> {
        let root = self.root();
        let entry = context.ledger.find(Some(root.as_str()).filter(|root| !root.is_empty()), self.signature);
        let class = self.rules.classify(self.signature, entry, context.config);
        let (median, runs, of) = match (class, context.costs.median(&root, &quote(argv))) {
            (Some((ledger::Class::Light, Source::Repository)), _) => return Err("listed as light".to_string()),
            (Some((_, Source::Repository)), known) if known.is_none_or(|(_, runs)| runs < MEASURED_RUNS) => return Ok("listed as heavy".to_string()),
            (_, Some((median, runs))) => (median, runs, "of these words"),
            (Some((_, Source::Measured)), None) => {
                let cpu: Vec<f64> = entry.iter().flat_map(|entry| &entry.runs).map(|run| run.cpu).collect();
                let runs = cpu.len();
                (costs::median(cpu).unwrap_or(0.0), runs, "of its kind")
            }
            (Some((_, Source::Seed)), None) => return Err("not measured often enough yet".to_string()),
            (Some((_, Source::Repository)) | None, None) => return Err("never measured and on no list".to_string()),
        };
        let text = format!("median of {runs} runs {of} is {median:.0} CPU s");
        if median >= context.config.offload.min_cpu_seconds { Ok(text) } else { Err(format!("light: {text}")) }
    }
}

/// Whether a variable only says how to run on this machine.
pub fn is_local(name: &str, settings: &Offload, rules: &Rules) -> bool {
    settings.local_variables.iter().any(|local| local == name)
        && !rules.travel.variables.iter().any(|pattern| matches(pattern, name))
}

fn is_never(word: &str, never: &str) -> bool {
    if never.starts_with('-') {
        return word == never || word.strip_prefix(never).is_some_and(|rest| rest.starts_with('='));
    }
    word.split(|c: char| !c.is_alphanumeric()).any(|part| part.eq_ignore_ascii_case(never))
}

/// Whether a word, or a value after `=` in it, is an absolute path or leads
/// out of the tree through `..`.
pub fn leaves_tree(word: &str, dir: &Path, top: &Path) -> bool {
    std::iter::once(word).chain(word.match_indices('=').map(|(at, _)| &word[at + 1..])).any(|piece| {
        let climbs = Path::new(piece).components().any(|part| part == Component::ParentDir);
        (piece.starts_with('/') && piece != "/dev/null")
            || (climbs && !signature::clean(&dir.join(piece)).starts_with(top))
    })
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
pub fn secret(top: &Path, patterns: &[String]) -> Result<Option<String>, ()> {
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
pub fn free_host(settings: &Offload, dir: &Path) -> Result<String, String> {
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
        let _ = ledger::replace(&file, &text);
    }
    passed
}

/// Whether commands run in `dir` are sent, not only recorded.
pub fn sends_from(dir: &Path, settings: &Offload) -> bool {
    let root = signature::repository_root(dir);
    let name = root.as_deref().and_then(Path::file_name).map(|name| name.to_string_lossy());
    name.is_some_and(|name| settings.projects.iter().any(|pattern| matches(pattern, &name)))
}

/// One check command found in the text of a command, without running it.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub signature: String,
    /// The directory it runs in, when that is known.
    pub dir: PathBuf,
    /// It is the only costly part of its command, so the command's cost is
    /// its own.
    pub alone: bool,
    /// Its words for the other host, as one text.
    pub words: Option<String>,
    pub verdict: Result<String, String>,
}

/// Judge every check command in `command`, started in `cwd`, from its text.
/// Used to work past runs out again.
pub fn from_text(command: &str, cwd: &Path, context: &Context) -> Vec<Judged> {
    let settings = &context.config.offload;
    let options = signature::Options {
        offload_command: context.config.offload_command.clone(),
        extra_trivial: Vec::new(),
        root: signature::repository_root(cwd),
    };
    let analysis = signature::analyze(command, &options);
    if !analysis.parsed {
        return Vec::new();
    }
    let mut judged = Vec::new();
    for segment in &analysis.segments {
        if !matches!(segment.exempt, None | Some(Exempt::LocalOverride)) {
            continue;
        }
        let dir = segment_dir(cwd, segment);
        let Some(top) = tree_top(&dir).filter(|top| top.join(&settings.marker).is_file()) else { continue };
        let rules = Rules::load(Some(top));
        let argv = segment.place.as_ref().ok().map(|place| &place.argv[..]);
        if !is_listed(&segment.signature, argv, settings, &rules) {
            continue;
        }
        let work = Work { signature: &segment.signature, argv: argv.unwrap_or_default(), dir: &dir, top, rules: &rules };
        judged.push(Judged {
            signature: segment.signature.clone(),
            alone: analysis.segments.len() == 1,
            words: argv.map(|_| quote(&work.remote_words(settings))),
            verdict: text_verdict(segment, &work, context),
            dir: dir.clone(),
        });
    }
    judged
}

fn segment_dir(cwd: &Path, segment: &Segment) -> PathBuf {
    let mut dir = cwd.to_path_buf();
    for target in segment.place.iter().flat_map(|place| &place.directories) {
        dir = signature::clean(&dir.join(target));
    }
    dir
}

fn text_verdict(segment: &Segment, work: &Work, context: &Context) -> Result<String, String> {
    if segment.exempt == Some(Exempt::LocalOverride) {
        return Err("LOADGATE=local".to_string());
    }
    let place = segment.place.as_ref().map_err(|reason| reason.to_string())?;
    if let Some(name) = place.exports.iter().find(|name| !is_local(name, &context.config.offload, work.rules)) {
        return Err(format!("the command changes the shell's environment first: {name}"));
    }
    work.fit(context)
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
            from_text(command, &self.0, &Context { config: &config, ledger: &ledger, costs: &Costs::default() })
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
            &format!("cargo test --config={}/sub/x.toml", repository.0.display()),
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
        assert!(!picked("cargo test", &[]), "on the seed list only");
        assert!(!picked("pytest", &[]), "nothing known");
        assert!(!picked("cargo test", &[5.0, 5.0, 900.0]), "one big run among small ones");
        assert!(picked("cargo test", &[5.0, 200.0, 900.0]));
        std::fs::write(repository.0.join(".loadgate.toml"), "light = [\"cargo test\"]\n").unwrap();
        assert!(!picked("cargo test", &[900.0; 8]));
        std::fs::write(repository.0.join(".loadgate.toml"), "heavy = [\"cargo test\"]\n").unwrap();
        assert!(picked("cargo test", &[]));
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

    #[test]
    fn the_words_for_another_host_name_nothing_of_this_one() {
        let rules = Rules::with_repository_text(
            "[offload]\nprogram_directories = [\".venv/bin\"]\nvariables = [\"RUST_TEST_*\"]\ncommands = [\"tools/check\"]\n",
        )
        .unwrap();
        let words = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
            let work = Work { signature: "x", argv: &argv, dir: Path::new("/w/app/a/b"), top: Path::new("/w/app"), rules: &rules };
            work.remote_words(&Offload::default()).join(" ")
        };
        assert_eq!(words(&["../../.venv/bin/pytest", "/w/app/a/t.py", "/w/app/c"]), "pytest ../t.py ../../c");
        assert_eq!(words(&["/w/app/tools/check", "--in=/w/app/a/b", "/w/application"]), "../../tools/check --in=. /w/application");
        assert_eq!(words(&["env", "RUST_TEST_THREADS=2", "MAKEFLAGS=-j", "cargo", "test"]), "env RUST_TEST_THREADS=2 cargo test");
        assert!(is_listed("tools/check", None, &Offload::default(), &rules));
    }

    #[test]
    fn runs_of_the_same_words_say_more_than_runs_of_the_same_kind() {
        let repository = Repository::new("words");
        let rules = Rules::default();
        let config = Config::defaults(16);
        let mut costs = Costs::default();
        costs.add(&repository.0.to_string_lossy(), "cargo test -p big", 1.0, 700.0);
        let ledger = Ledger::default();
        let picked = |words: &str| {
            let argv: Vec<String> = words.split(' ').map(str::to_string).collect();
            let work = Work { signature: "cargo test", argv: &argv, dir: &repository.0, top: &repository.0, rules: &rules };
            work.fit(&Context { config: &config, ledger: &ledger, costs: &costs }).is_ok()
        };
        assert!(picked("cargo test -p big"));
        assert!(!picked("cargo test -p small"));
    }
}
