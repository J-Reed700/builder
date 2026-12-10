//! Walks the lexed tokens and reports every command the line may run.

use super::Resolution;
use super::lexer::*;
use super::tables::*;
use super::{is_shell, program_name};

/// The index of the first word at or after `from` that is not one of the
/// options in `spec`, or `Err` for an option `spec` does not describe, whose
/// arity is therefore unknown.
pub(super) fn skip_options(spec: &Options, words: &[&Word], from: usize) -> Result<usize, String> {
    let mut index = from;
    while let Some(word) = words.get(index) {
        let text = word.text.as_str();
        if text == "--" {
            return Ok(index + 1);
        }
        if let Some(long) = text.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((name, _)) => (name, true),
                None => (long, false),
            };
            if spec.long_flags.contains(&name) || (attached && spec.long_values.contains(&name)) {
                index += 1;
            } else if spec.long_values.contains(&name) {
                index += 2;
            } else {
                return Err(format!("the option `{text}`"));
            }
            continue;
        }
        if text.starts_with('+') && spec.plus {
            index += 1;
            continue;
        }
        let Some(cluster) = text.strip_prefix('-').filter(|rest| !rest.is_empty()) else {
            return Ok(index);
        };
        if spec.numeric && cluster.chars().all(|c| c.is_ascii_digit()) {
            index += 1;
            continue;
        }
        let mut next = index + 1;
        for (offset, flag) in cluster.char_indices() {
            if spec.short_flags.contains(flag) {
                continue;
            }
            let attached = offset + flag.len_utf8() < cluster.len();
            if spec.short_values.contains(flag) {
                next = if attached { index + 1 } else { index + 2 };
            } else if !spec.short_optional.contains(flag) {
                return Err(format!("the option `{text}`"));
            }
            break;
        }
        index = next;
    }
    Ok(index.min(words.len()))
}

pub(super) const MAX_DEPTH: usize = 8;

pub(super) struct Resolver {
    pub(super) case_insensitive: bool,
    pub(super) out: Resolution,
}

impl Resolver {
    fn opaque(&mut self, reason: impl Into<String>) {
        self.out.opaque.push(reason.into());
    }

    /// Resolve a whole line: an argument to `sh -c`, a substitution, or the
    /// command line itself.
    pub(super) fn line(&mut self, line: &str, depth: usize) {
        if depth > MAX_DEPTH {
            self.opaque("commands nested too deeply to follow");
            return;
        }
        let lexed = lex(line);
        if lexed.malformed {
            self.opaque("shell syntax that does not parse (an unclosed quote or bracket)");
        }
        for nested in &lexed.nested {
            self.line(nested, depth + 1);
        }
        self.statements(&lexed.tokens, depth);
    }

    fn statements(&mut self, tokens: &[Token], depth: usize) {
        let mut modes: Vec<Case> = Vec::new();
        let mut subshells = 0usize;
        let mut at = 0;
        while at < tokens.len() {
            match (modes.last_mut(), &tokens[at]) {
                (Some(mode @ Case::Subject), Token::Word(word)) => {
                    if word.is_keyword("in") {
                        *mode = Case::Patterns;
                    }
                    at += 1;
                }
                (Some(Case::Subject), _) => at += 1,
                (Some(Case::Patterns), token) => {
                    match token {
                        Token::Word(word) if word.is_keyword("esac") => {
                            modes.pop();
                        }
                        Token::Op(Op::Close) => {
                            modes.pop();
                            modes.push(Case::Arm(0));
                        }
                        _ => {}
                    }
                    at += 1;
                }
                (top, Token::Op(Op::Open)) => {
                    match top {
                        Some(Case::Arm(parens)) => *parens += 1,
                        _ => subshells += 1,
                    }
                    at += 1;
                }
                (top, Token::Op(Op::Close)) => {
                    match top {
                        Some(Case::Arm(parens)) if *parens > 0 => *parens -= 1,
                        Some(_) => self.opaque("an unbalanced `)`"),
                        None if subshells > 0 => subshells -= 1,
                        None => self.opaque("an unbalanced `)`"),
                    }
                    at += 1;
                }
                (_, Token::Op(Op::CaseEnd)) => {
                    if matches!(modes.last(), Some(Case::Arm(_))) {
                        modes.pop();
                        modes.push(Case::Patterns);
                    }
                    at += 1;
                }
                (_, Token::Word(_) | Token::Op(Op::Redirect)) => {
                    let (words, next) = collect(tokens, at);
                    at = next;
                    self.statement(&words, tokens, &mut at, &mut modes, depth);
                }
                (_, Token::Op(_)) => at += 1,
            }
        }
    }

