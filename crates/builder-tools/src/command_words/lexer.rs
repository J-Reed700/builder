//! Reads a shell command line into words, operators and here-documents.

/// Where a `case` statement the parser is inside has got to.
pub(super) enum Case {
    /// Between `case` and `in`.
    Subject,
    /// Between `in` or `;;` and the `)` that ends the patterns.
    Patterns,
    /// A case arm's commands, with the subshell parentheses open inside it.
    Arm(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Token {
    Word(Word),
    Op(Op),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Op {
    Newline,
    Semi,
    /// `;;`, `;&` or `;;&`.
    CaseEnd,
    And,
    Or,
    Pipe,
    Background,
    Open,
    Close,
    /// A redirection operator; the word after it is its target.
    Redirect,
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub(super) struct Word {
    /// The word after quote removal. An expansion keeps its source text, so a
    /// string handed to a shell parses as it was written.
    pub(super) text: String,
    /// Part of the word is an expansion or a glob, so what it names is unknown.
    pub(super) dynamic: bool,
    /// Part of the word is quoted or escaped, so it is never a reserved word.
    pub(super) quoted: bool,
    /// A `NAME=value` assignment.
    pub(super) assignment: bool,
}

impl Word {
    pub(super) fn is_keyword(&self, keyword: &str) -> bool {
        !self.quoted && self.text == keyword
    }
}

#[derive(Default)]
pub(super) struct Lexed {
    pub(super) tokens: Vec<Token>,
    /// The text of every substitution found, to be resolved as lines.
    pub(super) nested: Vec<String>,
    pub(super) malformed: bool,
    pub(super) has_heredoc: bool,
    pub(super) has_unquoted_cr: bool,
}

pub(super) fn lex(input: &str) -> Lexed {
    lex_at(input, 0)
}

fn lex_at(input: &str, depth: usize) -> Lexed {
    let mut lexer = Lexer {
        chars: input.chars().collect(),
        at: 0,
        depth,
        out: Lexed::default(),
        heredocs: Vec::new(),
    };
    lexer.run();
    lexer.out
}

pub(super) struct Heredoc {
    pub(super) delimiter: String,
    pub(super) expands: bool,
    pub(super) strip_tabs: bool,
}

pub(super) struct Lexer {
    pub(super) chars: Vec<char>,
    pub(super) at: usize,
    pub(super) depth: usize,
    pub(super) out: Lexed,
    pub(super) heredocs: Vec<Heredoc>,
}

impl Lexer {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn op(&mut self, op: Op, width: usize) {
        self.at += width;
        self.out.tokens.push(Token::Op(op));
    }

    fn run(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' => self.at += 1,
                '\r' => {
                    self.out.has_unquoted_cr = true;
                    self.at += 1;
                }
                '\\' if self.peek_at(1) == Some('\n') => self.at += 2,
                '\n' => {
                    self.op(Op::Newline, 1);
                    self.read_heredocs();
                }
                '#' => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                ';' => {
                    let width = if self.peek_at(1) == Some(';') && self.peek_at(2) == Some('&') {
                        3
                    } else if matches!(self.peek_at(1), Some(';' | '&')) {
                        2
                    } else {
                        1
                    };
                    self.op(if width > 1 { Op::CaseEnd } else { Op::Semi }, width);
                }
                '&' => match self.peek_at(1) {
                    Some('&') => self.op(Op::And, 2),
                    Some('>') => {
                        self.at += 1;
                        self.redirect();
                    }
                    _ => self.op(Op::Background, 1),
                },
                '|' => match self.peek_at(1) {
                    Some('|') => self.op(Op::Or, 2),
                    Some('&') => self.op(Op::Pipe, 2),
                    _ => self.op(Op::Pipe, 1),
                },
                '(' => self.op(Op::Open, 1),
                ')' => self.op(Op::Close, 1),
                '<' | '>' => self.redirect(),
                _ => self.word(),
            }
        }
    }

    fn redirect(&mut self) {
        let c = self.peek();
        let next = self.peek_at(1);
        if next == Some('(') {
            // Process substitution: the command inside runs.
            self.at += 1;
            self.parenthesized();
            self.out.tokens.push(Token::Word(Word {
                dynamic: true,
                ..Word::default()
            }));
            return;
        }
        if c == Some('<') && next == Some('<') && self.peek_at(2) != Some('<') {
            self.at += 2;
            self.heredoc_header();
            return;
        }
        self.at += 1;
        while matches!(self.peek(), Some('<' | '>' | '&' | '|')) {
            self.at += 1;
        }
        self.out.tokens.push(Token::Op(Op::Redirect));
    }

    /// After `<<`: the delimiter word, whose body follows the next newline.
    fn heredoc_header(&mut self) {
        self.out.has_heredoc = true;
        let strip_tabs = self.peek() == Some('-');
        if strip_tabs {
            self.at += 1;
        }
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
        let start = self.out.tokens.len();
        self.word();
        let Some(Token::Word(word)) = self.out.tokens.get(start) else {
            return;
        };
        let (delimiter, expands) = (word.text.clone(), !word.quoted);
        self.out.tokens.truncate(start);
        self.heredocs.push(Heredoc {
            delimiter,
            expands,
            strip_tabs,
        });
    }

    fn read_heredocs(&mut self) {
        for heredoc in std::mem::take(&mut self.heredocs) {
            let mut body = String::new();
            while self.at < self.chars.len() {
                let end = self.chars[self.at..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(self.chars.len(), |offset| self.at + offset);
                let line: String = self.chars[self.at..end].iter().collect();
                self.at = (end + 1).min(self.chars.len());
                let compared = if heredoc.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line.as_str()
                };
                if compared == heredoc.delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            if heredoc.expands {
                self.expansions_in(&body);
            }
        }
    }

    /// Record the substitutions in text the shell expands without word
    /// splitting, such as a here-document body.
    fn expansions_in(&mut self, text: &str) {
        if self.depth >= super::resolver::MAX_DEPTH {
            self.out.malformed = true;
            return;
        }
        let mut inner = Lexer {
            chars: text.chars().collect(),
            at: 0,
            depth: self.depth + 1,
            out: Lexed::default(),
            heredocs: Vec::new(),
        };
        while let Some(c) = inner.peek() {
            match c {
                '\\' => inner.at += 2,
                '$' if inner.peek_at(1) == Some('(') => {
                    inner.command_substitution();
                }
                '$' if inner.peek_at(1) == Some('{') => {
                    inner.parameter_expansion();
                }
                '`' => {
                    inner.backtick();
                }
                _ => inner.at += 1,
            }
        }
        self.out.nested.append(&mut inner.out.nested);
        self.out.malformed |= inner.out.malformed;
    }

    /// The index of the `)` that closes the one before `from`.
    fn matching_close(&self, from: usize) -> Option<usize> {
        let mut depth = 1;
        let mut at = from;
        while let Some(&c) = self.chars.get(at) {
            match c {
                '\\' => at += 1,
                '\'' => {
                    at += 1;
                    while self.chars.get(at).is_some_and(|&c| c != '\'') {
                        at += 1;
                    }
                }
                '"' => {
                    at += 1;
                    while let Some(&c) = self.chars.get(at) {
                        match c {
                            '\\' => at += 1,
                            '"' => break,
                            _ => {}
                        }
                        at += 1;
                    }
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at);
                    }
                }
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// At the `(` of `$(`, `<(` or `>(`: record the command inside and move
    /// past it. Returns its source text.
    fn parenthesized(&mut self) -> String {
        let start = self.at + 1;
        let Some(end) = self.matching_close(start) else {
            self.out.malformed = true;
            let source = self.chars[self.at..].iter().collect();
            self.at = self.chars.len();
            return source;
        };
        self.out
            .nested
            .push(self.chars[start..end].iter().collect());
        let source = self.chars[self.at..=end].iter().collect();
        self.at = end + 1;
        source
    }

    /// At `$(`. Returns the source text.
    fn command_substitution(&mut self) -> String {
        self.at += 1;
        format!("${}", self.parenthesized())
    }

    /// At `${`: find the `}`, and record what the expansion can run.
    fn parameter_expansion(&mut self) -> String {
        let start = self.at + 2;
        let mut depth = 1;
        let mut end = start;
        while let Some(&c) = self.chars.get(end) {
            match c {
                '\\' => end += 1,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            end += 1;
        }
        if depth != 0 {
            self.out.malformed = true;
            let source = self.chars[self.at..].iter().collect();
            self.at = self.chars.len();
            return source;
        }
        if self.depth >= super::resolver::MAX_DEPTH {
            self.out.malformed = true;
        } else {
            let inner: String = self.chars[start..end].iter().collect();
            let lexed = lex_at(&inner, self.depth + 1);
            self.out.nested.extend(lexed.nested);
            self.out.malformed |= lexed.malformed;
        }
        let source = self.chars[self.at..=end].iter().collect();
        self.at = end + 1;
        source
    }

    /// At a backtick. Returns the source text.
    fn backtick(&mut self) -> String {
        let start = self.at + 1;
        let mut inner = String::new();
        let mut at = start;
        while let Some(&c) = self.chars.get(at) {
            match c {
                '`' => {
                    self.out.nested.push(inner);
                    let source = self.chars[self.at..=at].iter().collect();
                    self.at = at + 1;
                    return source;
                }
                '\\' if matches!(self.chars.get(at + 1), Some('`' | '\\' | '$')) => {
                    inner.push(self.chars[at + 1]);
                    at += 2;
                }
                _ => {
                    inner.push(c);
                    at += 1;
                }
            }
        }
        self.out.malformed = true;
        let source = self.chars[self.at..].iter().collect();
        self.at = self.chars.len();
        source
    }

    fn word(&mut self) {
        let mut word = Word::default();
        let mut brace = false;
        let mut seen_equals = false;
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                '\\' => match self.peek_at(1) {
                    Some('\n') => self.at += 2,
                    Some(escaped) => {
                        word.quoted = true;
                        word.text.push(escaped);
                        self.at += 2;
                    }
                    None => {
                        word.text.push('\\');
                        self.at += 1;
                    }
                },
                '\'' => {
                    word.quoted = true;
                    self.at += 1;
                    loop {
                        match self.peek() {
                            Some('\'') => break,
                            Some(c) => word.text.push(c),
                            None => {
                                self.out.malformed = true;
                                break;
                            }
                        }
                        self.at += 1;
                    }
                    self.at += 1;
                }
                '"' => {
                    word.quoted = true;
                    self.at += 1;
                    self.double_quoted(&mut word);
                }
                '$' => self.dollar(&mut word, false),
                '`' => {
                    word.dynamic = true;
                    let source = self.backtick();
                    word.text.push_str(&source);
                }
                '*' | '?' | '[' => {
                    word.dynamic = true;
                    word.text.push(c);
                    self.at += 1;
                }
                '{' => {
                    brace = true;
                    word.text.push(c);
                    self.at += 1;
                }
                '=' => {
                    if !seen_equals {
                        seen_equals = true;
                        let name = word.text.strip_suffix('+').unwrap_or(&word.text);
                        word.assignment = !word.quoted
                            && !name.is_empty()
                            && !name.starts_with(|c: char| c.is_ascii_digit())
                            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    }
                    word.text.push(c);
                    self.at += 1;
                }
                _ => {
                    word.text.push(c);
                    self.at += 1;
                }
            }
        }
        if brace && word.text != "{" {
            word.dynamic = true;
        }
        // `[` and `[[` are the test commands, not globs.
        if !word.quoted && matches!(word.text.as_str(), "[" | "[[") {
            word.dynamic = false;
        }
        let io_number = !word.text.is_empty()
            && !word.dynamic
            && !word.quoted
            && word.text.chars().all(|c| c.is_ascii_digit())
            && matches!(self.peek(), Some('<' | '>'));
        if !io_number {
            self.out.tokens.push(Token::Word(word));
        }
    }

    /// At a `$`. Inside double quotes `$'` and `$"` are not quoting forms.
    fn dollar(&mut self, word: &mut Word, in_double_quotes: bool) {
        match self.peek_at(1) {
            Some('(') => {
                word.dynamic = true;
                let source = self.command_substitution();
                word.text.push_str(&source);
            }
            Some('{') => {
                word.dynamic = true;
                let source = self.parameter_expansion();
                word.text.push_str(&source);
            }
            Some('\'') if !in_double_quotes => {
                word.quoted = true;
                self.at += 2;
                let mut raw = String::new();
                while let Some(c) = self.peek() {
                    if c == '\'' {
                        break;
                    }
                    raw.push(c);
                    if c == '\\' {
                        self.at += 1;
                        if let Some(escaped) = self.peek() {
                            raw.push(escaped);
                        }
                    }
                    self.at += 1;
                }
                self.at += 1;
                word.text.push_str(&decode_ansi_c(&raw));
            }
            Some('"') if !in_double_quotes => self.at += 1,
            Some(next) if next.is_alphanumeric() || "_@*#?$!-".contains(next) => {
                word.dynamic = true;
                word.text.push('$');
                word.text.push(next);
                self.at += 2;
            }
            _ => {
                word.text.push('$');
                self.at += 1;
            }
        }
    }

    /// After the opening `"`: up to and including the closing one.
    fn double_quoted(&mut self, word: &mut Word) {
        while let Some(c) = self.peek() {
            match c {
                '"' => {
                    self.at += 1;
                    return;
                }
                '\\' => match self.peek_at(1) {
                    Some('\n') => self.at += 2,
                    Some(escaped) if matches!(escaped, '$' | '`' | '"' | '\\') => {
                        word.text.push(escaped);
                        self.at += 2;
                    }
                    _ => {
                        word.text.push('\\');
                        self.at += 1;
                    }
                },
                '$' => self.dollar(word, true),
                '`' => {
                    word.dynamic = true;
                    let source = self.backtick();
                    word.text.push_str(&source);
                }
                _ => {
                    word.text.push(c);
                    self.at += 1;
                }
            }
        }
        self.out.malformed = true;
    }
}

/// The text of a `$'...'` string with its escapes decoded the way bash does, so
/// `$'\x72m'` is `rm`. Like bash, it ends at an escape that makes a NUL.
fn decode_ansi_c(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut bytes: Vec<u8> = Vec::new();
    let mut at = 0;
    let digits = |from: usize, radix: u32, most: usize| -> (u32, usize) {
        let mut value = 0;
        let mut used = 0;
        while used < most {
            match chars.get(from + used).and_then(|c| c.to_digit(radix)) {
                Some(digit) => value = value * radix + digit,
                None => break,
            }
            used += 1;
        }
        (value, used)
    };
    let push = |bytes: &mut Vec<u8>, c: char| {
        let mut buffer = [0u8; 4];
        bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
    };
    while at < chars.len() {
        let c = chars[at];
        at += 1;
        if c != '\\' {
            push(&mut bytes, c);
            continue;
        }
        let Some(&escape) = chars.get(at) else {
            bytes.push(b'\\');
            break;
        };
        at += 1;
        match escape {
            'a' => bytes.push(7),
            'b' => bytes.push(8),
            'e' | 'E' => bytes.push(27),
            'f' => bytes.push(12),
            'n' => bytes.push(b'\n'),
            'r' => bytes.push(b'\r'),
            't' => bytes.push(b'\t'),
            'v' => bytes.push(11),
            '\\' | '\'' | '"' | '?' => push(&mut bytes, escape),
            '0'..='7' => {
                let (value, used) = digits(at - 1, 8, 3);
                at = at - 1 + used;
                if value & 0xff == 0 {
                    break;
                }
                bytes.push((value & 0xff) as u8);
            }
            'x' => {
                let (value, used) = digits(at, 16, 2);
                if used == 0 {
                    bytes.extend_from_slice(b"\\x");
                } else {
                    at += used;
                    if value == 0 {
                        break;
                    }
                    bytes.push(value as u8);
                }
            }
            'u' | 'U' => {
                let (value, used) = digits(at, 16, if escape == 'u' { 4 } else { 8 });
                match (used, char::from_u32(value)) {
                    (0, _) | (_, None) => {
                        bytes.push(b'\\');
                        push(&mut bytes, escape);
                    }
                    (_, Some(decoded)) => {
                        at += used;
                        if decoded == '\0' {
                            break;
                        }
                        push(&mut bytes, decoded);
                    }
                }
            }
            'c' => match chars.get(at) {
                Some(&control) => {
                    at += 1;
                    let value = (control as u32 & 0x1f) as u8;
                    if value == 0 {
                        break;
                    }
                    bytes.push(value);
                }
                None => bytes.extend_from_slice(b"\\c"),
            },
            other => {
                bytes.push(b'\\');
                push(&mut bytes, other);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
