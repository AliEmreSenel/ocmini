//! Splits a shell command line into the simple commands it runs, so bash
//! permission patterns are matched per command: `git status; curl … | sh`
//! runs three commands, and an allow rule for `git status*` must not approve
//! the other two.
//!
//! This is a lexer, not a shell. It follows POSIX/bash quoting, escapes,
//! comments and heredocs, splits at control operators (`;` `&` `&&` `||` `|`
//! `|&`, newlines) and grouping parentheses, and also returns the commands of
//! `$(…)`, backquote and `<(…)`/`>(…)` substitutions, since those run too.
//! Where its reading could differ from bash's it splits more, never less: an
//! extra piece costs one more permission check, a missed one would skip a
//! check. Constructs it cannot follow exactly (quotes inside backquotes,
//! `case` patterns, very deep nesting) make the split incomplete, and callers
//! must then treat the whole line as unchecked. Leading reserved words (`if`,
//! `then`, `do`, `!`, …), variable assignments and redirections are dropped
//! from each command, and quotes are removed from its name, since `\rm` runs
//! `rm`. Wrappers such as `env`, `sudo`, `xargs` or `sh -c`, and names built
//! from expansions, are not resolved.

/// Substitutions and groups nested deeper than this are not followed; the
/// split is then incomplete. Real command lines nest a few levels.
const MAX_DEPTH: usize = 64;

/// Words that start a command without being one.
const KEYWORDS: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "time",
    "esac", "coproc",
];

/// The simple commands of a command line.
#[derive(Debug, PartialEq, Eq)]
pub struct Split {
    /// Commands in source order, without duplicates.
    pub commands: Vec<String>,
    /// False when the line uses syntax the lexer cannot follow exactly, so a
    /// command may be missing from `commands`.
    pub complete: bool,
}

