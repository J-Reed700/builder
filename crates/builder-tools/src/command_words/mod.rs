//! Which commands a shell command line may run.
//!
//! [`resolve`] reads a line the way a POSIX shell does and returns every
//! command it may run, so a rule written for `rm` or `git push` can be checked
//! against what would actually execute and not against how it was spelled:
//!
//! - quoting, backslashes and line continuations are removed, and a path is
//!   reduced to its program name (`/bin/"r"m` is `rm`);
//! - every segment of `;`, `&&`, `||`, `|`, `&` and newlines is a command, and
//!   so is everything inside `$( )`, backticks, `<( )`, subshells, groups,
//!   `if`/`while`/`until`/`for`/`case` bodies, functions and here-document
//!   bodies that the shell expands;
//! - wrappers are seen through, with their own options and arguments
//!   (`timeout 5 nice -n 5 rm x` runs `rm x`), and so are `find -exec` and
//!   `sh -c 'string'`, whose string is parsed in turn;
//! - the global options of a subcommand CLI are skipped to reach the
//!   subcommand (`git -C . push` is `git push`).
//!
//! # What the resolver cannot see
//!
//! A line is never guessed at. What the resolver cannot determine statically
//! is reported in [`Resolution::opaque`], and that is the one way it says so: a
//! command named by an expansion, `eval`, `source`, a shell reading a script or
//! standard input, a launcher or an interpreter given code, `xargs` fed a
//! command, a git setting or subcommand that names a program, an option it does
//! not understand, text that does not parse. The program such a payload runs is
//! not on the line, so a caller that has rules cannot refuse it, only ask, and
//! only when the line gives a reason to: when any word of the whole line is the
//! program a rule starts with ([`mentioned_programs`]).
//!
//! A command that is resolved statically ([`Resolution::commands`]) can be
//! matched, and so refused.
//!
//! What is outside a command line altogether (a script file, a Makefile, a
//! shell function or alias defined elsewhere, an `npm` script) is not
//! resolved and is not reported either.

/// The commands a line may run, and what could not be resolved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resolution {
    /// One entry per command that may run: the program name, then its
    /// arguments. A wrapper contributes an entry for itself and one for what it
    /// runs, and a subcommand CLI one for its subcommand without global options.
    pub commands: Vec<Vec<String>>,
    /// What part of the line could not be known, as a phrase for a message
    /// (`` `eval`, which runs text this line does not contain ``), one entry per
    /// occurrence.
    pub opaque: Vec<String>,
    /// What could not be known whatever the rest of the line says: a command
    /// named by an expansion (`$x$y`), inline code that starts commands
    /// (`awk 'BEGIN{system(..)}'`, `sed 1e`, `make -f -`). Unlike
    /// [`opaque`](Self::opaque), it is not tied to a program the line names,
    /// because the name is exactly what is hidden.
    pub blind: Vec<String>,
}

/// Every program a line names, for a payload that cannot be seen: its words split at
/// anything that is not part of a name, reduced to a program name and
/// lowercased, so `X=rm`, `rm)` and `/bin/RM` all name `rm`.
pub fn mentioned_programs(line: &str) -> impl Iterator<Item = String> + '_ {
    line.split(|c: char| !(c.is_alphanumeric() || "._-+/\\".contains(c)))
        .filter(|word| !word.is_empty())
        .map(|word| program_name(word).to_ascii_lowercase())
}

/// Resolve `line`. Program names are always lowercased, because `RM` runs `rm`
/// on a case-insensitive volume wherever the workspace lives, and reading it as
/// `rm` where it does not only over-matches a rule.
pub fn resolve(line: &str) -> Resolution {
    let mut resolver = Resolver {
        out: Resolution::default(),
    };
    resolver.line(line, 0);
    resolver.out
}

/// The program a command word names: the directory dropped from a path
/// (`/bin/sh` is `sh`). The word must already be free of quotes.
///
/// A Windows executable suffix (`.exe`, `.cmd`, `.bat`, `.com`) is dropped, so
/// `rm.exe` is `rm`.
pub fn program_name(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    for suffix in [".exe", ".cmd", ".bat", ".com"] {
        if name.len() > suffix.len()
            && name.is_char_boundary(name.len() - suffix.len())
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            return &name[..name.len() - suffix.len()];
        }
    }
    name
}

