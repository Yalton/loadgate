//! Where one segment of a command could be handed to another program, and
//! when it cannot.

use super::tokens::{tokenize, Token, Word};
use super::{analyze_segment, drop_options, drop_wrapper, is_assignment, program_name, Options, SegmentResult, KEYWORD_PREFIXES};

/// The words of the tool that `uv run`, `npx` and their like start; None when
/// they do something else. `rest`: the words after the runner.
pub fn behind_runner<'a, 'b>(runner: &str, rest: &'a [&'b Word]) -> Option<&'a [&'b Word]> {
    let (first, takes_value): (Option<&str>, &[&str]) = match runner {
        "uv" | "poetry" => (
            Some("run"),
            &["--with", "--python", "-p", "--project", "--directory", "--extra", "--group", "--with-requirements", "--env-file", "--package"],
        ),
        "npm" | "pnpm" => (Some("exec"), &["-p", "--package", "-w", "--workspace"]),
        _ => (None, &["-p", "--package", "-w", "--workspace", "--from", "--with", "--python"]),
    };
    let mut rest = match first {
        Some(word) if rest.first().is_some_and(|given| given.text == word) => &rest[1..],
        Some(_) => return None,
        None => rest,
    };
    drop_options(&mut rest, takes_value);
    (!rest.is_empty()).then_some(rest)
}

/// One segment that is a plain program call: every word is known without a
/// shell, so the same words can be run somewhere else, and a prefix put at
/// `at` hands exactly this segment, and nothing around it (pipes,
/// redirections, `cd`), to another program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Index of the segment's first character, after `if`, `timeout 60` and
    /// the like, counted in characters of the command text.
    pub at: usize,
    /// True when the text at `at` starts with `NAME=value`, which only a
    /// shell or `env` understands.
    pub assignments: bool,
    /// The words, with quotes removed.
    pub argv: Vec<String>,
    /// The `cd` targets passed on the way, in order.
    pub directories: Vec<String>,
    /// Names of the variables exported on the way.
    pub exports: Vec<String>,
}

/// What the trivial segments before a segment did to the shell it runs in.
#[derive(Default)]
pub struct Surroundings {
    directories: Vec<String>,
    exports: Vec<String>,
    /// Why a later segment depends on more than its own words.
    trouble: Option<&'static str>,
}

impl Surroundings {
    pub fn pass(&mut self, words: &[&Word]) {
        let mut words = words;
        while words.first().is_some_and(|word| word.plain && KEYWORD_PREFIXES.contains(&word.text.as_str())) {
            words = &words[1..];
        }
        let Some(first) = words.first() else { return };
        match (first.text.as_str(), &words[1..]) {
            ("cd", [target]) if target.literal && !target.grouped && target.text != "-" => {
                self.directories.push(expand_home(target))
            }
            ("cd" | "pushd" | "popd", _) => self.trouble = Some("its directory is not plain from the text"),
            ("export", exported) if exported.iter().all(|word| is_assignment(word) && !word.grouped) => {
                self.exports.extend(exported.iter().filter_map(|word| word.text.split('=').next()).map(str::to_string))
            }
            ("export" | "source" | "." | "unset" | "alias" | "set" | "read", _) => {
                self.trouble = Some("the command changes the shell's environment first")
            }
            _ => {}
        }
    }
}

/// Wrappers that stay where they are when the segment is handed to another
/// program: they limit or delay whatever they start.
const OUTER_WRAPPERS: &[&str] = &["nice", "timeout", "taskset", "stdbuf", "flock"];

pub fn place(command: &str, all_words: &[&Word], surroundings: &Surroundings) -> Result<Place, &'static str> {
    if let Some(trouble) = surroundings.trouble {
        return Err(trouble);
    }
    let mut words = all_words;
    while let Some(first) = words.first() {
        if first.plain && (KEYWORD_PREFIXES.contains(&first.text.as_str()) || first.text == "time") {
            words = &words[1..];
        } else if OUTER_WRAPPERS.contains(&first.text.as_str()) && drop_wrapper(&mut words) {
            continue;
        } else {
            break;
        }
    }
    let first = words.first().ok_or("it has no program")?;
    if words.iter().any(|word| !word.literal) {
        return Err("the shell would fill in part of it (a variable, a glob or ~)");
    }
    if all_words.iter().any(|word| word.reads) || piped_into(command, all_words[0].start) {
        return Err("it reads input from here");
    }
    let assignments = is_assignment(first);
    let program = words.iter().find(|word| !is_assignment(word)).ok_or("it has no program")?;
    if matches!(program.text.as_str(), "command" | "exec" | "nohup" | "setsid" | "builtin") || program.text.starts_with('-') {
        return Err("only this shell can start it");
    }
    Ok(Place {
        at: first.start,
        assignments,
        argv: words.iter().map(|word| expand_home(word)).collect(),
        directories: surroundings.directories.clone(),
        exports: surroundings.exports.clone(),
    })
}

/// The program one segment of a command starts, whatever its other words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub signature: String,
    /// Index of the program word's first character, in characters.
    pub at: usize,
    pub program: String,
    /// A `flock` in front of it holds a lock while it runs.
    pub locked: bool,
}

/// Wrappers that start the word after them, so that word can be another
/// program that starts the first one.
const STARTERS: &[&str] = &["nice", "timeout", "taskset", "stdbuf", "flock", "env", "nohup", "setsid", "command", "exec", "time"];