pub fn split(line: &str) -> Split {
    let mut parser = Parser {
        src: line.as_bytes(),
        pos: 0,
        found: Vec::new(),
        heredocs: Vec::new(),
        depth: 0,
        backquotes: 0,
        complete: true,
    };
    parser.list(Close::End);
    parser.found.sort_by_key(|(start, _)| *start);
    let mut seen = std::collections::HashSet::new();
    let commands = parser
        .found
        .into_iter()
        .filter_map(|(_, command)| seen.insert(command.clone()).then_some(command))
        .collect();
    Split {
        commands,
        complete: parser.complete,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    End,
    Paren,
    Backquote,
}

struct Heredoc {
    delimiter: Vec<u8>,
    strip_tabs: bool,
    /// A quoted delimiter makes the body literal: no substitutions run.
    literal: bool,
    /// False where bash might not read `<<` as a heredoc; its body is then
    /// also parsed as commands.
    certain: bool,
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    /// (start offset, command) pairs; nested commands start after their parent.
    found: Vec<(usize, String)>,
    heredocs: Vec<Heredoc>,
    depth: usize,
    backquotes: usize,
    complete: bool,
}

impl Parser<'_> {
    fn peek(&self, offset: usize) -> Option<u8> {
        self.src.get(self.pos + offset).copied()
    }

    fn skip(&mut self, count: usize) {
        self.pos = (self.pos + count).min(self.src.len());
    }

    /// Parses a nested command list, or gives up on a line nested too deeply.
    fn nested(&mut self, close: Close) {
        if self.depth == MAX_DEPTH {
            self.complete = false;
            self.pos = self.src.len();
            return;
        }
        self.depth += 1;
        self.backquotes += usize::from(close == Close::Backquote);
        self.list(close);
        self.backquotes -= usize::from(close == Close::Backquote);
        self.depth -= 1;
    }

    /// Records the command between `start` and the current position.
    fn flush(&mut self, start: usize) {
        let end = self.pos.min(self.src.len());
        if start >= end {
            return;
        }
        let text = String::from_utf8_lossy(&self.src[start..end]);
        // A group left open means bash reads this text differently, and the
        // patterns of a `case` end with an unbalanced `)`, which this lexer
        // reads as the end of a group or substitution.
        if !word_span(&text, false).1 || first_word(&strip_prefix(&text)) == "case" {
            self.complete = false;
        }
        if let Some(command) = normalize(&text) {
            self.found.push((start, command));
        }
    }

    /// Ends the current command at an operator. Inside an array subscript or
    /// a `${…}` expansion bash may read the operator as part of a word
    /// (`a[x&&y]=1 cmd`, `x=${y:-a;b} cmd`) or not (`echo a[1;cmd]`), so the
    /// split is then uncertain.
    fn split_at_operator(&mut self, start: usize, nesting: usize) {
        if nesting > 0 {
            self.complete = false;
        }
        self.flush(start);
    }

    /// Whether only reserved words precede the current position, the one
    /// place bash recognizes `[[` and `((` (also after `for`) as keywords.
    fn at_keyword_position(&self, start: usize, after_for: bool) -> bool {
        let text = String::from_utf8_lossy(&self.src[start..self.pos]);
        let mut words: Vec<&str> = text.split_ascii_whitespace().collect();
        if after_for && words.last() == Some(&"for") {
            words.pop();
        }
        words.iter().all(|word| KEYWORDS.contains(word))
    }

    fn list(&mut self, close: Close) {
        let mut start = self.pos;
        let mut word = self.pos;
        let mut at_word_start = true;
        let mut after_redirect = false;
        let mut brackets = 0usize;
        let mut braces = 0usize;
        while let Some(byte) = self.peek(0) {
            let (boundary, redirect) = (at_word_start, after_redirect);
            at_word_start = false;
            after_redirect = false;
            if boundary {
                word = self.pos;
            }
            match byte {
                // Bash finds the end of a backquote substitution before parsing
                // it, ignoring quotes and comments; follow only plain content.
                b'\'' | b'"' | b'\\' | b'#' if self.backquotes > 0 => {
                    self.complete = false;
                    self.skip(1);
                }
                b'`' if close == Close::Backquote => {
                    self.flush(start);
                    self.skip(1);
                    return;
                }
                b'`' if self.backquotes > 0 => {
                    // Closes the enclosing backquote substitution.
                    self.complete = false;
                    self.flush(start);
                    return;
                }
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                b'\\' => self.skip(2),
                b'\'' => self.single_quoted(),
                b'"' => self.double_quoted(),
                b'$' => self.dollar(false),
                b')' if close == Close::Paren => {
                    self.split_at_operator(start, brackets + braces);
                    self.skip(1);
                    return;
                }
                b'#' if boundary => {
                    // A comment ends the command, and its text runs nothing.
                    self.flush(start);
                    while self.peek(0).is_some_and(|byte| byte != b'\n') {
                        self.skip(1);
                    }
                    start = self.pos;
                    at_word_start = true;
                }
                // A `[[ … ]]` test is one command; its `&&` and `(` are not
                // control operators.
                b'[' if boundary
                    && self.backquotes == 0
                    && self.peek(1) == Some(b'[')
                    && self.peek(2).is_none_or(|byte| byte.is_ascii_whitespace())
                    && self.at_keyword_position(start, false) =>
                {
                    self.skip(2);
                    self.group(b"]]");
                }
                // An array assignment, `name=(…)`, is one word.
                b'(' if self.backquotes == 0 && is_array_start(&self.src[word..self.pos]) => {
                    self.skip(1);
                    self.group(b")");
                }
                // `<(…)` and `>(…)` run a command and are an argument.
                b'(' if redirect => {
                    self.skip(1);
                    self.nested(Close::Paren);
                }
                b'(' if self.peek(1) == Some(b'(') && self.at_keyword_position(start, true) => {
                    // An arithmetic command, `(( … ))`.
                    self.split_at_operator(start, brackets + braces);
                    let fallback = self.pos + 1;
                    self.skip(2);
                    self.arithmetic(fallback);
                    start = self.pos;
                    at_word_start = true;
                    brackets = 0;
                    braces = 0;
                }
                b'(' | b')' | b';' => {
                    self.split_at_operator(start, brackets + braces);
                    self.skip(1);
                    if byte == b'(' {
                        self.nested(Close::Paren);
                    }
                    start = self.pos;
                    at_word_start = true;
                    brackets = 0;
                    braces = 0;
                }
                b'\n' => {
                    self.split_at_operator(start, brackets + braces);
                    self.skip(1);
                    self.heredoc_bodies();
                    start = self.pos;
                    at_word_start = true;
                    brackets = 0;
                    braces = 0;
                }
                // `>&`, `<&` and `&>` are redirections, `>|` overrides noclobber.
                b'&' if redirect || self.peek(1) == Some(b'>') => self.skip(1),
                b'|' if redirect => self.skip(1),
                b'&' | b'|' => {
                    self.split_at_operator(start, brackets + braces);
                    let pair = matches!(
                        (byte, self.peek(1)),
                        (b'&', Some(b'&')) | (b'|', Some(b'|' | b'&'))
                    );
                    self.skip(1 + usize::from(pair));
                    start = self.pos;
                    at_word_start = true;
                    brackets = 0;
                    braces = 0;
                }
                b'<' if self.peek(1) == Some(b'<') => {
                    if self.peek(2) == Some(b'<') {
                        self.skip(3); // a here-string
                    } else if self.backquotes > 0 {
                        self.complete = false;
                        self.skip(2);
                    } else {
                        // Bash may read `cat<<X` or `a[1 << 2]=x` otherwise.
                        let certain = brackets == 0
                            && braces == 0
                            && self.src[word..self.pos].iter().all(u8::is_ascii_digit);
                        self.heredoc(certain);
                    }
                }
                _ => {
                    self.skip(1);
                    at_word_start = byte.is_ascii_whitespace();
                    after_redirect = matches!(byte, b'<' | b'>');
                    // Count array subscripts (`name[…]`), not `[`/`[[` tests,
                    // and `${…}` expansions, which may hold operators.
                    match byte {
                        b'[' if brackets > 0 || is_name(&self.src[word..self.pos - 1]) => {
                            brackets += 1;
                        }
                        b']' => brackets = brackets.saturating_sub(1),
                        b'{' if braces > 0
                            || self.src.get(self.pos.wrapping_sub(2)) == Some(&b'$') =>
                        {
                            braces += 1;
                        }
                        b'}' => braces = braces.saturating_sub(1),
                        _ => {}
                    }
                }
            }
        }
        self.flush(start);
    }

    /// Reads to the first unquoted `close`, following quotes and
    /// substitutions but no control operators. Bash ends the group there or
    /// later, so a mistake here only splits more.
    fn group(&mut self, close: &[u8]) {
        while let Some(byte) = self.peek(0) {
            match byte {
                _ if self.src[self.pos..].starts_with(close) => return self.skip(close.len()),
                b'\\' => self.skip(2),
                b'\'' => self.single_quoted(),
                b'"' => self.double_quoted(),
                b'$' => self.dollar(false),
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                _ => self.skip(1),
            }
        }
    }

    fn single_quoted(&mut self) {
        self.skip(1);
        while let Some(byte) = self.peek(0) {
            self.skip(1);
            if byte == b'\'' {
                return;
            }
        }
    }

    /// `$'…'`, where backslash escapes a quote.
    fn ansi_quoted(&mut self) {
        self.skip(1);
        while let Some(byte) = self.peek(0) {
            match byte {
                b'\\' => self.skip(2),
                b'\'' => return self.skip(1),
                _ => self.skip(1),
            }
        }
    }

    fn double_quoted(&mut self) {
        self.skip(1);
        while let Some(byte) = self.peek(0) {
            match byte {
                b'"' => return self.skip(1),
                b'\\' => self.skip(2),
                b'$' => self.dollar(true),
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                _ => self.skip(1),
            }
        }
    }

    /// Handles a `$`. Inside double quotes `$'` is not a quote.
    fn dollar(&mut self, quoted: bool) {
        match (self.peek(1), self.peek(2)) {
            (Some(b'('), Some(b'(')) => {
                let fallback = self.pos + 2;
                self.skip(3);
                self.arithmetic(fallback);
            }
            (Some(b'('), _) => {
                self.skip(2);
                self.nested(Close::Paren);
            }
            (Some(b'['), _) => {
                self.skip(2);
                self.bracket_arithmetic();
            }
            (Some(b'\''), _) if !quoted && self.backquotes == 0 => {
                self.skip(1);
                self.ansi_quoted();
            }
            _ => self.skip(1),
        }
    }

    /// Arithmetic after `$((` or `((`: it runs only its substitutions. Quotes
    /// are not followed, so it ends at the first possible `))`. Text that does
    /// not close with `))` is read again from `fallback` as a command list,
    /// as bash reads `$((a); b)` as `$( (a); b )`.
    fn arithmetic(&mut self, fallback: usize) {
        let mark = self.found.len();
        let mut depth = 0usize;
        while let Some(byte) = self.peek(0) {
            match byte {
                b'(' => {
                    depth += 1;
                    self.skip(1);
                }
                b')' if depth > 0 => {
                    depth -= 1;
                    self.skip(1);
                }
                b')' if self.peek(1) == Some(b')') => return self.skip(2),
                b')' => break,
                b'`' if self.backquotes > 0 => {
                    self.complete = false;
                    break;
                }
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                b'$' => self.dollar(true),
                _ => self.skip(1),
            }
        }
        self.found.truncate(mark);
        self.pos = fallback;
        self.nested(Close::Paren);
    }

    /// The deprecated `$[ … ]` arithmetic.
    fn bracket_arithmetic(&mut self) {
        let mut depth = 0usize;
        while let Some(byte) = self.peek(0) {
            match byte {
                b'[' => {
                    depth += 1;
                    self.skip(1);
                }
                b']' if depth == 0 => return self.skip(1),
                b']' => {
                    depth -= 1;
                    self.skip(1);
                }
                b'`' if self.backquotes > 0 => {
                    self.complete = false;
                    return;
                }
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                b'$' => self.dollar(true),
                _ => self.skip(1),
            }
        }
    }

    /// Reads `<<WORD` or `<<-WORD`; the body starts after the next newline.
    fn heredoc(&mut self, mut certain: bool) {
        self.skip(2);
        // An uncertain operator leaves its word to the ordinary lexer.
        let after_operator = self.pos;
        let strip_tabs = self.peek(0) == Some(b'-');
        if strip_tabs {
            self.skip(1);
        }
        while matches!(self.peek(0), Some(b' ' | b'\t')) {
            self.skip(1);
        }
        let mut delimiter = Vec::new();
        let mut literal = false;
        while let Some(byte) = self.peek(0) {
            match byte {
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>' => break,
                // Bash groups expansions in the word, across blanks.
                b'`' => {
                    certain = false;
                    break;
                }
                b'$' if matches!(self.peek(1), Some(b'(' | b'{' | b'[')) => {
                    certain = false;
                    break;
                }
                b'\\' => {
                    literal = true;
                    delimiter.extend(self.peek(1));
                    self.skip(2);
                }
                b'\'' | b'"' => {
                    literal = true;
                    self.skip(1);
                    while let Some(inner) = self.peek(0) {
                        self.skip(1);
                        if inner == byte {
                            break;
                        }
                        delimiter.push(inner);
                    }
                }
                _ => {
                    delimiter.push(byte);
                    self.skip(1);
                }
            }
        }
        if !certain {
            self.pos = after_operator;
        }
        if !delimiter.is_empty() {
            self.heredocs.push(Heredoc {
                delimiter,
                strip_tabs,
                literal,
                certain,
            });
        }
    }

    /// Skips the bodies of heredocs started on the line just ended, following
    /// substitutions in bodies that expand them. Bodies are parsed as
    /// commands as well when a delimiter never appears or bash might not have
    /// started a heredoc: a `#` there would hide what a body expands.
    fn heredoc_bodies(&mut self) {
        let body = self.pos;
        let mut skip = true;
        for doc in std::mem::take(&mut self.heredocs) {
            skip &= doc.certain;
            if !self.heredoc_body(&doc) {
                skip = false;
                break;
            }
        }
        if !skip {
            self.pos = body;
        }
    }

    /// Reads one heredoc body; false when its delimiter never appears.
    fn heredoc_body(&mut self, doc: &Heredoc) -> bool {
        loop {
            if self.pos >= self.src.len() {
                return false;
            }
            let end = memchr_newline(self.src, self.pos);
            let line = &self.src[self.pos..end];
            let text = if doc.strip_tabs {
                let tabs = line.iter().take_while(|&&byte| byte == b'\t').count();
                &line[tabs..]
            } else {
                line
            };
            let next = (end + 1).min(self.src.len());
            if text == doc.delimiter.as_slice() {
                self.pos = next;
                return true;
            }
            if !doc.literal {
                self.expansions(end);
            }
            self.pos = next;
        }
    }

    /// Follows the substitutions in heredoc text up to `end`.
    fn expansions(&mut self, end: usize) {
        while self.pos < end {
            match self.src[self.pos] {
                b'\\' => self.skip(2),
                b'$' => self.dollar(true),
                b'`' if self.backquotes > 0 => {
                    self.complete = false;
                    return;
                }
                b'`' => {
                    self.skip(1);
                    self.nested(Close::Backquote);
                }
                _ => self.skip(1),
            }
        }
    }
}