    /// One simple command or keyword statement: strip the reserved words that
    /// introduce or close compound commands, then resolve what is left.
    fn statement(
        &mut self,
        words: &[&Word],
        tokens: &[Token],
        at: &mut usize,
        modes: &mut Vec<Case>,
        depth: usize,
    ) {
        let mut words = words;
        let mut defines_function = false;
        while let Some(first) = words.first() {
            if first.quoted {
                break;
            }
            match first.text.as_str() {
                "if" | "then" | "elif" | "else" | "fi" | "while" | "until" | "do" | "done"
                | "{" | "}" | "!" => words = &words[1..],
                "function" => {
                    defines_function = true;
                    words = words.get(2..).unwrap_or(&[]);
                }
                "esac" => {
                    if matches!(modes.last(), Some(Case::Arm(_))) {
                        modes.pop();
                    }
                    words = &words[1..];
                }
                "for" | "select" => return,
                "case" => {
                    modes.push(if words.iter().skip(1).any(|word| word.is_keyword("in")) {
                        Case::Patterns
                    } else {
                        Case::Subject
                    });
                    return;
                }
                _ => break,
            }
        }
        let function_header = matches!(
            (tokens.get(*at), tokens.get(*at + 1)),
            (Some(Token::Op(Op::Open)), Some(Token::Op(Op::Close)))
        );
        if function_header && (defines_function || words.len() == 1) {
            *at += 2;
            return;
        }
        if defines_function && words.is_empty() {
            return;
        }
        self.command(words, depth);
    }

    /// Resolve a command whose words are known, whatever wraps it.
    fn command(&mut self, words: &[&Word], depth: usize) {
        let Some(first) = words.first() else {
            return;
        };
        if first.dynamic {
            self.opaque("a command named by an expansion");
            return;
        }
        let mut program = program_name(&first.text).to_owned();
        if self.case_insensitive {
            program.make_ascii_lowercase();
        }
        if program.is_empty() {
            return;
        }
        self.out
            .commands
            .push(argv(&program, words.iter().skip(1).copied()));
        if is_shell(&program) {
            self.shell(&program, words, depth);
        } else if OPAQUE_BUILTINS.contains(&program.as_str()) {
            self.opaque(format!(
                "`{program}`, which runs text this line does not contain"
            ));
        } else if OPAQUE_LAUNCHERS.contains(&program.as_str()) {
            self.opaque(format!(
                "`{program}`, which runs commands this tool cannot follow"
            ));
        } else if program == "find" {
            self.find(words, depth);
        } else if let Some(wrapper) = WRAPPERS.iter().find(|wrapper| wrapper.name == program) {
            self.wrapper(wrapper, words, depth);
        } else if let Some((_, options)) = SUBCOMMAND_CLIS.iter().find(|(name, _)| *name == program)
        {
            self.subcommand(&program, options, words);
        }
    }

    fn wrapper(&mut self, wrapper: &Wrapper, words: &[&Word], depth: usize) {
        let mut at = match skip_options(&wrapper.options, words, 1) {
            Ok(at) => at,
            Err(what) => {
                self.opaque(format!(
                    "{what} of `{}`, which is not understood",
                    wrapper.name
                ));
                return;
            }
        };
        let options_end = at;
        while wrapper.assignments && words.get(at).is_some_and(|word| word.assignment) {
            at += 1;
        }
        at = (at + wrapper.positional).min(words.len());
        let inner = &words[at..];
        if inner.is_empty() {
            return;
        }
        if wrapper.shell_string {
            let joined = inner
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            self.line(&joined, depth + 1);
            return;
        }
        if wrapper.name == "xargs" && names_replacement(&words[1..options_end], &inner[0].text) {
            self.opaque("an `xargs` command that is its input");
            return;
        }
        self.command(inner, depth);
    }

