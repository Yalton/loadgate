//! Splits command text into words and separators.

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Word(Word),
    Separator,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    /// The word with quotes removed.
    pub text: String,
    /// False when any part was quoted or came from an expansion.
    pub plain: bool,
    /// False when the shell would change it (a variable, a glob, `~`).
    pub literal: bool,
    /// Index of its first character in the command.
    pub start: usize,
    /// Its segment reads a file or a here-document.
    pub reads: bool,
    /// It comes after an opening parenthesis.
    pub grouped: bool,
}

/// Split a command into words and separators (`&&`, `||`, `;`, `|`, `&`,
/// newline). Redirections and heredoc bodies are dropped. None means the
/// text uses something this tokeniser does not handle.
#[allow(unused_assignments)] // the end_word! macro resets state its last use does not read
pub fn tokenize(command: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = command.chars().collect();
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut in_word = false;
    let mut plain = true;
    let mut literal = true;
    let mut start = 0;
    let mut reads = false;
    let mut grouped = false;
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
                    tokens.push(Token::Word(Word { text: text.clone(), plain, literal, start, reads, grouped }));
                    reads = false;
                }
                text.clear();
                in_word = false;
                plain = true;
                literal = true;
            }
        };
    }

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if !in_word {
            start = i;
        }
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
                literal &= !chars[i + 1..close].iter().any(|c| matches!(c, '$' | '`' | '\\'));
                in_word = true;
                plain = false;
                i = close + 1;
            }
            '`' => {
                let close = (i + 1..chars.len()).find(|&j| chars[j] == '`' && chars[j - 1] != '\\')?;
                text.extend(&chars[i..=close]);
                in_word = true;
                plain = false;
                literal = false;
                i = close + 1;
            }
            '$' if next == Some('(') || next == Some('{') => {
                let close = skip_group(&chars, i + 1)?;
                text.extend(&chars[i..=close]);
                in_word = true;
                plain = false;
                literal = false;
                i = close + 1;
            }
            '$' => {
                text.push(c);
                in_word = true;
                plain = false;
                literal = false;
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
                if c == '<' {
                    // For a redirection after the words and one before them.
                    reads = true;
                    if let Some(Token::Word(last)) = tokens.last_mut() {
                        last.reads = true;
                    }
                }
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
                grouped = true;
                i += 1;
            }
            '(' => return None,
            ')' => {
                end_word!();
                tokens.push(Token::Separator);
                i += 1;
            }
            _ => {
                // `~/x` only needs the home directory; see `place`.
                let home = c == '~' && !in_word && next == Some('/');
                literal &= home || !matches!(c, '*' | '?' | '[' | '{' | '~');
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