fn memchr_newline(src: &[u8], from: usize) -> usize {
    src[from..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(src.len(), |offset| from + offset)
}

fn trim_start(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_ascii_whitespace())
}

/// Removes the reserved words, assignments and redirections that may precede
/// a command: `FOO=1 >log rm x` runs `rm x`.
fn strip_prefix(text: &str) -> String {
    let mut rest = text.trim_matches(|c: char| c.is_ascii_whitespace());
    loop {
        if let Some(after) = skip_redirection(rest) {
            rest = trim_start(after);
            continue;
        }
        if let Some(end) = assignment_end(rest) {
            rest = trim_start(&rest[end..]);
            continue;
        }
        let (word, tail) = rest.split_at(word_end(rest));
        let tail = trim_start(tail);
        if KEYWORDS.contains(&word) {
            rest = tail;
        } else if word == "function" {
            // `function name { … }`: neither word runs anything.
            rest = trim_start(&tail[word_end(tail)..]);
        } else {
            return rest.to_owned();
        }
    }
}

/// The text after a leading redirection and its target (`2>&1`, `> out`,
/// `<<EOF`), if `text` starts with one.
fn skip_redirection(text: &str) -> Option<&str> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &text[digits..];
    if !(rest.starts_with('<') || rest.starts_with('>') || rest.starts_with("&>"))
        || rest.starts_with("<(")
        || rest.starts_with(">(")
    {
        return None;
    }
    let operator = rest
        .bytes()
        .take_while(|byte| matches!(byte, b'<' | b'>' | b'&' | b'|'))
        .count();
    let target = trim_start(&rest[operator..]);
    Some(&target[word_end(target)..])
}