    fn subcommand(&mut self, program: &str, options: &Options, words: &[&Word]) {
        match skip_options(options, words, 1) {
            Ok(1) => {}
            Ok(at) => self
                .out
                .commands
                .push(argv(program, words[at.min(words.len())..].iter().copied())),
            Err(what) => self.opaque(format!(
                "{what} before the `{program}` subcommand, which is not understood"
            )),
        }
    }

    /// The command of every `-exec`, `-execdir`, `-ok` and `-okdir`.
    fn find(&mut self, words: &[&Word], depth: usize) {
        let mut at = 1;
        while at < words.len() {
            if !matches!(
                words[at].text.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir"
            ) {
                at += 1;
                continue;
            }
            let end = words[at + 1..]
                .iter()
                .position(|word| matches!(word.text.as_str(), ";" | "+"))
                .map_or(words.len(), |offset| at + 1 + offset);
            self.command(&words[at + 1..end], depth);
            at = end + 1;
        }
    }

    /// A shell is understood only when it is given its program as one string
    /// (`-c`), which is parsed in turn. A script file, standard input and a
    /// here-document are text this line does not contain.
    fn shell(&mut self, program: &str, words: &[&Word], depth: usize) {
        let mut at = 1;
        while let Some(word) = words.get(at) {
            let text = word.text.as_str();
            if matches!(text, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
                at += 2;
            } else if let Some(cluster) = text.strip_prefix('-')
                && !cluster.starts_with('-')
                && cluster.contains('c')
            {
                if let Some(script) = words.get(at + 1) {
                    if script.dynamic {
                        self.opaque(format!("a `{program} -c` string built by an expansion"));
                    }
                    self.line(&script.text, depth + 1);
                    return;
                }
                break;
            } else if text != "--" && (text.starts_with('-') || text.starts_with('+')) {
                at += 1;
            } else {
                break;
            }
        }
        self.opaque(format!("`{program}` reading a script or standard input"));
    }
}

/// Whether `-I`, `-i` or `--replace` in `options` names a replacement string
/// that `command` contains, which makes the command word come from input.
pub(super) fn names_replacement(options: &[&Word], command: &str) -> bool {
    options.iter().enumerate().any(|(index, word)| {
        let text = word.text.as_str();
        let replacement = if text == "-I" {
            options.get(index + 1).map(|next| next.text.as_str())
        } else if let Some(attached) = text.strip_prefix("-I") {
            Some(attached)
        } else if let Some(attached) = text.strip_prefix("--replace=") {
            Some(attached)
        } else if text == "-i" || text == "--replace" || text.starts_with("-i") {
            Some("{}")
        } else {
            None
        };
        replacement
            .is_some_and(|replacement| !replacement.is_empty() && command.contains(replacement))
    })
}

pub(super) fn argv<'a>(program: &str, rest: impl Iterator<Item = &'a Word>) -> Vec<String> {
    std::iter::once(program.to_owned())
        .chain(rest.map(|word| word.text.clone()))
        .collect()
}

/// The words of the command that starts at `at`, with leading assignments and
/// redirections dropped, and the index after it.
pub(super) fn collect(tokens: &[Token], mut at: usize) -> (Vec<&Word>, usize) {
    let mut words: Vec<&Word> = Vec::new();
    loop {
        match tokens.get(at) {
            Some(Token::Word(word)) => {
                if !(words.is_empty() && word.assignment) {
                    words.push(word);
                }
                at += 1;
            }
            Some(Token::Op(Op::Redirect)) => {
                at += 1;
                if matches!(tokens.get(at), Some(Token::Word(_))) {
                    at += 1;
                }
            }
            _ => return (words, at),
        }
    }
}