/// The program a command word names once quotes and backslashes are removed
/// (`/bin/"sh"` is `sh`). `None` when the word is not a literal name because it
/// contains an expansion, glob, assignment, redirection or other shell
/// metacharacter, so what runs cannot be known.
pub fn literal_program(word: &str) -> Option<String> {
    let literal: String = word
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\'))
        .collect();
    if literal.contains([
        '$', '`', '*', '?', '[', ']', '{', '}', '~', '=', '<', '>', '(', ')',
    ]) {
        return None;
    }
    Some(program_name(&literal).to_owned())
}

/// Whether running `program` runs other commands it is given, so that
/// approving the program approves them too: shells, the wrappers [`resolve`]
/// unwraps, the launchers it cannot see through, and `eval`, `source` and `.`.
pub fn runs_other_commands(program: &str) -> bool {
    let program = canonical(program);
    is_shell(program)
        || WRAPPERS.iter().any(|wrapper| wrapper.name == program)
        || OPAQUE_LAUNCHERS.contains(&program)
        || LAUNCHERS.contains(&program)
        || SUBCOMMAND_CLIS
            .iter()
            .any(|(name, options)| *name == program && options.starts_command)
        || OPAQUE_BUILTINS.contains(&program)
}

/// Whether `name` is a subcommand git itself provides.
pub fn is_git_subcommand(name: &str) -> bool {
    GIT_SUBCOMMANDS.contains(&name)
        || (cfg!(windows) && GIT_FOR_WINDOWS_SUBCOMMANDS.contains(&name))
}

/// One shell word lexed from a simple (single-command) line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleWord {
    /// Word text after quote removal.
    pub text: String,
    /// True if any part of the word was quoted or backslash-escaped.
    pub quoted: bool,
    /// True if the word contains an expansion or glob metacharacter.
    pub dynamic: bool,
    /// True if the word is an unquoted `NAME=value` assignment.
    pub assignment: bool,
}

/// Returns `true` if `line` contains any unquoted shell control/chaining
/// operator (`;`, `&&`, `||`, `|`, `&`, `(`, `)`, newline, carriage return),
/// redirection/heredoc (`<`, `>`, `<<`), command/process substitution
/// (`$(...)`, `` `...` ``, `<(...)`, `>(...)`), or malformed quoting/substitution,
/// using the shared POSIX lexer.
pub fn has_unquoted_control_operator(line: &str) -> bool {
    let lexed = lexer::lex(line);
    lexed.malformed
        || !lexed.nested.is_empty()
        || lexed.has_heredoc
        || lexed.has_unquoted_cr
        || lexed
            .tokens
            .iter()
            .any(|token| matches!(token, lexer::Token::Op(_)))
}

/// Lex `line` as a single simple shell command (no control operators,
/// redirections, substitutions, or malformed quoting). Returns `None` if the
/// line is empty, compound, or malformed.
pub fn simple_command_words(line: &str) -> Option<Vec<SimpleWord>> {
    let lexed = lexer::lex(line);
    if lexed.malformed || !lexed.nested.is_empty() || lexed.has_heredoc || lexed.has_unquoted_cr {
        return None;
    }
    let mut words = Vec::with_capacity(lexed.tokens.len());
    for token in lexed.tokens {
        match token {
            lexer::Token::Op(_) => return None,
            lexer::Token::Word(word) => words.push(SimpleWord {
                text: word.text,
                quoted: word.quoted,
                dynamic: word.dynamic,
                assignment: word.assignment,
            }),
        }
    }
    (!words.is_empty()).then_some(words)
}

/// Whether `program` is a command-line tool whose subcommand follows its global
/// options (`git`, `cargo`, `docker`).
pub fn is_subcommand_cli(program: &str) -> bool {
    SUBCOMMAND_CLIS.iter().any(|(name, _)| *name == program)
}

fn is_shell(program: &str) -> bool {
    SHELLS.contains(&program)
}

use resolver::*;
use tables::*;

mod lexer;
mod resolver;
mod tables;

#[cfg(test)]
mod tests;