fn first_word(text: &str) -> &str {
    &text[..word_end(text)]
}

/// The permission pattern for one command, or `None` when it runs nothing.
fn normalize(text: &str) -> Option<String> {
    let text = text.replace("\\\n", "");
    let command = strip_prefix(&text);
    // Loop headers list words; a `case` header picks a branch. Neither runs
    // anything itself, and their substitutions are found separately.
    if command.is_empty() || matches!(first_word(&command), "for" | "select" | "case") {
        return None;
    }
    Some(unquote_name(&command))
}

/// The command with quotes removed from its name, since `\rm`, `'rm'` and
/// `r""m` all run `rm`. A name built from an expansion (`$TOOL`, `` `…` ``)
/// cannot be known here and stays as written, as does one that would contain
/// blanks after unquoting.
fn unquote_name(command: &str) -> String {
    let (name, arguments) = command.split_at(word_end(command));
    let bytes = name.as_bytes();
    let mut plain = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'$' | b'`' | b'(' => return command.to_owned(),
            b'\\' => {
                plain.extend(bytes.get(index + 1));
                index += 2;
            }
            b'\'' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'\'' {
                    plain.push(bytes[index]);
                    index += 1;
                }
                index += 1;
            }
            b'"' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    match bytes[index] {
                        b'$' | b'`' => return command.to_owned(),
                        b'\\' if matches!(bytes.get(index + 1), Some(b'"' | b'\\')) => {
                            index += 1;
                        }
                        _ => {}
                    }
                    plain.push(bytes[index]);
                    index += 1;
                }
                index += 1;
            }
            byte => {
                plain.push(byte);
                index += 1;
            }
        }
    }
    let name = String::from_utf8_lossy(&plain);
    if name.is_empty() || name.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return command.to_owned();
    }
    format!("{name}{arguments}")
}

