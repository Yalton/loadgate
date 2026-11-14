//! Command signatures: "the same kind of command" across runs. See
//! docs/design.md section "Signatures".
//!
//! Everything here is a pure function of the command text, except
//! `repository_root`, which reads a few small files. No shell is run. When
//! the text cannot be parsed with confidence, the whole command becomes one
//! signature.

use std::path::{Path, PathBuf};

/// Why a segment is never denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exempt {
    /// Starts with the configured offload command.
    Offload,
    /// Runs `loadgate` itself.
    Loadgate,
    /// Runs `ssh`.
    Ssh,
    /// Carries the `LOADGATE=local` override.
    LocalOverride,
}

/// One non-trivial segment of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub signature: String,
    pub exempt: Option<Exempt>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    /// The non-trivial segments, in order.
    pub segments: Vec<Segment>,
    /// The whole command, normalised: the segment signatures joined by
    /// " + ". Measured cost is credited here when there is more than one
    /// non-trivial segment.
    pub whole: String,
    /// False when the text could not be parsed with confidence; `segments`
    /// then holds one entry for the whole command.
    pub parsed: bool,
    /// True when the text is one plain command: no `&&`, `;`, pipe, newline
    /// or grouping, and no leading `NAME=value`. Only such a command can be
    /// handed to another program by putting a prefix in front of it.
    pub simple: bool,
}

impl Analysis {
    /// True when the command has exactly one non-trivial segment. Only then
    /// is measured cost credited to that segment's signature.
    #[cfg(test)]
    pub fn single(&self) -> bool {
        self.segments.len() == 1
    }

    /// The signature measured cost is credited to; None when every segment
    /// is trivial.
    pub fn credit_target(&self) -> Option<&str> {
        match self.segments.len() {
            0 => None,
            1 => Some(&self.segments[0].signature),
            _ => Some(&self.whole),
        }
    }

    /// Set when every non-trivial segment is exempt, so the gate must allow
    /// the command whatever the ledger says. The reason is the first
    /// segment's.
    pub fn always_allowed(&self) -> Option<Exempt> {
        if self.segments.iter().all(|segment| segment.exempt.is_some()) {
            self.segments.first().and_then(|segment| segment.exempt)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The configured offload command, for example `vapula run --`.
    pub offload_command: Option<String>,
    /// Programs or signatures to treat as trivial, besides the built-in list.
    pub extra_trivial: Vec<String>,
    /// The repository root; an absolute program path under it is made
    /// relative, so `/repo/tools/validate` and `tools/validate` agree.
    pub root: Option<PathBuf>,
}

/// Programs that cost nothing worth recording, and the filters commonly put
/// after a pipe.
const TRIVIAL_PROGRAMS: &[&str] = &[
    "cd", "echo", "export", "sleep", "pwd", "true", "false", ":", "printf", "set", "unset",
    "source", ".", "wait", "exit", "test", "[", "ls", "cat", "head", "tail", "wc", "grep", "sed",
    "awk", "sort", "uniq", "tee", "cut", "tr", "less", "mkdir", "touch", "which", "date", "pushd",
    "popd", "read", "local", "return", "alias", "type", "basename", "dirname", "pgrep", "ps", "cp",
    "mv", "rm", "ln", "chmod", "stat", "break", "continue", "kill", "seq",
];

/// git subcommands that can cost real CPU. Every other git command is
/// bookkeeping and trivial.
const COSTLY_GIT: &[&str] = &[
    "clone", "gc", "fsck", "repack", "bisect", "lfs", "submodule", "filter-branch", "filter-repo",
    "prune",
];

/// Shell keywords that are followed by an ordinary command (`then cargo
/// test`); they are skipped like wrappers.
const KEYWORD_PREFIXES: &[&str] = &["do", "then", "else", "elif", "if", "while", "until", "{", "!"];

/// Shell keywords whose segment holds no command: a `for` header, or a word
/// that closes a block.
const KEYWORD_ONLY: &[&str] = &["for", "done", "fi", "}", "select", "foreach", "end"];

/// Compound commands this parser does not follow. A segment starting with
/// one makes the whole command a single signature.
const UNSUPPORTED_KEYWORDS: &[&str] = &["case", "esac", "function", "[[", "repeat", "coproc"];

/// Programs whose first two subcommand words identify the work.
const TWO_WORD_PROGRAMS: &[&str] = &[
    "npm", "pnpm", "yarn", "docker", "podman", "kubectl", "gh", "systemctl",
];

/// (program, first subcommand) pairs that take one more subcommand word.
const TWO_WORD_PAIRS: &[(&str, &str)] = &[("cargo", "nextest"), ("cargo", "xtask"), ("dotnet", "ef")];

/// Interpreters: the script they run identifies the work.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "bash", "sh", "zsh", "node", "ruby", "perl", "pwsh",
];

/// Options that are part of the signature when present, per program.
const SIGNATURE_OPTIONS: &[(&str, &[&str])] = &[
    ("godot", &["--headless"]),
    ("pytest", &["-n"]),
];

const MAX_UNPARSED_LENGTH: usize = 200;

pub fn analyze(command: &str, options: &Options) -> Analysis {
    match tokenize(command) {
        Some(tokens) => analyze_tokens(&tokens, options).unwrap_or_else(|| unparsed(command, options)),
        None => unparsed(command, options),
    }
}

// ---------------------------------------------------------------------------
// Tokeniser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(Word),
    Separator,
}

