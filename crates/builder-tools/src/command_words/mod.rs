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
//! Whatever cannot be known statically is reported in [`Resolution::opaque`]
//! instead of being guessed: a command named by an expansion, `eval`, a shell
//! that reads a script from a file or from standard input, a launcher this
//! module cannot see through, an option it does not understand, or text it
//! cannot parse. A caller that must be sure treats `opaque` as "ask".
//!
//! Code that runs inside an interpreter (`python -c`), a script, a Makefile, an
//! alias or a shell function defined elsewhere is outside what a command line
//! states, and is not resolved.

/// The commands a line may run, and what could not be resolved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resolution {
    /// One entry per command that may run: the program name, then its
    /// arguments. A wrapper contributes an entry for itself and one for what it
    /// runs, and a subcommand CLI one for its subcommand without global options.
    pub commands: Vec<Vec<String>>,
    /// Why part of the line cannot be known, one reason per occurrence.
    pub opaque: Vec<String>,
}

/// Resolve `line`. With `case_insensitive`, program names are lowercased, for a
/// filesystem where `RM` runs `rm`.
pub fn resolve(line: &str, case_insensitive: bool) -> Resolution {
    let mut resolver = Resolver {
        case_insensitive,
        out: Resolution::default(),
    };
    resolver.line(line, 0);
    resolver.out
}

/// The program a command word names: the directory dropped from a path
/// (`/bin/sh` is `sh`). The word must already be free of quotes.
pub fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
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
    is_shell(program)
        || WRAPPERS.iter().any(|wrapper| wrapper.name == program)
        || OPAQUE_LAUNCHERS.contains(&program)
        || OPAQUE_BUILTINS.contains(&program)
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