/// Byte length of the first word, honoring quotes, escapes and
/// substitutions. Like bash it ends at unquoted blanks and redirection
/// operators (`<`, `>`, `&>`), always on an ASCII byte or the end, so on a
/// character boundary.
fn word_end(text: &str) -> usize {
    word_span(text, true).0
}

/// Scans a word (with `stop`, to its end; without, the whole text) and
/// reports whether every group in it closed. Groups pair as bash pairs them
/// while reading a word: `(…)` and `$(…)`, `${…}`, `$[…]` and backquotes,
/// where `(` inside `${…}` or `$[…]` is plain text.
fn word_span(text: &str, stop: bool) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut closers: Vec<u8> = Vec::new();
    let mut backquote = false;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if stop && closers.is_empty() && !backquote {
            let operator = match byte {
                // `<(…)` and `>(…)` are process substitutions inside a word.
                b'<' | b'>' => bytes.get(index + 1) != Some(&b'('),
                b'&' => true,
                _ => byte.is_ascii_whitespace(),
            };
            if operator {
                return (index, true);
            }
        }
        match byte {
            b'\\' => index += 1,
            b'`' => backquote = !backquote,
            quote @ (b'\'' | b'"') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    if quote == b'"' && bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            b'$' if matches!(bytes.get(index + 1), Some(b'(' | b'{' | b'[')) => {
                closers.push(match bytes[index + 1] {
                    b'(' => b')',
                    b'{' => b'}',
                    _ => b']',
                });
                index += 1;
            }
            b'(' if !matches!(closers.last(), Some(b']' | b'}')) => closers.push(b')'),
            b')' | b'}' | b']' if closers.last() == Some(&byte) => {
                closers.pop();
            }
            _ => {}
        }
        index += 1;
    }
    (bytes.len(), closers.is_empty() && !backquote)
}