#[derive(Debug, Clone, PartialEq)]
struct Word {
    /// The word with quotes removed.
    text: String,
    /// False when any part was quoted or came from an expansion.
    plain: bool,
}

/// Split a command into words and separators (`&&`, `||`, `;`, `|`, `&`,
/// newline). Redirections and heredoc bodies are dropped. None means the
/// text uses something this tokeniser does not handle.
#[allow(unused_assignments)] // the end_word! macro resets state its last use does not read
fn tokenize(command: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = command.chars().collect();
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut in_word = false;
    let mut plain = true;
    let mut skip_next_word = false;
    let mut heredoc_next = None::<bool>; // Some(strip_tabs) while the delimiter word is awaited
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut i = 0;

    macro_rules! end_word {
        () => {
            if in_word {
                if let Some(strip_tabs) = heredoc_next.take() {
                    heredocs.push((text.clone(), strip_tabs));
                } else if skip_next_word {
                    skip_next_word = false;
                } else {
                    tokens.push(Token::Word(Word { text: text.clone(), plain }));
                }
                text.clear();
                in_word = false;
                plain = true;
            }
        };
    }

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\\' => match next {
                Some('\n') => i += 2,
                Some(escaped) => {
                    text.push(escaped);
                    in_word = true;
                    plain = false;
                    i += 2;
                }
                None => return None,
            },
            '\'' => {
                let close = (i + 1..chars.len()).find(|&j| chars[j] == '\'')?;
                text.extend(&chars[i + 1..close]);
                in_word = true;
                plain = false;
                i = close + 1;
            }
            '"' => {
                let close = skip_double_quote(&chars, i)?;
                text.extend(&chars[i + 1..close]);
                in_word = true;
                plain = false;
                i = close + 1;
            }
            '`' => {
                let close = (i + 1..chars.len()).find(|&j| chars[j] == '`' && chars[j - 1] != '\\')?;
                text.extend(&chars[i..=close]);
                in_word = true;
                plain = false;
                i = close + 1;
            }
            '$' if next == Some('(') || next == Some('{') => {
                let close = skip_group(&chars, i + 1)?;
                text.extend(&chars[i..=close]);
                in_word = true;
                plain = false;
                i = close + 1;
            }
            '$' => {
                text.push(c);
                in_word = true;
                plain = false;
                i += 1;
            }
            ' ' | '\t' => {
                end_word!();
                i += 1;
            }
            '\n' => {
                end_word!();
                if heredoc_next.is_some() {
                    return None;
                }
                i += 1;
                for (delimiter, strip_tabs) in heredocs.drain(..) {
                    i = skip_heredoc_body(&chars, i, &delimiter, strip_tabs)?;
                }
                tokens.push(Token::Separator);
            }
            '#' if !in_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ';' => {
                if next == Some(';') {
                    return None; // case statement
                }
                end_word!();
                tokens.push(Token::Separator);
                i += 1;
            }
            '|' => {
                end_word!();
                tokens.push(Token::Separator);
                i += if next == Some('|') || next == Some('&') { 2 } else { 1 };
            }
            '&' => {
                if next == Some('>') {
                    // `&>file` and `&>>file`
                    end_word!();
                    i += 2;
                    if chars.get(i) == Some(&'>') {
                        i += 1;
                    }
                    skip_next_word = true;
                } else {
                    end_word!();
                    tokens.push(Token::Separator);
                    i += if next == Some('&') { 2 } else { 1 };
                }
            }
            '>' | '<' => {
                if next == Some('(') {
                    return None; // process substitution
                }
                // A number directly before the operator is a file descriptor.
                if in_word && plain && text.chars().all(|d| d.is_ascii_digit()) {
                    text.clear();
                    in_word = false;
                }
                end_word!();
                i += 1;
                if c == '<' && chars.get(i) == Some(&'<') {
                    i += 1;
                    if chars.get(i) == Some(&'<') {
                        i += 1; // here-string: the next word is its text
                        skip_next_word = true;
                    } else {
                        let strip_tabs = chars.get(i) == Some(&'-');
                        if strip_tabs {
                            i += 1;
                        }
                        heredoc_next = Some(strip_tabs);
                    }
                } else {
                    if matches!(chars.get(i), Some('>') | Some('|')) {
                        i += 1;
                    }
                    if chars.get(i) == Some(&'&') {
                        i += 1;
                    }
                    skip_next_word = true;
                }
            }
            // `(cd sub && cargo test)`: a subshell groups ordinary commands.
            // Glued to a word it is a function definition, an array or a
            // glob qualifier, which this tokeniser does not follow.
            '(' if !in_word => {
                if next == Some('(') {
                    return None; // arithmetic: `((i++))`, `for ((...))`
                }
                tokens.push(Token::Separator);
                i += 1;
            }
            '(' => return None,
            ')' => {
                end_word!();
                tokens.push(Token::Separator);
                i += 1;
            }
            _ => {
                text.push(c);
                in_word = true;
                i += 1;
            }
        }
    }
    end_word!();
    if heredoc_next.is_some() || !heredocs.is_empty() {
        return None; // a heredoc with no body
    }
    Some(tokens)
}

/// Index of the `"` that closes the one at `open`.
fn skip_double_quote(chars: &[char], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return Some(i),
            '$' if matches!(chars.get(i + 1), Some('(') | Some('{')) => i = skip_group(chars, i + 1)? + 1,
            '`' => i = (i + 1..chars.len()).find(|&j| chars[j] == '`')? + 1,
            _ => i += 1,
        }
    }
    None
}

