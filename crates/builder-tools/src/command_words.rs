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

const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "ksh", "csh", "tcsh"];

/// Launchers whose arguments run commands in ways this module does not follow.
const OPAQUE_LAUNCHERS: &[&str] = &[
    "su", "chroot", "unshare", "nsenter", "strace", "ltrace", "script", "expect", "parallel",
    "ssh", "flock",
];

/// Builtins that run text or a file the line does not contain.
const OPAQUE_BUILTINS: &[&str] = &["eval", "source", "."];

/// The options a program accepts before the word that matters to a caller: the
/// command a wrapper runs, or the subcommand of a subcommand CLI.
struct Options {
    short_flags: &'static str,
    short_values: &'static str,
    /// Short options whose value may only be attached (`-i{}`).
    short_optional: &'static str,
    long_flags: &'static [&'static str],
    long_values: &'static [&'static str],
    /// `-5` is an option (`nice -5`).
    numeric: bool,
    /// `+nightly` is an option (`cargo +nightly`).
    plus: bool,
}

const NO_OPTIONS: Options = Options {
    short_flags: "",
    short_values: "",
    short_optional: "",
    long_flags: &[],
    long_values: &[],
    numeric: false,
    plus: false,
};

/// What a subcommand CLI accepts that is not a help or version request.
const HELP_AND_VERSION: Options = Options {
    short_flags: "hV",
    long_flags: &["help", "version"],
    ..NO_OPTIONS
};

struct Wrapper {
    name: &'static str,
    options: Options,
    /// Positional arguments before the command (`timeout 5 cmd`).
    positional: usize,
    /// Leading `NAME=value` words are assignments (`env`).
    assignments: bool,
    /// The command is given to a shell as one string (`watch`).
    shell_string: bool,
}