/// Whether `word` (so far) opens an array assignment: `name=` or `name+=`.
fn is_array_start(word: &[u8]) -> bool {
    let name = word.strip_suffix(b"+=").or_else(|| word.strip_suffix(b"="));
    name.is_some_and(is_name)
}

fn is_name(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|byte| !byte.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// Byte length of a leading assignment word (`x=1`, `a[i + 1]+=v`), or
/// `None`. Bash reads an assignment's subscript as part of the word, blanks
/// and operators included.
fn assignment_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let name = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count();
    if !is_name(&bytes[..name]) {
        return None;
    }
    let mut index = name;
    if bytes.get(index) == Some(&b'[') {
        let mut depth = 0usize;
        loop {
            match *bytes.get(index)? {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        index += 1;
                        break;
                    }
                }
                b'\\' => index += 1,
                quote @ (b'\'' | b'"') => {
                    index += 1;
                    while *bytes.get(index)? != quote {
                        index += 1 + usize::from(quote == b'"' && bytes[index] == b'\\');
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }
    if bytes[index..].starts_with(b"+=") {
        index += 2;
    } else if bytes.get(index) == Some(&b'=') {
        index += 1;
    } else {
        return None;
    }
    Some(index + word_end(&text[index..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(line: &str) -> Vec<String> {
        let split = split(line);
        assert!(split.complete, "{line:?} should split completely");
        split.commands
    }

    #[test]
    fn control_operators_separate_commands() {
        assert_eq!(commands("git status"), ["git status"]);
        assert_eq!(
            commands("git status; curl x | sh && rm -rf y || echo z & w\nls"),
            [
                "git status",
                "curl x",
                "sh",
                "rm -rf y",
                "echo z",
                "w",
                "ls"
            ]
        );
        assert_eq!(commands("make |& tee log"), ["make", "tee log"]);
        assert_eq!(commands("ls; ls"), ["ls"]);
        assert!(commands("  ; \n # only a comment").is_empty());
    }

    #[test]
    fn quotes_escapes_and_comments_keep_operators_literal() {
        assert_eq!(
            commands(r#"echo "a;b" 'c|d' $'e\'f;g' x\;y && ls"#),
            [r#"echo "a;b" 'c|d' $'e\'f;g' x\;y"#, "ls"]
        );
        assert_eq!(commands("npm test # then; rm x\nls"), ["npm test", "ls"]);
        // An escaped space starts no word, so `#` here is not a comment.
        assert_eq!(commands(r"echo \ #; rm x"), [r"echo \ #", "rm x"]);
        assert_eq!(commands("echo a#b; ls"), ["echo a#b", "ls"]);
        // Inside double quotes `$'` is not a quote.
        assert_eq!(
            commands(r#"echo "$'" ; rm x ; echo "'""#),
            [r#"echo "$'""#, "rm x", r#"echo "'""#]
        );
        assert_eq!(commands("echo a \\\nb; ls"), ["echo a b", "ls"]);
    }

    #[test]
    fn redirections_are_not_operators() {
        assert_eq!(commands("make 2>&1 | grep err"), ["make 2>&1", "grep err"]);
        assert_eq!(
            commands("cmd &>/dev/null & rm x"),
            ["cmd &>/dev/null", "rm x"]
        );
        assert_eq!(
            commands("echo hi >| f; cat <&3"),
            ["echo hi >| f", "cat <&3"]
        );
    }

    #[test]
    fn substitutions_and_groups_contribute_their_commands() {
        assert_eq!(
            commands("echo $(rm -rf x) `id`"),
            ["echo $(rm -rf x) `id`", "rm -rf x", "id"]
        );
        assert_eq!(
            commands(r#"echo "$(whoami)" ${x:-$(date)}"#),
            [r#"echo "$(whoami)" ${x:-$(date)}"#, "whoami", "date"]
        );
        assert_eq!(
            commands("diff <(ls a) >(tee b)"),
            ["diff <(ls a) >(tee b)", "ls a", "tee b"]
        );
        assert_eq!(
            commands("(cd x && make) | tee log; { rm y; }"),
            ["cd x", "make", "tee log", "rm y"]
        );
        assert_eq!(commands("f() { rm x; }"), ["f", "rm x"]);
        assert_eq!(commands("function f { rm x; }"), ["rm x"]);
    }

    #[test]
    fn arithmetic_runs_only_its_substitutions() {
        assert_eq!(commands("echo $((1 << 2)); ls"), ["echo $((1 << 2))", "ls"]);
        assert_eq!(commands("echo $[1 << 2]\nls"), ["echo $[1 << 2]", "ls"]);
        assert_eq!(commands("(( i++ )) && ls"), ["ls"]);
        assert_eq!(commands("if (( x > 1 )); then ls; fi"), ["ls"]);
        assert_eq!(
            commands("for ((i = 0; i < 3; i++)); do echo $i; done"),
            ["echo $i"]
        );
        assert_eq!(
            commands("echo $(( $(rm x) + 1 ))"),
            ["echo $(( $(rm x) + 1 ))", "rm x"]
        );
        // Bash reads text that does not close with `))` as nested commands.
        assert_eq!(
            commands("echo $((echo hi); rm x)"),
            ["echo $((echo hi); rm x)", "echo hi", "rm x"]
        );
        assert_eq!(commands("((cd x); rm y)"), ["cd x", "rm y"]);
    }

    #[test]
    fn heredoc_bodies_are_data_unless_they_expand_substitutions() {
        assert_eq!(
            commands("cat > f <<'EOF'\nrm -rf x; y | z\nEOF\nls"),
            ["cat > f <<'EOF'", "ls"]
        );
        assert_eq!(
            commands("cat <<EOF | sort\n$(rm x) and `id`\nEOF\nls"),
            ["cat <<EOF", "sort", "rm x", "id", "ls"]
        );
        assert_eq!(
            commands("cat <<-END\n\tnot; a | command\n\tEND\nls"),
            ["cat <<-END", "ls"]
        );
        assert_eq!(
            commands("cat 0<<A <<B\na; b\nA\nc; d\nB\nls"),
            ["cat 0<<A <<B", "ls"]
        );
        assert_eq!(commands("cat <<< \"a;b\"; ls"), ["cat <<< \"a;b\"", "ls"]);
    }

    #[test]
    fn uncertain_heredocs_are_parsed_as_commands() {
        // No delimiter line: the body is commands.
        assert_eq!(commands("cat <<EOF\nrm x"), ["cat <<EOF", "rm x"]);
        // Bash reads `a[1 << 2]` as an array subscript, not a heredoc.
        assert_eq!(commands("a[1 << 2]=x\nrm y\n2]=x"), ["rm y", "2]=x"]);
        // `cat<<EOF` is a heredoc, but splitting its body only adds checks.
        assert!(commands("cat<<EOF\nrm y\nEOF").contains(&"rm y".to_owned()));
        // As commands, `#` would hide a substitution the heredoc expands.
        assert!(commands("cat<<E\n# $(rm y)\nE").contains(&"rm y".to_owned()));
    }

    #[test]
    fn reserved_words_and_assignments_are_not_commands() {
        assert_eq!(
            commands("if true; then FOO=1 BAR+=\"a b\" rm x; elif ! ls; then :; fi"),
            ["true", "rm x", "ls", ":"]
        );
        assert_eq!(commands("for f in *; do rm \"$f\"; done"), ["rm \"$f\""]);
        assert_eq!(
            commands("while read l; do echo $l; done < f"),
            ["read l", "echo $l"]
        );
        assert_eq!(commands(">out 2>&1 echo hi"), ["echo hi"]);
        assert_eq!(commands("2>&1>log <<-EOF make\nEOF"), ["make"]);
        assert_eq!(commands("x=$(rm y)"), ["rm y"]);
        assert_eq!(commands("a[ i > 0 ]=1 b[\"]\"]+=2 rm z"), ["rm z"]);
        assert_eq!(commands("x=1 &>a[y rm z"), ["rm z"]);
        assert_eq!(commands("x=${y:-a b} rm z"), ["rm z"]);
        assert_eq!(commands("time make"), ["make"]);
        assert_eq!(
            commands("[[ -d b && ( -f x || $(rm y) ) ]] && echo ok"),
            ["[[ -d b && ( -f x || $(rm y) ) ]]", "rm y", "echo ok"]
        );
        assert_eq!(
            commands("arr=(a \"b;c\" $(rm y)); declare -a xs+=(1 2) && ls"),
            ["rm y", "declare -a xs+=(1 2)", "ls"]
        );
    }

    #[test]
    fn command_names_are_unquoted_unless_they_expand() {
        assert_eq!(
            commands(r#"\rm -rf x; 'rm' y; r""m z; "git" status"#),
            ["rm -rf x", "rm y", "rm z", "git status"]
        );
        assert_eq!(commands("cmd<<EOF\nEOF")[0], "cmd<<EOF");
        assert_eq!(commands("cmd&>log; \\rm>x y"), ["cmd&>log", "rm>x y"]);
        assert_eq!(commands("\\\n  ls -l \\\n  /tmp"), ["ls -l   /tmp"]);
        // Expansions and names with blanks are matched as written.
        assert_eq!(
            commands(r#""$TOOL" x; git\ status; `which rm` y"#),
            [r#""$TOOL" x"#, r"git\ status", "`which rm` y", "which rm"]
        );
        assert_eq!(commands("<< x$[ 1 ]= rm z"), ["rm z"]);
        // An empty process substitution expands to nothing in bash.
        assert_eq!(commands(">( )rm x"), [">( )rm x"]);
        // `[[` and `((` are keywords only as the first word of a command.
        assert_eq!(commands("[[x && rm y"), ["[[x", "rm y"]);
        assert_eq!(commands(">f [[ a && rm y ]]"), ["[[ a", "rm y ]]"]);
        assert_eq!(commands("arr=( a]] b) rm z"), ["rm z"]);
    }

    #[test]
    fn untraceable_syntax_marks_the_split_incomplete() {
        for line in [
            "a[x&&y]= rm -rf z",
            "x=${y:-a;b} rm z",
            "echo a[1;rm x]",
            "echo `echo \\`rm x\\``",
            "echo `printf '%s' x`",
            "echo `true #`; rm -rf x",
            "echo \"$(case x in a) rm y;; esac)\"",
            &format!(
                "{}x{}",
                "$(".repeat(MAX_DEPTH + 1),
                ")".repeat(MAX_DEPTH + 1)
            ),
        ] {
            assert!(!split(line).complete, "{line:?}");
        }
        assert!(split("echo `date` $(ls)").complete);
        assert!(split("arr[0]=x; [[ -f a && -d b ]] && ls").complete);
    }

    #[test]
    fn arbitrary_input_never_panics() {
        let sample = "a'b\"c$(d`e\\f)g<<h\n$((i)) $[j] é\\é ${k} #l\n<(m)|&n;o&&p||q";
        for start in 0..sample.len() {
            for end in start..=sample.len() {
                if let (Some(_), Some(_)) = (sample.get(start..), sample.get(..end)) {
                    split(&sample[start..end]);
                }
            }
        }
        for byte in 0..=255u8 {
            split(&String::from_utf8_lossy(&[byte; 3]));
        }
    }
}