/// Index of the bracket that closes the `(` or `{` at `open`, skipping
/// quoted text and nested groups.
fn skip_group(chars: &[char], open: usize) -> Option<usize> {
    let (opening, closing) = if chars[open] == '(' { ('(', ')') } else { ('{', '}') };
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '\'' {
            i = (i + 1..chars.len()).find(|&j| chars[j] == '\'')? + 1;
            continue;
        }
        if c == '"' {
            i = skip_double_quote(chars, i)? + 1;
            continue;
        }
        if c == opening {
            depth += 1;
        } else if c == closing {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Index just past the heredoc body that starts at `start`.
fn skip_heredoc_body(chars: &[char], start: usize, delimiter: &str, strip_tabs: bool) -> Option<usize> {
    let mut line_start = start;
    while line_start < chars.len() {
        let line_end = (line_start..chars.len())
            .find(|&j| chars[j] == '\n')
            .unwrap_or(chars.len());
        let line: String = chars[line_start..line_end].iter().collect();
        let candidate = if strip_tabs { line.trim_start_matches('\t') } else { line.as_str() };
        let after = (line_end + 1).min(chars.len());
        if candidate == delimiter {
            return Some(after);
        }
        line_start = line_end + 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Segments
// ---------------------------------------------------------------------------

fn analyze_tokens(tokens: &[Token], options: &Options) -> Option<Analysis> {
    let mut segments = Vec::new();
    for words in tokens.split(|token| *token == Token::Separator) {
        let words: Vec<&Word> = words
            .iter()
            .map(|token| match token {
                Token::Word(word) => word,
                Token::Separator => unreachable!("split on separators"),
            })
            .collect();
        match analyze_segment(&words, options) {
            SegmentResult::Trivial => {}
            SegmentResult::Unsure => return None,
            SegmentResult::Segment(segment) => segments.push(segment),
        }
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in &segments {
        if parts.last() != Some(&segment.signature.as_str()) {
            parts.push(&segment.signature);
        }
    }
    let whole = parts.join(" + ");
    let simple = !tokens.contains(&Token::Separator)
        && matches!(tokens.first(), Some(Token::Word(first)) if !is_assignment(first));
    Some(Analysis { segments, whole, parsed: true, simple })
}

enum SegmentResult {
    Trivial,
    Unsure,
    Segment(Segment),
}

fn is_assignment(word: &Word) -> bool {
    let name_end = match word.text.find('=') {
        Some(index) if index > 0 => index,
        _ => return false,
    };
    let name = &word.text[..name_end];
    let mut name_chars = name.chars();
    name_chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name_chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Remove leading `NAME=value` words; report whether one was `LOADGATE=local`.
fn drop_assignments(words: &mut &[&Word]) -> bool {
    let mut local_override = false;
    while let Some(first) = words.first() {
        if !is_assignment(first) {
            break;
        }
        local_override |= first.text == "LOADGATE=local";
        *words = &words[1..];
    }
    local_override
}

/// Skip option words; an option in `takes_value` also consumes the next word.
fn drop_options(words: &mut &[&Word], takes_value: &[&str]) {
    while let Some(first) = words.first() {
        if !first.text.starts_with('-') || first.text == "-" {
            break;
        }
        let skip = if takes_value.contains(&first.text.as_str()) { 2 } else { 1 };
        *words = &words[skip.min(words.len())..];
    }
}

fn program_name(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

/// Remove wrappers that do not change what work is done. Returns false when
/// nothing was removed.
fn drop_wrapper(words: &mut &[&Word]) -> bool {
    let first = match words.first() {
        Some(first) => program_name(&first.text).to_string(),
        None => return false,
    };
    let mut rest = &words[1..];
    match first.as_str() {
        "nice" => drop_options(&mut rest, &["-n", "--adjustment"]),
        "timeout" => {
            drop_options(&mut rest, &["-s", "-k", "--signal", "--kill-after"]);
            if !rest.is_empty() {
                rest = &rest[1..]; // the duration
            }
        }
        "time" => drop_options(&mut rest, &["-f", "-o", "--format", "--output"]),
        "env" => loop {
            let before = rest.len();
            drop_options(&mut rest, &["-u", "-C", "-S", "--unset", "--chdir"]);
            if rest.first().is_some_and(|word| word.text == "-") {
                rest = &rest[1..];
            }
            drop_assignments(&mut rest);
            if rest.len() == before {
                break;
            }
        },
        "stdbuf" => drop_options(&mut rest, &["-i", "-o", "-e"]),
        "nohup" | "command" | "exec" | "setsid" => drop_options(&mut rest, &[]),
        "taskset" => {
            let before = rest;
            drop_options(&mut rest, &["-c", "--cpu-list"]);
            let options = &before[..before.len() - rest.len()];
            let has_list = options
                .iter()
                .any(|word| word.text.starts_with("-c") || word.text.starts_with("--cpu-list"));
            if !has_list && !rest.is_empty() {
                rest = &rest[1..]; // the CPU mask
            }
        }
        "uv" | "poetry" if rest.first().is_some_and(|word| word.text == "run") => {
            rest = &rest[1..];
            drop_options(&mut rest, &["--with", "--python", "-p", "--project", "--directory"]);
        }
        keyword if words[0].plain && KEYWORD_PREFIXES.contains(&keyword) => {}
        // `python -m pytest ...` is the module's work, not the interpreter's.
        "python" | "python3" if rest.first().is_some_and(|word| word.text == "-m") && rest.len() >= 2 => {
            rest = &rest[1..];
        }
        _ => return false,
    }
    *words = rest;
    true
}

fn is_subcommand_word(word: &Word) -> bool {
    let mut chars = word.text.chars();
    word.plain
        && word.text.len() <= 24
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn is_interpreter(program: &str) -> bool {
    INTERPRETERS.contains(&program)
        || program
            .strip_prefix("python3.")
            .is_some_and(|minor| !minor.is_empty() && minor.chars().all(|c| c.is_ascii_digit()))
}

/// `./tools/x` becomes `tools/x`; an absolute path becomes relative to the
/// repository root when it is inside it, and otherwise its last component.
fn normalize_path(text: &str, root: Option<&Path>) -> String {
    let mut text = text;
    while let Some(stripped) = text.strip_prefix("./") {
        text = stripped;
    }
    if text.starts_with('/') {
        if let Some(relative) = root.and_then(|root| Path::new(text).strip_prefix(root).ok()) {
            if let Some(relative) = relative.to_str().filter(|relative| !relative.is_empty()) {
                return relative.to_string();
            }
        }
        return program_name(text).to_string();
    }
    text.to_string()
}

fn exemption(words: &[&Word], options: &Options) -> Option<Exempt> {
    let first = words.first()?;
    if let Some(offload) = &options.offload_command {
        let mut expected: Vec<&str> = offload.split_whitespace().collect();
        if expected.last() == Some(&"--") {
            expected.pop();
        }
        if !expected.is_empty()
            && words.len() >= expected.len()
            && expected.iter().zip(words).all(|(want, have)| *want == have.text)
        {
            return Some(Exempt::Offload);
        }
    }
    match program_name(&first.text) {
        "loadgate" => Some(Exempt::Loadgate),
        "ssh" => Some(Exempt::Ssh),
        _ => None,
    }
}

fn analyze_segment(all_words: &[&Word], options: &Options) -> SegmentResult {
    let mut words = all_words;
    let mut local_override = drop_assignments(&mut words);
    while drop_wrapper(&mut words) {
        local_override |= drop_assignments(&mut words);
    }
    let first = match words.first() {
        Some(first) => *first,
        None => return SegmentResult::Trivial, // only assignments, or nothing
    };
    if first.plain && UNSUPPORTED_KEYWORDS.contains(&first.text.as_str()) {
        return SegmentResult::Unsure;
    }
    if first.plain && KEYWORD_ONLY.contains(&first.text.as_str()) {
        return SegmentResult::Trivial;
    }

    let root = options.root.as_deref();
    let path = normalize_path(&first.text, root);
    // `tools/validate` keeps its path; `.venv/bin/pytest` is just `pytest`.
    let in_bin_directory = path.rsplit('/').nth(1) == Some("bin");
    let mut program = if path.contains('/') && !in_bin_directory {
        path
    } else {
        program_name(&path).to_string()
    };
    if program.to_ascii_lowercase().starts_with("godot") {
        program = "godot".to_string(); // versioned binary names
    }
    let arguments = &words[1..];

    let mut signature = program.clone();
    if program == "git" {
        let mut rest = arguments;
        drop_options(&mut rest, &["-C", "-c", "--git-dir", "--work-tree"]);
        match rest.first() {
            Some(sub) if COSTLY_GIT.contains(&sub.text.as_str()) => {
                signature = format!("git {}", sub.text)
            }
            _ => return SegmentResult::Trivial,
        }
    } else if is_interpreter(&program) {
        let mut rest = arguments;
        // Stop at -c / -e: what follows is code, not a script path.
        while let Some(option) = rest.first() {
            if !option.text.starts_with('-') || option.text == "-" {
                break;
            }
            if option.text == "-c" || option.text == "-e" {
                signature = format!("{program} {}", option.text);
                rest = &[];
                break;
            }
            rest = &rest[1..];
        }
        if let Some(script) = rest.first() {
            signature = format!("{program} {}", normalize_path(&script.text, root));
        }
    } else {
        let counted_options = SIGNATURE_OPTIONS.iter().find(|(p, _)| *p == program);
        // Programs in the option table take no subcommand: `pytest tests`
        // names a directory.
        let limit = if counted_options.is_some() {
            0
        } else if TWO_WORD_PROGRAMS.contains(&program.as_str()) {
            2
        } else {
            1
        };
        let mut taken = 0;
        for word in arguments {
            let pair = taken == 1
                && TWO_WORD_PAIRS
                    .iter()
                    .any(|(p, sub)| *p == program && signature.ends_with(&format!(" {sub}")));
            if !(taken < limit || pair) || !is_subcommand_word(word) {
                break;
            }
            signature.push(' ');
            signature.push_str(&word.text);
            taken += 1;
        }
        if let Some((_, counted)) = counted_options {
            let before_terminator = arguments.iter().take_while(|word| word.text != "--");
            let present: Vec<&str> = before_terminator.map(|word| word.text.as_str()).collect();
            for option in *counted {
                // `-n4`, `-n 4` and `-n=4` all count as `-n`.
                if present.iter().any(|have| {
                    have == option
                        || (have.starts_with(option)
                            && (option.len() == 2 || have[option.len()..].starts_with('=')))
                }) {
                    signature.push(' ');
                    signature.push_str(option);
                }
            }
        }
    }

    let trivial = TRIVIAL_PROGRAMS.contains(&program.as_str())
        || options
            .extra_trivial
            .iter()
            .any(|extra| *extra == program || *extra == signature);
    if trivial {
        return SegmentResult::Trivial;
    }
    let exempt = if local_override {
        Some(Exempt::LocalOverride)
    } else {
        exemption(words, options)
    };
    SegmentResult::Segment(Segment { signature, exempt })
}

/// The whole command as one signature, for text that could not be parsed.
fn unparsed(command: &str, options: &Options) -> Analysis {
    let collapsed = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let signature: String = collapsed.chars().take(MAX_UNPARSED_LENGTH).collect();
    if signature.is_empty() {
        return Analysis { segments: Vec::new(), whole: String::new(), parsed: false, simple: false };
    }
    let exempt = if collapsed.starts_with("LOADGATE=local ") {
        Some(Exempt::LocalOverride)
    } else {
        let words: Vec<Word> = collapsed
            .split(' ')
            .map(|text| Word { text: text.to_string(), plain: true })
            .collect();
        let references: Vec<&Word> = words.iter().collect();
        exemption(&references, options)
    };
    Analysis {
        segments: vec![Segment { signature: signature.clone(), exempt }],
        whole: signature,
        parsed: false,
        simple: false,
    }
}

// ---------------------------------------------------------------------------
// Repository root
// ---------------------------------------------------------------------------

/// The top level of the MAIN worktree of the repository containing `dir`,
/// so every linked worktree of a repository shares one ledger entry. Read
/// from the filesystem; git is not run.
/// `core.worktree` from a git directory's config, made absolute.
fn core_worktree(git_dir: &Path) -> Option<PathBuf> {
    let config = std::fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_core = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_core = line.eq_ignore_ascii_case("[core]");
        } else if in_core {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("worktree") {
                    let value = value.trim().trim_matches('"');
                    return Some(clean(&absolute(git_dir, value)));
                }
            }
        }
    }
    None
}

pub fn repository_root(dir: &Path) -> Option<PathBuf> {
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let metadata = match std::fs::symlink_metadata(&dot_git) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            return Some(ancestor.to_path_buf());
        }
        // A file: a linked worktree or a submodule. It holds `gitdir: PATH`.
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let git_dir = content.lines().find_map(|line| line.strip_prefix("gitdir:"))?.trim();
        let git_dir = absolute(ancestor, git_dir);
        // A linked worktree's git directory names the shared one in `commondir`.
        let common = match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(common) => clean(&absolute(&git_dir, common.trim())),
            Err(_) => return Some(ancestor.to_path_buf()), // submodule: its own repository
        };
        return if common.file_name().is_some_and(|name| name == ".git") {
            common.parent().map(Path::to_path_buf)
        } else {
            // A worktree of a submodule: the shared directory is inside the
            // superproject's `.git/modules` and names the submodule's
            // working tree. Otherwise a worktree of a bare repository.
            Some(core_worktree(&common).unwrap_or(common))
        };
    }
    None
}

fn absolute(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Resolve `.` and `..` without touching the filesystem.
fn clean(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                result.pop();
            }
            std::path::Component::CurDir => {}
            other => result.push(other),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            offload_command: Some("vapula run --".to_string()),
            extra_trivial: Vec::new(),
            root: None,
        }
    }

    fn signatures(command: &str) -> Vec<String> {
        analyze(command, &options())
            .segments
            .into_iter()
            .map(|segment| segment.signature)
            .collect()
    }

    // --- the cases the bead names -------------------------------------------

    #[test]
    fn signature_cd_then_dotnet_test_with_quoted_filter() {
        let analysis = analyze("cd x && dotnet test tests/Foo --filter 'A|B'", &options());
        assert!(analysis.parsed);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "dotnet test");
        assert!(analysis.single());
        assert_eq!(analysis.credit_target(), Some("dotnet test"));
        assert_eq!(analysis.always_allowed(), None);
    }

    #[test]
    fn signature_unquoted_pipe_in_filter_splits_like_the_shell_does() {
        // Unquoted, `|B` really is a second command named B.
        assert_eq!(signatures("cd x && dotnet test tests/Foo --filter A|B"), ["dotnet test", "B"]);
    }

    #[test]
    fn signature_wrappers_are_dropped() {
        let analysis = analyze("nice -n 19 timeout 600 cargo test -- --nocapture", &options());
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "cargo test");
        assert!(analysis.single());
    }

    #[test]
    fn signature_assignment_redirect_and_trivial_tail() {
        let analysis = analyze("FOO=1 tools/validate > log 2>&1; echo $?", &options());
        assert!(analysis.parsed);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "tools/validate");
        assert!(analysis.single());
    }

    #[test]
    fn signature_heredoc_body_is_not_parsed_as_commands() {
        let command = "python3 tools/gen.py --out x <<'EOF'\ndotnet test && cargo build\nrm -rf /\nEOF\necho done";
        let analysis = analyze(command, &options());
        assert!(analysis.parsed);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "python3 tools/gen.py");
    }

    #[test]
    fn signature_heredoc_to_interpreter_stdin() {
        assert_eq!(signatures("python3 - <<EOF\nimport os\nEOF"), ["python3 -"]);
        assert_eq!(signatures("cat > f.txt <<-EOF\n\ttext\n\tEOF\ncargo build"), ["cargo build"]);
    }

    #[test]
    fn signature_unterminated_heredoc_is_one_whole_signature() {
        let analysis = analyze("cat <<EOF\nnever closed", &options());
        assert!(!analysis.parsed);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "cat <<EOF never closed");
    }

    #[test]
    fn signature_quoted_operators_do_not_split() {
        let analysis = analyze("pytest -k \"a && b || c; d | e\" tests/", &options());
        assert!(analysis.parsed);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "pytest");
        assert_eq!(signatures("echo 'x && dotnet test'"), Vec::<String>::new());
    }

    #[test]
    fn signature_local_override_is_exempt_and_keeps_its_signature() {
        let analysis = analyze("LOADGATE=local dotnet test", &options());
        assert_eq!(analysis.segments[0].signature, "dotnet test");
        assert_eq!(analysis.always_allowed(), Some(Exempt::LocalOverride));
    }

    #[test]
    fn signature_offload_command_is_exempt_and_not_credited_to_the_inner_program() {
        let analysis = analyze("vapula run -- dotnet test", &options());
        assert_eq!(analysis.segments[0].signature, "vapula run");
        assert_eq!(analysis.always_allowed(), Some(Exempt::Offload));
        // After a cd, and without the `--`.
        assert_eq!(
            analyze("cd repo && vapula run dotnet test", &options()).always_allowed(),
            Some(Exempt::Offload)
        );
    }

    #[test]
    fn signature_worktree_path_resolves_to_main_repository_root() {
        let base = std::env::temp_dir().join(format!("loadgate-sig-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let main = base.join("main");
        let linked = base.join("elsewhere").join("feature");
        let admin = main.join(".git").join("worktrees").join("feature");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(main.join("src")).unwrap();
        std::fs::create_dir_all(linked.join("src").join("deep")).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();

        assert_eq!(repository_root(&main.join("src")), Some(main.clone()));
        assert_eq!(repository_root(&linked.join("src").join("deep")), Some(main.clone()));
        assert_eq!(repository_root(&linked), Some(main.clone()));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn signature_worktree_of_a_submodule_resolves_to_the_submodule_checkout() {
        let base = std::env::temp_dir().join(format!("loadgate-submodule-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let module = base.join("super/.git/modules/sub");
        let linked = module.join("worktrees/review");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::create_dir_all(base.join("super/sub/src")).unwrap();
        std::fs::create_dir_all(base.join("super/.worktrees/review/src")).unwrap();
        std::fs::write(module.join("config"), "[core]\n\tbare = false\n\tworktree = ../../../sub\n[remote \"origin\"]\n\tworktree = /wrong\n").unwrap();
        std::fs::write(linked.join("commondir"), "../..\n").unwrap();
        std::fs::write(base.join("super/sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        std::fs::write(base.join("super/.worktrees/review/.git"), format!("gitdir: {}\n", linked.display())).unwrap();
        let from_worktree = repository_root(&base.join("super/.worktrees/review/src"));
        let from_checkout = repository_root(&base.join("super/sub/src"));
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(from_worktree, Some(base.join("super/sub")));
        assert_eq!(from_checkout, Some(base.join("super/sub")), "the checkout and its worktrees share one key");
    }

    #[test]
    fn signature_real_git_worktree_resolves_to_main_repository_root() {
        let base = std::env::temp_dir().join(format!("loadgate-sig-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let main = base.join("main");
        let linked = base.join("linked");
        std::fs::create_dir_all(&main).unwrap();
        let git = |dir: &Path, arguments: &[&str]| {
            std::process::Command::new("git")
                .current_dir(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(arguments)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        };
        let made = git(&main, &["init", "-q"])
            && git(&main, &["commit", "-q", "--allow-empty", "-m", "first"])
            && git(&main, &["worktree", "add", "-q", linked.to_str().unwrap()]);
        if made {
            assert_eq!(repository_root(&linked), Some(main.clone()));
            assert_eq!(repository_root(&main), Some(main.clone()));
        } else {
            eprintln!("git not usable here; skipped");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    // --- further behaviour ---------------------------------------------------

    #[test]
    fn signature_submodule_is_its_own_repository() {
        let base = std::env::temp_dir().join(format!("loadgate-sig-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("main").join("vendor").join("lib");
        let modules = base.join("main").join(".git").join("modules").join("lib");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/lib\n").unwrap();
        assert_eq!(repository_root(&sub), Some(sub.clone()));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn signature_no_repository_gives_none() {
        assert_eq!(repository_root(Path::new("/proc/self")), None);
    }

    #[test]
    fn signature_multiple_segments_credit_the_whole_command() {
        let analysis = analyze("dotnet build -c Release && dotnet test --no-build | tail -20", &options());
        assert_eq!(analysis.segments.len(), 2);
        assert!(!analysis.single());
        assert_eq!(analysis.whole, "dotnet build + dotnet test");
        assert_eq!(analysis.credit_target(), Some("dotnet build + dotnet test"));
    }

    #[test]
    fn signature_git_bookkeeping_is_trivial_and_does_not_take_the_blame() {
        let analysis = analyze("git status && git -C sub diff --stat; dotnet test", &options());
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.credit_target(), Some("dotnet test"));
        assert_eq!(signatures("git gc --aggressive"), ["git gc"]);
        assert_eq!(signatures("git grep -n foo; git merge-tree a b; git --no-pager log"), Vec::<String>::new());
    }

    #[test]
    fn signature_all_trivial_has_no_credit_target() {
        let analysis = analyze("cd /tmp && echo hi; export A=1; sleep 2; A=1", &options());
        assert!(analysis.segments.is_empty());
        assert_eq!(analysis.credit_target(), None);
        assert_eq!(analysis.always_allowed(), None);
    }

    #[test]
    fn signature_option_table_and_program_names() {
        assert_eq!(signatures("godot --headless --path game -s run.gd"), ["godot --headless"]);
        assert_eq!(signatures("/opt/Godot_v4.7-stable_linux.x86_64 --path game --headless"), ["godot --headless"]);
        assert_eq!(signatures("godot --path game"), ["godot"]);
        assert_eq!(signatures("pytest -n 8 tests"), ["pytest -n"]);
        assert_eq!(signatures("pytest -n8 tests"), ["pytest -n"]);
        assert_eq!(signatures("python3 -m pytest tests -n auto"), ["pytest -n"]);
        assert_eq!(signatures("pytest tests/unit -- -n"), ["pytest"]);
        assert_eq!(signatures("/usr/bin/dotnet test"), ["dotnet test"]);
        assert_eq!(signatures("./tools/validate --all"), ["tools/validate"]);
    }

    #[test]
    fn signature_subcommand_depth() {
        assert_eq!(signatures("cargo test my_filter"), ["cargo test"]);
        assert_eq!(signatures("cargo nextest run --workspace"), ["cargo nextest run"]);
        assert_eq!(signatures("npm run build"), ["npm run build"]);
        assert_eq!(signatures("dotnet test MyProject"), ["dotnet test"]);
        assert_eq!(signatures("make -j16 all"), ["make"]);
        assert_eq!(signatures("go test ./..."), ["go test"]);
    }

    #[test]
    fn signature_interpreters_are_identified_by_script() {
        assert_eq!(signatures("python3 -u tools/sweep.py --all"), ["python3 tools/sweep.py"]);
        assert_eq!(signatures("bash ./scripts/run.sh"), ["bash scripts/run.sh"]);
        assert_eq!(signatures("bash -c 'dotnet test'"), ["bash -c"]);
        assert_eq!(signatures("python3.13 x.py"), ["python3.13 x.py"]);
    }

    #[test]
    fn signature_absolute_program_inside_root_becomes_relative() {
        let with_root = Options { root: Some(PathBuf::from("/repo")), ..options() };
        let analysis = analyze("/repo/tools/validate --fast", &with_root);
        assert_eq!(analysis.segments[0].signature, "tools/validate");
        assert_eq!(signatures("/elsewhere/tools/validate"), ["validate"]);
    }

    #[test]
    fn signature_more_wrappers_and_env() {
        assert_eq!(signatures("env -u FOO BAR=1 stdbuf -oL time -p dotnet test"), ["dotnet test"]);
        assert_eq!(signatures("timeout -s KILL 5m nohup cargo build &"), ["cargo build"]);
        assert_eq!(signatures("A=1 B=2 nice cargo bench"), ["cargo bench"]);
        assert_eq!(signatures("taskset -c 0-3 cargo test"), ["cargo test"]);
        assert_eq!(signatures("taskset 0xff cargo test"), ["cargo test"]);
        assert_eq!(signatures("uv run --with x pytest -n 4"), ["pytest -n"]);
        assert_eq!(signatures(".venv/bin/pytest tests"), ["pytest"]);
    }

    #[test]
    fn signature_redirections_are_not_arguments_or_separators() {
        assert_eq!(signatures("cargo test 2>&1 | tee out.log"), ["cargo test"]);
        assert_eq!(signatures("cargo test &> all.log"), ["cargo test"]);
        assert_eq!(signatures("cargo test >> log 2>/dev/null < input"), ["cargo test"]);
        assert_eq!(signatures("sort <<< \"$list\" && cargo doc"), ["cargo doc"]);
    }

    #[test]
    fn signature_command_substitution_stays_inside_its_word() {
        assert_eq!(signatures("dotnet test $(cat list.txt | head -3) --no-build"), ["dotnet test"]);
        assert_eq!(signatures("echo \"$(date) && done\"; cargo build"), ["cargo build"]);
        assert_eq!(signatures("cargo test `ls tests | head -1`"), ["cargo test"]);
        assert_eq!(signatures("cd ${ROOT:-/tmp} && cargo check"), ["cargo check"]);
    }

    #[test]
    fn signature_exempt_programs() {
        assert_eq!(analyze("ssh build1 'dotnet test'", &options()).always_allowed(), Some(Exempt::Ssh));
        assert_eq!(
            analyze("loadgate capped -- dotnet test", &options()).always_allowed(),
            Some(Exempt::Loadgate)
        );
        assert_eq!(
            analyze("timeout 900 vapula run -- cargo test", &options()).always_allowed(),
            Some(Exempt::Offload)
        );
        // One exempt segment does not excuse another heavy one.
        assert_eq!(analyze("ssh host true && dotnet test", &options()).always_allowed(), None);
        // No offload command configured: nothing matches it.
        let none = Options::default();
        assert_eq!(analyze("vapula run -- dotnet test", &none).always_allowed(), None);
    }

    #[test]
    fn signature_override_applies_per_segment() {
        let analysis = analyze("cd repo && LOADGATE=local godot --headless -s t.gd", &options());
        assert_eq!(analysis.always_allowed(), Some(Exempt::LocalOverride));
        assert_eq!(
            analyze("LOADGATE=local cargo build && dotnet test", &options()).always_allowed(),
            None
        );
    }

    #[test]
    fn signature_loops_conditions_and_subshells_are_followed() {
        assert_eq!(signatures("for f in *.csproj; do dotnet test $f; done"), ["dotnet test"]);
        assert_eq!(signatures("for i in 1 2 3\ndo\n  cargo test --release\ndone"), ["cargo test"]);
        assert_eq!(signatures("if grep -q x f; then cargo test; else cargo build; fi"), ["cargo test", "cargo build"]);
        assert_eq!(signatures("while ! tools/ready; do sleep 1; done; pytest -n 4"), ["tools/ready", "pytest -n"]);
        assert_eq!(signatures("(cd sub && cargo test)"), ["cargo test"]);
        assert_eq!(signatures("{ cargo build; cargo test; } 2>&1 | tail"), ["cargo build", "cargo test"]);
        assert_eq!(signatures("(while :; do :; done) & wait"), Vec::<String>::new());
        let analysis = analyze("for f in a b; do dotnet test $f; done", &options());
        assert!(analysis.parsed && analysis.single());
    }

    #[test]
    fn signature_unsure_text_is_one_whole_signature() {
        for command in [
            "case $x in a) cargo test;; esac",
            "echo 'unterminated && cargo test",
            "diff <(sort a) <(sort b)",
            "f() { cargo test; }; f",
            "files=(a b c); cargo test",
            "for ((i=0; i<3; i++)); do cargo test; done",
            "[[ -f x ]] && cargo test",
        ] {
            let analysis = analyze(command, &options());
            assert!(!analysis.parsed, "parsed: {command}");
            assert_eq!(analysis.segments.len(), 1, "{command}");
            assert!(analysis.single());
        }
        let analysis = analyze("case  $x in\n a)   dotnet test;; esac", &options());
        assert_eq!(analysis.segments[0].signature, "case $x in a) dotnet test;; esac");
    }

    #[test]
    fn signature_unsure_text_still_honours_the_override_and_exempt_prefixes() {
        let analysis = analyze("LOADGATE=local case $x in a) dotnet test;; esac", &options());
        assert_eq!(analysis.always_allowed(), Some(Exempt::LocalOverride));
        let analysis = analyze("ssh host 'unterminated", &options());
        assert_eq!(analysis.always_allowed(), Some(Exempt::Ssh));
    }

    #[test]
    fn signature_long_unparsed_text_is_capped() {
        let command = format!("f() {{ {} }}", "x".repeat(1000));
        let analysis = analyze(&command, &options());
        assert_eq!(analysis.segments[0].signature.chars().count(), MAX_UNPARSED_LENGTH);
    }

    #[test]
    fn signature_extra_trivial_list_is_honoured() {
        let custom = Options { extra_trivial: vec!["jq".to_string(), "cargo fmt".to_string()], ..options() };
        let analysis = analyze("cargo fmt && cargo test | jq .", &custom);
        assert_eq!(analysis.segments.len(), 1);
        assert_eq!(analysis.segments[0].signature, "cargo test");
    }

    #[test]
    fn signature_comments_empty_and_odd_input() {
        assert_eq!(signatures("cargo test # && dotnet test"), ["cargo test"]);
        assert_eq!(signatures(""), Vec::<String>::new());
        assert_eq!(signatures("   \n  "), Vec::<String>::new());
        assert_eq!(signatures("cargo test \\\n  --release"), ["cargo test"]);
        assert_eq!(signatures("dotnet test;;"), ["dotnet test;;"]);
        // Non-ASCII text must not panic.
        assert_eq!(signatures("echo 'héllo ✓' && cargo test"), ["cargo test"]);
        let _ = analyze(&"é".repeat(500), &options());
        let _ = analyze("(é", &options());
        let _ = analyze(")", &options());
        let _ = analyze("taskset", &options());
        let _ = analyze("uv run", &options());
    }

    /// Not a check: prints how real commands are classified. Run with
    /// `LOADGATE_SAMPLE=file cargo test signature_sample -- --ignored --nocapture`,
    /// where the file holds one JSON-encoded command string per line.
    #[test]
    #[ignore]
    fn signature_sample_of_real_commands() {
        let path = std::env::var("LOADGATE_SAMPLE").expect("set LOADGATE_SAMPLE");
        let text = std::fs::read_to_string(path).unwrap();
        let mut counts = std::collections::HashMap::<String, usize>::new();
        let (mut total, mut unparsed, mut trivial) = (0, 0, 0);
        for line in text.lines() {
            // Minimal JSON string decoding: enough for \n, \", \\ and \t.
            let raw = line.trim().trim_matches('"');
            let command = raw.replace("\\n", "\n").replace("\\t", "\t").replace("\\\"", "\"").replace("\\\\", "\\");
            let analysis = analyze(&command, &options());
            total += 1;
            if !analysis.parsed {
                unparsed += 1;
            }
            match analysis.credit_target() {
                Some(target) if analysis.parsed => *counts.entry(target.to_string()).or_default() += 1,
                Some(_) => {}
                None => trivial += 1,
            }
        }
        let mut ranked: Vec<_> = counts.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        println!("{total} commands, {unparsed} unparsed, {trivial} all-trivial, {} distinct signatures", ranked.len());
        for (signature, count) in ranked.iter().take(60) {
            println!("{count:6}  {signature}");
        }
    }

    #[test]
    fn signature_simple_means_one_plain_command() {
        let simple = |command: &str| analyze(command, &options()).simple;
        assert!(simple("dotnet test tests/Foo --filter 'A|B'"));
        assert!(simple("nice -n 19 cargo test > log 2>&1"));
        assert!(simple("dotnet test $(cat list.txt)"));
        assert!(!simple("cd x && dotnet test"));
        assert!(!simple("dotnet test | tail"));
        assert!(!simple("FOO=1 dotnet test"));
        assert!(!simple("(dotnet test)"));
        assert!(!simple("dotnet test\n"));
        assert!(!simple("python3 - <<EOF\nprint(1)\nEOF"));
        assert!(!simple("case x in x) dotnet test;; esac"));
        assert!(!simple(""));
    }
}