/// Every program call in `command`; none when it cannot be parsed with
/// confidence.
pub fn calls(command: &str, options: &Options) -> Vec<Call> {
    let mut calls = Vec::new();
    for segment in tokenize(command).unwrap_or_default().split(|token| *token == Token::Separator) {
        let words: Vec<&Word> =
            segment.iter().filter_map(|token| if let Token::Word(word) = token { Some(word) } else { None }).collect();
        let signature = match analyze_segment(&words, options) {
            SegmentResult::Trivial => continue,
            SegmentResult::Unsure => return Vec::new(),
            SegmentResult::Segment(segment) => segment.signature,
        };
        let (mut rest, mut locked) = (&words[..], false);
        while let Some(first) = rest.first() {
            let name = program_name(&first.text);
            if is_assignment(first) || (first.plain && KEYWORD_PREFIXES.contains(&name)) {
                rest = &rest[1..];
            } else if STARTERS.contains(&name) && drop_wrapper(&mut rest) {
                locked |= name == "flock";
            } else {
                break;
            }
        }
        if let Some(first) = rest.first().filter(|first| !first.text.starts_with('-')) {
            calls.push(Call { signature, at: first.start, program: first.text.clone(), locked });
        }
    }
    calls
}

/// The word with a leading, unquoted `~/` replaced as the shell does.
fn expand_home(word: &Word) -> String {
    match (word.text.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if word.plain => format!("{home}/{rest}"),
        _ => word.text.clone(),
    }
}

/// Whether the segment starting at character `start` follows a pipe.
fn piped_into(command: &str, start: usize) -> bool {
    let before: Vec<char> = command.chars().take(start).filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\\')).collect();
    match before.as_slice() {
        [.., '|', '|'] => false,
        [.., '|'] | [.., '|', '&'] => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{analyze, calls, Options};

    #[test]
    fn signature_calls_name_the_program_word_and_its_place() {
        let found = |command: &str| -> Vec<(String, String, bool)> {
            let text: Vec<char> = command.chars().collect();
            let word = |at: usize| text[at..].iter().take_while(|c| **c != ' ').collect::<String>();
            calls(command, &Options::default()).iter().map(|call| (call.signature.clone(), word(call.at), call.locked)).collect()
        };
        let one = |signature: &str, word: &str, locked: bool| vec![(signature.to_string(), word.to_string(), locked)];
        assert_eq!(found("cd é && A=1 .venv/bin/pytest $X | tail"), one("pytest", ".venv/bin/pytest", false));
        assert_eq!(found("env A=1 timeout 60 .venv/bin/python -m pytest -q"), one("pytest", ".venv/bin/python", false));
        assert_eq!(found("flock -w 5 /tmp/l ~/.cargo/bin/cargo test"), one("cargo test", "~/.cargo/bin/cargo", true));
        assert_eq!(found("\"$HOME/.cargo/bin/cargo\" test"), one("cargo test", "\"$HOME/.cargo/bin/cargo\"", false));
        for none in ["[ -x .venv/bin/pytest ]", "for x in .venv/bin/pytest; do echo; done", "cat <<E\n.venv/bin/pytest\nE\n",
            "case x in .venv/bin/pytest) ;; esac", "x=$(.venv/bin/pytest)", "echo '.venv/bin/pytest'"] {
            assert_eq!(found(none), [], "{none}");
        }
        // A list in parentheses starts nothing.
        assert!(found("a=(.venv/bin/pytest -q); echo").iter().all(|(_, word, _)| !word.contains("pytest")));
    }

    #[test]
    fn signature_place_is_where_a_prefix_hands_over_just_this_segment() {
        let place = |command: &str, index: usize| analyze(command, &Options::default()).segments[index].place.clone();
        let with_prefix = |command: &str, index: usize| {
            let at = place(command, index).unwrap().at;
            let head: String = command.chars().take(at).collect();
            let tail: String = command.chars().skip(at).collect();
            format!("{head}P {tail}")
        };
        assert_eq!(
            with_prefix("cd é/sub && cargo test 'a b' 2>&1 | tail -5", 0),
            "cd é/sub && P cargo test 'a b' 2>&1 | tail -5"
        );
        assert_eq!(with_prefix("cargo build; if timeout -k 5 60 cargo test; then echo ok; fi", 1),
            "cargo build; if timeout -k 5 60 P cargo test; then echo ok; fi");
        let first = place("cd é/sub && cargo test 'a b' > $OUT", 0).unwrap();
        assert_eq!(first.argv, ["cargo", "test", "a b"]);
        assert_eq!(first.directories, ["é/sub"]);
        assert!(!first.assignments);
        assert_eq!(place("export A=1 B=$X; cargo test", 0).unwrap().exports, ["A", "B"]);
        let home = std::env::var("HOME").unwrap();
        assert_eq!(place("~/bin/cargo test '~/x'", 0).unwrap().argv, [&format!("{home}/bin/cargo"), "test", "~/x"]);
        assert!(place("A=1 cargo test", 0).unwrap().assignments);
        assert_eq!(place("env A=1 cargo test", 0).unwrap().argv, ["env", "A=1", "cargo", "test"]);
    }

    #[test]
    fn signature_place_is_refused_when_the_words_alone_do_not_say_it_all() {
        for command in [
            "cargo test $FILTER",
            "cargo test \"$FILTER\"",
            "cargo test ~other/x",
            "cargo test tests/*.rs",
            "yes | cargo test",
            "cargo test < input",
            "cargo test <<EOF\nx\nEOF\n",
            "export A; cargo test",
            ". ./env.sh && cargo test",
            "cd $DIR && cargo test",
            "(cd sub; cargo build); cargo test",
            "nohup cargo test",
        ] {
            let analysis = analyze(command, &Options::default());
            let last = analysis.segments.last().unwrap();
            assert!(last.place.is_err(), "{command}: {:?}", last.place);
        }
        assert!(analyze("true || cargo test", &Options::default()).segments[0].place.is_ok());
    }
}