const WRAPPER: Wrapper = Wrapper {
    name: "",
    options: NO_OPTIONS,
    positional: 0,
    assignments: false,
    shell_string: false,
};

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        name: "env",
        options: Options {
            short_flags: "i0v",
            short_values: "uC",
            long_flags: &["ignore-environment", "null", "debug"],
            long_values: &["unset", "chdir"],
            ..NO_OPTIONS
        },
        assignments: true,
        ..WRAPPER
    },
    // `-i` and `-s` run a shell and are left out, so they are not understood.
    Wrapper {
        name: "sudo",
        options: Options {
            short_flags: "AbEeHKklnPSVv",
            short_values: "ghpCDRTrtUu",
            long_flags: &[
                "askpass",
                "background",
                "preserve-env",
                "edit",
                "set-home",
                "non-interactive",
                "preserve-groups",
                "reset-timestamp",
                "remove-timestamp",
                "stdin",
                "validate",
                "version",
                "help",
                "list",
                "login-class",
            ],
            long_values: &[
                "user",
                "group",
                "host",
                "prompt",
                "chdir",
                "chroot",
                "role",
                "type",
                "other-user",
                "close-from",
                "command-timeout",
            ],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "doas",
        options: Options {
            short_flags: "n",
            short_values: "Cu",
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "nice",
        options: Options {
            short_values: "n",
            long_values: &["adjustment"],
            numeric: true,
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "ionice",
        options: Options {
            short_flags: "t",
            short_values: "cnpPu",
            long_flags: &["ignore"],
            long_values: &["class", "classdata", "pid", "pgid", "uid"],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "nohup",
        ..WRAPPER
    },
    Wrapper {
        name: "setsid",
        options: Options {
            short_flags: "cfw",
            long_flags: &["ctty", "fork", "wait"],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "timeout",
        options: Options {
            short_flags: "pv",
            short_values: "ks",
            long_flags: &["foreground", "preserve-status", "verbose"],
            long_values: &["kill-after", "signal"],
            ..NO_OPTIONS
        },
        positional: 1,
        ..WRAPPER
    },
    Wrapper {
        name: "time",
        options: Options {
            short_flags: "pvaV",
            short_values: "fo",
            long_flags: &["portability", "verbose", "append", "quiet"],
            long_values: &["format", "output"],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "command",
        options: Options {
            short_flags: "pvV",
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "builtin",
        ..WRAPPER
    },
    Wrapper {
        name: "exec",
        options: Options {
            short_flags: "cl",
            short_values: "a",
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "xargs",
        options: Options {
            short_flags: "0prtxo",
            short_values: "nILEsPda",
            short_optional: "iel",
            long_flags: &[
                "null",
                "no-run-if-empty",
                "verbose",
                "exit",
                "interactive",
                "open-tty",
                "show-limits",
                "replace",
                "eof",
            ],
            long_values: &[
                "max-args",
                "max-lines",
                "max-procs",
                "max-chars",
                "delimiter",
                "arg-file",
            ],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "stdbuf",
        options: Options {
            short_values: "ioe",
            long_values: &["input", "output", "error"],
            ..NO_OPTIONS
        },
        ..WRAPPER
    },
    Wrapper {
        name: "chrt",
        options: Options {
            short_flags: "abfimoprRv",
            short_values: "TPD",
            ..NO_OPTIONS
        },
        positional: 1,
        ..WRAPPER
    },
    Wrapper {
        name: "busybox",
        ..WRAPPER
    },
    Wrapper {
        name: "watch",
        options: Options {
            short_flags: "bcdeEgptx",
            short_values: "n",
            long_flags: &[
                "beep",
                "color",
                "no-color",
                "chgexit",
                "errexit",
                "exec",
                "no-title",
                "no-wrap",
                "precise",
                "differences",
            ],
            long_values: &["interval"],
            ..NO_OPTIONS
        },
        shell_string: true,
        ..WRAPPER
    },
];

const GIT: Options = Options {
    short_flags: "pPhv",
    short_values: "Cc",
    long_flags: &[
        "paginate",
        "no-pager",
        "no-replace-objects",
        "bare",
        "literal-pathspecs",
        "glob-pathspecs",
        "noglob-pathspecs",
        "icase-pathspecs",
        "no-optional-locks",
        "no-lazy-fetch",
        "exec-path",
        "html-path",
        "man-path",
        "info-path",
        "help",
        "version",
    ],
    long_values: &[
        "git-dir",
        "work-tree",
        "namespace",
        "super-prefix",
        "config-env",
    ],
    ..NO_OPTIONS
};

const DOCKER: Options = Options {
    short_flags: "Dhv",
    short_values: "cHl",
    long_flags: &["debug", "help", "tls", "tlsverify", "version"],
    long_values: &[
        "config",
        "context",
        "host",
        "log-level",
        "tlscacert",
        "tlscert",
        "tlskey",
    ],
    ..NO_OPTIONS
};

const NODE_PACKAGE_MANAGER: Options = Options {
    short_flags: "gshdvV",
    short_values: "wCF",
    long_flags: &[
        "silent",
        "verbose",
        "global",
        "json",
        "no-color",
        "recursive",
        "help",
        "version",
    ],
    long_values: &[
        "prefix",
        "workspace",
        "registry",
        "loglevel",
        "userconfig",
        "cache",
        "cwd",
        "dir",
        "filter",
    ],
    ..NO_OPTIONS
};

/// Subcommand CLIs and the global options each accepts before its subcommand.
const SUBCOMMAND_CLIS: &[(&str, Options)] = &[
    ("git", GIT),
    (
        "cargo",
        Options {
            short_flags: "qvVh",
            short_values: "ZC",
            long_flags: &[
                "quiet", "verbose", "version", "help", "frozen", "locked", "offline", "list",
                "explain",
            ],
            long_values: &["color", "config"],
            plus: true,
            ..NO_OPTIONS
        },
    ),
    (
        "rustup",
        Options {
            short_flags: "vqhV",
            long_flags: &["verbose", "quiet", "help", "version"],
            plus: true,
            ..NO_OPTIONS
        },
    ),
    ("docker", DOCKER),
    ("podman", DOCKER),
    (
        "kubectl",
        Options {
            short_flags: "h",
            short_values: "nsv",
            long_flags: &[
                "insecure-skip-tls-verify",
                "match-server-version",
                "warnings-as-errors",
                "help",
                "version",
            ],
            long_values: &[
                "namespace",
                "context",
                "kubeconfig",
                "server",
                "cluster",
                "user",
                "token",
                "as",
                "as-group",
                "request-timeout",
                "cache-dir",
                "certificate-authority",
                "client-certificate",
                "client-key",
                "tls-server-name",
                "username",
                "password",
                "v",
            ],
            ..NO_OPTIONS
        },
    ),
    ("npm", NODE_PACKAGE_MANAGER),
    ("pnpm", NODE_PACKAGE_MANAGER),
    ("yarn", NODE_PACKAGE_MANAGER),
    ("apt", HELP_AND_VERSION),
    ("brew", HELP_AND_VERSION),
    ("bundle", HELP_AND_VERSION),
    ("bunx", HELP_AND_VERSION),
    ("dotnet", HELP_AND_VERSION),
    ("gh", HELP_AND_VERSION),
    ("go", HELP_AND_VERSION),
    ("mix", HELP_AND_VERSION),
    ("npx", HELP_AND_VERSION),
    ("pip", HELP_AND_VERSION),
    ("pipx", HELP_AND_VERSION),
    ("poetry", HELP_AND_VERSION),
    ("rails", HELP_AND_VERSION),
    ("systemctl", HELP_AND_VERSION),
    ("uv", HELP_AND_VERSION),
    ("uvx", HELP_AND_VERSION),
];

/// The index of the first word at or after `from` that is not one of the
/// options in `spec`, or `Err` for an option `spec` does not describe, whose
/// arity is therefore unknown.
fn skip_options(spec: &Options, words: &[&Word], from: usize) -> Result<usize, String> {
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

const MAX_DEPTH: usize = 8;

struct Resolver {
    case_insensitive: bool,
    out: Resolution,
}

impl Resolver {
    fn opaque(&mut self, reason: impl Into<String>) {
        self.out.opaque.push(reason.into());
    }

    /// Resolve a whole line: an argument to `sh -c`, a substitution, or the
    /// command line itself.
    fn line(&mut self, line: &str, depth: usize) {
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
fn names_replacement(options: &[&Word], command: &str) -> bool {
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

fn argv<'a>(program: &str, rest: impl Iterator<Item = &'a Word>) -> Vec<String> {
    std::iter::once(program.to_owned())
        .chain(rest.map(|word| word.text.clone()))
        .collect()
}

/// The words of the command that starts at `at`, with leading assignments and
/// redirections dropped, and the index after it.
fn collect(tokens: &[Token], mut at: usize) -> (Vec<&Word>, usize) {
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

/// Where a `case` statement the parser is inside has got to.
enum Case {
    /// Between `case` and `in`.
    Subject,
    /// Between `in` or `;;` and the `)` that ends the patterns.
    Patterns,
    /// A case arm's commands, with the subshell parentheses open inside it.
    Arm(usize),
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(Word),
    Op(Op),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Op {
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

#[derive(Debug, Default, PartialEq, Eq)]
struct Word {
    /// The word after quote removal. An expansion keeps its source text, so a
    /// string handed to a shell parses as it was written.
    text: String,
    /// Part of the word is an expansion or a glob, so what it names is unknown.
    dynamic: bool,
    /// Part of the word is quoted or escaped, so it is never a reserved word.
    quoted: bool,
    /// A `NAME=value` assignment.
    assignment: bool,
}

impl Word {
    fn is_keyword(&self, keyword: &str) -> bool {
        !self.quoted && self.text == keyword
    }
}

#[derive(Default)]
struct Lexed {
    tokens: Vec<Token>,
    /// The text of every substitution found, to be resolved as lines.
    nested: Vec<String>,
    malformed: bool,
}

fn lex(input: &str) -> Lexed {
    let mut lexer = Lexer {
        chars: input.chars().collect(),
        at: 0,
        out: Lexed::default(),
        heredocs: Vec::new(),
    };
    lexer.run();
    lexer.out
}

struct Heredoc {
    delimiter: String,
    expands: bool,
    strip_tabs: bool,
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    out: Lexed,
    heredocs: Vec<Heredoc>,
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
                ' ' | '\t' | '\r' => self.at += 1,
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
        let mut inner = Lexer {
            chars: text.chars().collect(),
            at: 0,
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
        let inner: String = self.chars[start..end].iter().collect();
        let lexed = lex(&inner);
        self.out.nested.extend(lexed.nested);
        self.out.malformed |= lexed.malformed;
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
                while let Some(c) = self.peek() {
                    if c == '\'' {
                        break;
                    }
                    if c == '\\' {
                        word.dynamic = true;
                        word.text.push(c);
                        self.at += 1;
                    }
                    if let Some(c) = self.peek() {
                        word.text.push(c);
                    }
                    self.at += 1;
                }
                self.at += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(line: &str) -> Vec<String> {
        resolve(line, false)
            .commands
            .iter()
            .map(|command| command.join(" "))
            .collect()
    }

    fn runs(line: &str, command: &str) -> bool {
        commands(line).iter().any(|c| c == command)
    }

    fn is_opaque(line: &str) -> bool {
        !resolve(line, false).opaque.is_empty()
    }

    #[test]
    fn a_path_and_quotes_reduce_to_the_program_name() {
        for line in [
            "/bin/rm x",
            "./rm x",
            "'rm' x",
            "\"rm\" x",
            "\\rm x",
            "r\"\"m x",
            "r\\m x",
            "/usr/bin/../bin/'r'm x",
        ] {
            assert!(runs(line, "rm x"), "{line}");
        }
    }

    #[test]
    fn every_segment_of_a_line_is_a_command() {
        for line in [
            "true; rm x",
            "true && rm x",
            "false || rm x",
            "echo a | rm x",
            "sleep 1 & rm x",
            "true\nrm x",
            "true |& rm x",
            "rm\\\n x",
            "(rm x)",
            "{ rm x; }",
            "echo hi # note\nrm x",
        ] {
            assert!(runs(line, "rm x"), "{line:?}: {:?}", commands(line));
        }
    }

    #[test]
    fn a_backslash_newline_continuation_joins_the_words() {
        assert!(runs("rm\\\n x", "rm x"));
        assert!(runs("r\\\nm x", "rm x"));
    }

    #[test]
    fn compound_commands_are_walked() {
        for line in [
            "if true; then rm x; fi",
            "if ! rm x; then true; fi",
            "if false; then true; elif true; then rm x; else true; fi",
            "if true; then true; else rm x; fi",
            "while :; do rm x; done",
            "until false; do rm x; done",
            "for i in 1 2; do rm x; done",
            "for i; do rm x; done",
            "for ((i=0;i<2;i++)); do rm x; done",
            "case x in x) rm x;; esac",
            "case x in\n a|b) true;;\n x) rm x;;\nesac",
            "case x in x) true;; y) (rm x);; esac",
            "case x in x) rm x\nesac",
            "f() { rm x; }; f",
            "function f { rm x; }",
            "function f() { rm x; }",
            "! rm x",
            "FOO=1 rm x",
            "rm x > /dev/null 2>&1",
            "> out rm x",
        ] {
            assert!(runs(line, "rm x"), "{line:?}: {:?}", commands(line));
            assert!(
                resolve(line, false).opaque.is_empty(),
                "{line:?}: {:?}",
                resolve(line, false).opaque
            );
        }
    }

    #[test]
    fn a_case_pattern_is_not_a_command() {
        assert!(
            !commands("case rm in rm) true;; esac")
                .iter()
                .any(|c| c == "rm")
        );
    }

    #[test]
    fn substitutions_run_commands_wherever_they_are() {
        for line in [
            "echo $(rm x)",
            "echo \"$(rm x)\"",
            "echo `rm x`",
            "echo \"`rm x`\"",
            "diff <(rm x) b",
            "echo ${a:-$(rm x)}",
            "cat <<EOF\n$(rm x)\nEOF",
            "cat <<EOF\n`rm x`\nEOF",
            "X=$(rm x)",
            "for i in $(rm x); do true; done",
            "echo $(echo $(rm x))",
            "echo $((1 + $(rm x)))",
        ] {
            assert!(runs(line, "rm x"), "{line:?}: {:?}", commands(line));
        }
    }

    #[test]
    fn single_quotes_and_a_quoted_heredoc_hide_nothing_that_runs() {
        assert!(!runs("echo '$(rm x)'", "rm x"));
        assert!(!runs("cat <<'EOF'\n$(rm x)\nEOF", "rm x"));
        assert!(!is_opaque("echo '$(rm x)'"));
    }

    #[test]
    fn wrappers_are_seen_through_with_their_options() {
        for line in [
            "env rm x",
            "env -i FOO=1 BAR=2 rm x",
            "env -u HOME rm x",
            "sudo rm x",
            "sudo -u root -E rm x",
            "sudo --user root rm x",
            "sudo -uroot rm x",
            "doas rm x",
            "doas -u root rm x",
            "nice rm x",
            "nice -n 5 rm x",
            "nice -5 rm x",
            "ionice -c 3 rm x",
            "ionice -c3 -n 7 rm x",
            "nohup rm x",
            "setsid rm x",
            "setsid -w rm x",
            "timeout 5 rm x",
            "timeout -k 1 -s KILL 5s rm x",
            "timeout --foreground 5 rm x",
            "time rm x",
            "time -p rm x",
            "command rm x",
            "command -p rm x",
            "builtin rm x",
            "exec rm x",
            "exec -a name rm x",
            "xargs rm x",
            "xargs -n 1 -P 4 rm x",
            "xargs -0 -I {} rm x",
            "echo x | xargs rm x",
            "stdbuf -o0 rm x",
            "stdbuf -i L -o L rm x",
            "chrt -f 10 rm x",
            "busybox rm x",
            "watch rm x",
            "watch -n 5 rm x",
            "watch 'rm x'",
            "timeout 5 nice -n 5 sudo -u a env X=1 nohup rm x",
        ] {
            assert!(runs(line, "rm x"), "{line:?}: {:?}", commands(line));
            assert!(
                !is_opaque(line),
                "{line:?}: {:?}",
                resolve(line, false).opaque
            );
        }
    }

    #[test]
    fn a_wrapper_is_itself_a_command_so_it_can_be_denied() {
        assert!(runs("sudo rm x", "sudo rm x"));
        assert!(runs("timeout 5 rm x", "timeout 5 rm x"));
    }

    #[test]
    fn find_runs_the_command_of_exec_execdir_ok_and_okdir() {
        for line in [
            "find . -exec rm {} +",
            "find . -exec rm {} \\;",
            "find . -type f -execdir rm {} ';'",
            "find . -ok rm {} \\;",
            "find . -okdir rm {} \\;",
            "find . -name a -exec sudo rm {} \\; -print",
        ] {
            assert!(runs(line, "rm {}"), "{line:?}: {:?}", commands(line));
        }
        assert!(!runs("find . -name rm", "rm"));
    }

    #[test]
    fn a_shell_given_a_string_has_the_string_parsed() {
        for line in [
            "sh -c 'rm x'",
            "bash -c \"rm x\"",
            "zsh -c 'true; rm x'",
            "bash -lc 'rm x'",
            "bash -o pipefail -c 'rm x'",
            "sh -c 'sudo rm x'",
            "sh -c \"sh -c 'rm x'\"",
            "xargs -I {} sh -c 'rm x' _ {}",
            "/bin/sh -c 'rm x'",
            "env FOO=1 bash -c 'rm x'",
        ] {
            assert!(runs(line, "rm x"), "{line:?}: {:?}", commands(line));
            assert!(
                !is_opaque(line),
                "{line:?}: {:?}",
                resolve(line, false).opaque
            );
        }
    }

    #[test]
    fn global_options_are_skipped_to_reach_the_subcommand() {
        for line in [
            "git push",
            "git -C . push",
            "git -c a=b push",
            "git --no-pager push",
            "git -C a -c b=c --no-pager --git-dir=x push origin",
            "git --git-dir x --work-tree y push origin",
            "git -p push origin",
        ] {
            assert!(
                commands(line).iter().any(|c| c.starts_with("git push")),
                "{line:?}: {:?}",
                commands(line)
            );
            assert!(!is_opaque(line), "{line:?}");
        }
        assert!(runs("cargo +nightly publish", "cargo publish"));
        assert!(runs("docker -H tcp://x run a", "docker run a"));
        assert!(runs("kubectl -n prod delete pod a", "kubectl delete pod a"));
        assert!(runs("npm --prefix web publish", "npm publish"));
    }

    #[test]
    fn what_cannot_be_known_is_reported_opaque() {
        for line in [
            "$X x",
            "$(echo rm) x",
            "`echo rm` x",
            "\"$X\" x",
            "X=rm; $X x",
            "${X} x",
            "r? x",
            "{rm,ls} x",
            "$'\\x72m' x",
            "eval 'rm x'",
            "source ./a.sh",
            ". ./a.sh",
            "sh script.sh",
            "bash",
            "echo rm | sh",
            "cat <<EOF | bash\nrm x\nEOF",
            "sh <<EOF\nrm x\nEOF",
            "sh -c \"$CMD x\"",
            "ssh host rm x",
            "su -c 'rm x'",
            "strace rm x",
            "flock f rm x",
            "env -S 'rm x'",
            "sudo -i",
            "sudo --weird rm x",
            "git --unknown push",
            "git -x push",
            "echo $((",
            "echo 'unterminated",
            "echo $(rm x",
            "xargs -I {} {} x",
            "find . -exec $X {} +",
            "true )",
        ] {
            assert!(
                is_opaque(line),
                "{line:?} resolved: {:?}",
                resolve(line, false)
            );
        }
    }

    #[test]
    fn plain_commands_are_not_opaque() {
        for line in [
            "cargo test --workspace",
            "git status",
            "ls -la | wc -l",
            "echo \"a $HOME b\" > out.txt",
            "FOO=bar cargo build",
            "echo $HOME",
            "git --version",
            "[ -f a ] && echo yes",
            "grep -rn 'a(b' src",
        ] {
            assert!(
                !is_opaque(line),
                "{line:?}: {:?}",
                resolve(line, false).opaque
            );
        }
    }

    #[test]
    fn case_insensitive_resolution_lowercases_the_program() {
        let out = resolve("RM -rf x; SUDO Rm y", true);
        assert!(
            out.commands
                .contains(&vec!["rm".into(), "-rf".into(), "x".into()])
        );
        assert!(out.commands.contains(&vec!["rm".into(), "y".into()]));
        assert!(
            resolve("RM x", false)
                .commands
                .contains(&vec!["RM".into(), "x".into()])
        );
    }

    #[test]
    fn nesting_beyond_the_limit_is_opaque_not_a_stack_overflow() {
        let mut line = "rm x".to_owned();
        for _ in 0..12 {
            line = format!("echo $({line})");
        }
        assert!(is_opaque(&line));
    }

    #[test]
    fn literal_program_refuses_expansions() {
        assert_eq!(literal_program("/bin/\"sh\"").as_deref(), Some("sh"));
        assert_eq!(literal_program("\\sh").as_deref(), Some("sh"));
        for word in ["$SHELL", "FOO=1", "s*", "a b>c", "~/x"] {
            assert_eq!(literal_program(word), None, "{word}");
        }
    }

    #[test]
    fn programs_that_run_other_commands_are_known() {
        for program in [
            "sh", "bash", "env", "sudo", "xargs", "chrt", "busybox", "ssh", "eval", "source", ".",
            "exec", "command",
        ] {
            assert!(runs_other_commands(program), "{program}");
        }
        for program in ["cargo", "rm", "git", "ls"] {
            assert!(!runs_other_commands(program), "{program}");
        }
        assert!(is_subcommand_cli("git") && !is_subcommand_cli("rm"));
    }
}
