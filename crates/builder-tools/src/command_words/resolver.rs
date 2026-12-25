//! Walks the lexed tokens and reports every command the line may run.

use super::lexer::*;
use super::tables::*;
use super::{Resolution, is_shell, program_name, runs_other_commands};

/// The index of the first word at or after `from` that is not one of the
/// options in `spec`, or `Err((index, description))` for an option `spec` does
/// not describe, whose arity is therefore unknown.
pub(super) fn skip_options(
    spec: &Options,
    words: &[&Word],
    from: usize,
) -> Result<usize, (usize, String)> {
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
                return Err((index, format!("the option `{text}`")));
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
                return Err((index, format!("the option `{text}`")));
            }
            break;
        }
        index = next;
    }
    Ok(index.min(words.len()))
}

pub(super) const MAX_DEPTH: usize = 8;

pub(super) struct Resolver {
    pub(super) out: Resolution,
}

impl Resolver {
    /// Part of the line is a payload that is not on it.
    fn opaque(&mut self, construct: impl Into<String>) {
        self.out.opaque.push(construct.into());
    }

    /// Part of the line is code or a name that hides which command runs.
    fn blind(&mut self, construct: impl Into<String>) {
        self.out.blind.push(construct.into());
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
                    let (words, assignments, next) = collect(tokens, at);
                    at = next;
                    for assignment in assignments {
                        self.assignment(assignment, depth);
                    }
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
            self.blind("a command named by an expansion");
            return;
        }
        let program = program_name(&first.text).to_ascii_lowercase();
        if program.is_empty() {
            return;
        }
        let program = canonical(&program).to_owned();
        self.inline_code(&program, words);
        self.out
            .commands
            .push(argv(&program, words.iter().skip(1).copied()));
        match kind_of(&program) {
            Kind::Shell => self.shell(&program, words, depth),
            Kind::OpaqueBuiltin => self.opaque(format!(
                "`{program}`, which runs text this line does not contain"
            )),
            Kind::OpaqueLauncher => self.opaque(format!(
                "`{program}`, which runs commands this tool cannot follow"
            )),
            Kind::Find => self.find(words, depth),
            Kind::Wrapper(wrapper) => self.wrapper(wrapper, words, depth),
            Kind::SubcommandCli(options) => {
                self.subcommand(&program, options, words, depth);
                if options.starts_command {
                    self.opaque(format!("`{program}`, which starts a command it is given"));
                }
            }
            Kind::Trap => self.trap(words, depth),
            Kind::Alias => self.alias(words, depth),
            Kind::Assigner => {
                for word in words.iter().skip(1).filter(|word| word.assignment) {
                    self.assignment(word, depth);
                }
            }
            Kind::Launcher => {
                self.opaque(format!("`{program}`, which starts a command it is given"));
            }
            Kind::Plain => {}
        }
        if let Some(payload) = PAYLOADS.iter().find(|payload| {
            payload
                .programs
                .contains(&program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
        }) && carries_payload(payload, words)
        {
            self.opaque(format!(
                "`{program}` given code or a command through an option"
            ));
        }
    }

    /// Inline code that starts commands, which no program name on the line
    /// gives away: an awk program with `system(` or a pipe, a sed script with
    /// an `e` command or the `e` flag, `make` reading its makefile from input.
    fn inline_code(&mut self, program: &str, words: &[&Word]) {
        let args = || words.iter().skip(1).map(|word| word.text.as_str());
        let runs = match program {
            "awk" | "mawk" | "nawk" | "gawk" => args().any(awk_runs_commands),
            "sed" => args().any(sed_runs_commands),
            "make" | "gmake" => make_reads_input(args().collect()),
            _ => false,
        };
        if runs {
            self.blind(format!(
                "`{program}` given inline code that starts commands"
            ));
        }
    }

    /// `trap 'commands' SIGNAL`: the string is shell text that runs.
    fn trap(&mut self, words: &[&Word], depth: usize) {
        let action = words
            .iter()
            .skip(1)
            .find(|word| !matches!(word.text.as_str(), "--" | "-p" | "-l"));
        // `trap - SIGNAL` resets a trap and runs nothing.
        if let Some(action) = action.filter(|word| word.text != "-") {
            self.payload_line(action, "a `trap` string", depth);
        }
    }

    /// `alias name=value`: the value is shell text that runs where the alias is
    /// used, which is read here, where it is defined.
    fn alias(&mut self, words: &[&Word], depth: usize) {
        for word in words.iter().skip(1) {
            if let Some((_, value)) = word.text.split_once('=') {
                if word.dynamic {
                    self.opaque("an `alias` built by an expansion");
                } else {
                    self.line(value, depth + 1);
                }
            }
        }
    }

    /// A leading `NAME=value` (or one given to `env`, `sudo`, `export`): when
    /// the variable holds a command line some program runs, so does this line.
    fn assignment(&mut self, word: &Word, depth: usize) {
        let Some((name, value)) = word.text.split_once('=') else {
            return;
        };
        if COMMAND_VARIABLES.contains(&name) {
            self.payload_line(
                &Word {
                    text: value.to_owned(),
                    ..word.clone()
                },
                &format!("`{name}`, a command line some program runs"),
                depth,
            );
        }
    }

    /// Read `word` as a shell line that runs, or say it cannot be read.
    fn payload_line(&mut self, word: &Word, construct: &str, depth: usize) {
        if word.dynamic {
            self.opaque(format!("{construct} built by an expansion"));
        }
        self.line(&word.text, depth + 1);
    }

    fn wrapper(&mut self, wrapper: &Wrapper, words: &[&Word], depth: usize) {
        let mut at = match skip_options(&wrapper.options, words, 1) {
            Ok(at) => at,
            Err((_, what)) => {
                self.opaque(format!(
                    "{what} of `{}`, which is not understood",
                    wrapper.name
                ));
                return;
            }
        };
        let options_end = at;
        if !wrapper.lookup.is_empty()
            && words[1..options_end].iter().any(|word| {
                word.text.starts_with('-')
                    && !word.text.starts_with("--")
                    && word.text.chars().any(|c| wrapper.lookup.contains(c))
            })
        {
            // `command -v rm` looks a name up and runs nothing.
            return;
        }
        while wrapper.assignments && words.get(at).is_some_and(|word| word.assignment) {
            self.assignment(words[at], depth);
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
        if wrapper.reads_command_from_input {
            let options = &words[1..options_end];
            let program = program_name(&inner[0].text).to_ascii_lowercase();
            // A shell given a string takes its input from the string, so the
            // words after it are positional arguments, not commands.
            let candidates: Vec<&&Word> = if is_shell(&program) {
                let script = inner
                    .iter()
                    .position(|word| {
                        word.text.starts_with('-')
                            && !word.text.starts_with("--")
                            && word.text.contains('c')
                    })
                    .and_then(|at| inner.get(at + 1));
                inner.iter().take(1).chain(script).collect()
            } else {
                inner.iter().collect()
            };
            if candidates
                .iter()
                .any(|word| names_replacement(options, &word.text))
            {
                self.opaque("an `xargs` command that is its input");
            } else if runs_other_commands(&program) && !is_shell(&program) {
                // `echo rm | xargs env` runs `env rm`: what the wrapper or
                // launcher runs arrives on standard input. (A shell given a
                // string runs the string.)
                self.opaque(format!(
                    "`xargs {program}`, which runs the command it is fed"
                ));
            }
        }
        self.command(inner, depth);
    }

    fn subcommand(&mut self, program: &str, options: &Options, words: &[&Word], depth: usize) {
        let mut cursor = 1;
        let at = loop {
            match skip_options(options, words, cursor) {
                Ok(at) => {
                    let at = at.min(words.len());
                    if program == "git" {
                        self.git_config_options(&words[cursor..at], depth);
                    }
                    break at;
                }
                Err((fail_idx, what)) => {
                    if program == "git" {
                        self.git_config_options(&words[cursor..fail_idx], depth);
                        let text = words[fail_idx].text.as_str();
                        if text == "--exec-path" || text.starts_with("--exec-path=") {
                            self.blind(
                                "`git --exec-path`, which overrides where git finds subcommand executables",
                            );
                            if text.starts_with("--exec-path=") {
                                cursor = fail_idx + 1;
                                continue;
                            }
                            return;
                        }
                    }
                    self.opaque(format!(
                        "{what} before the `{program}` subcommand, which is not understood"
                    ));
                    return;
                }
            }
        };
        if at > 1 {
            self.out
                .commands
                .push(argv(program, words[at..].iter().copied()));
        }
        let Some(subcommand) = words.get(at) else {
            return;
        };
        if subcommand.dynamic {
            self.opaque(format!("a `{program}` subcommand built by an expansion"));
            return;
        }
        let name = subcommand.text.as_str();
        if RUNNING_SUBCOMMANDS
            .iter()
            .any(|(cli, subs)| *cli == program && subs.contains(&name))
        {
            self.opaque(format!(
                "`{program} {name}`, which runs a program it is given"
            ));
        }
        if program == "git" {
            if !GIT_SUBCOMMANDS.contains(&name) {
                self.opaque(format!(
                    "`git {name}`, which is not a git subcommand and may be an alias"
                ));
            }
            self.git_commands(name, &words[at + 1..], depth);
        }
    }

    /// The `-c name=value` and `--config-env` options of git, in `options` (the
    /// words between `git` and its subcommand): a key that names a program
    /// makes git run its value.
    fn git_config_options(&mut self, options: &[&Word], depth: usize) {
        let mut at = 0;
        while let Some(word) = options.get(at) {
            let text = word.text.as_str();
            at += 1;
            let value = if text == "-c" {
                let value = options.get(at).copied();
                at += 1;
                value.map(|value| (value.text.as_str(), value.dynamic))
            } else if matches!(
                text,
                "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
            ) {
                at += 1;
                None
            } else if let Some(attached) = text.strip_prefix("-c") {
                Some((attached, word.dynamic))
            } else if text == "--config-env" {
                let value = options.get(at).copied();
                at += 1;
                match value {
                    Some(arg) => {
                        let key = arg.text.split('=').next().unwrap_or(&arg.text);
                        if arg.dynamic || git_key_runs_value(&key.to_ascii_lowercase()) {
                            self.opaque("a git setting taken from the environment");
                        }
                    }
                    None => self.opaque("a git setting taken from the environment"),
                }
                None
            } else if let Some(attached) = text.strip_prefix("--config-env=") {
                // The value is read from the environment.
                let key = attached.split('=').next().unwrap_or(attached);
                if word.dynamic || git_key_runs_value(&key.to_ascii_lowercase()) {
                    self.opaque("a git setting taken from the environment");
                }
                None
            } else {
                None
            };
            if let Some((config, dynamic)) = value {
                self.git_config(config, dynamic, depth);
            }
        }
    }

    /// One `git -c name=value`. An alias that starts with `!` is a shell
    /// command line and any other alias is a git command line. The other keys
    /// that run a program hold a shell command line.
    fn git_config(&mut self, config: &str, dynamic: bool, depth: usize) {
        let (name, value) = config.split_once('=').unwrap_or((config, ""));
        let key = name.to_ascii_lowercase();
        if !git_key_runs_value(&key) {
            return;
        }
        if dynamic {
            self.opaque(format!("the git setting `{key}` built by an expansion"));
        } else if key == "protocol.ext.allow" {
            self.opaque("`protocol.ext.allow`, which lets a URL run a command");
        } else if key == "core.hookspath" {
            self.blind("`core.hooksPath`, which directs git to run hooks from another directory");
        } else if key.starts_with("alias.") && !value.starts_with('!') {
            let mut command = vec!["git".to_owned()];
            command.extend(value.split_whitespace().map(str::to_owned));
            self.out.commands.push(command);
        } else {
            self.line(value.strip_prefix('!').unwrap_or(value), depth + 1);
        }
    }

    /// The git subcommands that take a command to run: `rebase --exec`,
    /// `submodule foreach`, `bisect run`, `difftool --extcmd`, `filter-branch`
    /// filters, `clone -c`/`--config`, `--upload-pack` and `--receive-pack`.
    fn git_commands(&mut self, subcommand: &str, args: &[&Word], depth: usize) {
        let option_value = |word: &Word, next: Option<&&Word>, names: &[&str]| -> Option<String> {
            for name in names {
                if word.text == *name {
                    return next.map(|next| next.text.clone());
                }
                if let Some(value) = word.text.strip_prefix(&format!("{name}=")) {
                    return Some(value.to_owned());
                }
            }
            None
        };
        if subcommand == "clone" {
            let mut at = 0;
            while let Some(word) = args.get(at) {
                let text = word.text.as_str();
                at += 1;
                if text == "--" {
                    break;
                }
                let entry = if text == "-c" || text == "--config" {
                    let value = args.get(at).copied();
                    at += 1;
                    value.map(|v| (v.text.as_str(), v.dynamic))
                } else if let Some(attached) = text.strip_prefix("-c").filter(|s| !s.is_empty()) {
                    Some((attached, word.dynamic))
                } else {
                    text.strip_prefix("--config=")
                        .map(|attached| (attached, word.dynamic))
                };
                if let Some((config, dynamic)) = entry {
                    self.git_config(config, dynamic, depth);
                }
            }
        }
        if let Some(at) = args
            .iter()
            .position(|word| subcommand == "submodule" && word.text == "foreach")
        {
            let command: Vec<&str> = args[at + 1..]
                .iter()
                .map(|word| word.text.as_str())
                .filter(|text| !text.starts_with("--"))
                .collect();
            self.line(&command.join(" "), depth + 1);
        }
        if subcommand == "bisect"
            && let Some(at) = args.iter().position(|word| word.text == "run")
        {
            self.command(&args[at + 1..], depth);
        }
        for (index, word) in args.iter().enumerate() {
            let next = args.get(index + 1);
            let mut names: Vec<&str> = vec!["--upload-pack", "--receive-pack", "--exec"];
            match subcommand {
                "rebase" => names.push("-x"),
                "difftool" => names.extend(["-x", "--extcmd"]),
                "clone" => names.push("-u"),
                "filter-branch" => names.extend([
                    "--tree-filter",
                    "--index-filter",
                    "--msg-filter",
                    "--env-filter",
                    "--commit-filter",
                    "--tag-name-filter",
                    "--parent-filter",
                ]),
                _ => {}
            }
            let attached = (subcommand == "rebase" || subcommand == "difftool")
                .then(|| word.text.strip_prefix("-x").filter(|rest| !rest.is_empty()))
                .flatten()
                .map(str::to_owned);
            if let Some(command) = option_value(word, next, &names).or(attached) {
                self.line(&command, depth + 1);
            }
            if word.text.starts_with("ext::") {
                self.opaque("a `ext::` URL, which runs a command");
            }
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
        let mut command_string = false;
        // `cmd /c` and `pwsh -Command` take the rest of the line as the command.
        let takes_rest = matches!(program, "cmd" | "pwsh" | "powershell");
        while let Some(word) = words.get(at) {
            let text = word.text.as_str();
            if matches!(text, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
                at += 2;
            } else if text == "--" {
                // The end of the options: the next word is the string or the
                // script.
                at += 1;
                break;
            } else if takes_rest
                && (text.eq_ignore_ascii_case("-command")
                    || (text.len() == 2 && text.starts_with('/') && "cCkKrR".contains(&text[1..])))
            {
                command_string = true;
                at += 1;
                break;
            } else if takes_rest && text.to_ascii_lowercase().starts_with("-e") {
                self.opaque(format!("`{program}` given an encoded command"));
                return;
            } else if let Some(cluster) = text.strip_prefix('-')
                && !cluster.starts_with('-')
                && cluster.contains('c')
            {
                // `-c` takes the first word that is not an option, and options
                // may come before or after it (`sh -c -x 'cmd'`).
                command_string = true;
                at += 1;
                if takes_rest {
                    break;
                }
            } else if text.starts_with('-')
                || text.starts_with('+')
                || (takes_rest && text.starts_with('/') && text.len() == 2)
            {
                at += 1;
            } else {
                break;
            }
        }
        if command_string && let Some(script) = words.get(at) {
            if takes_rest {
                let rest: Vec<&str> = words[at..].iter().map(|word| word.text.as_str()).collect();
                if words[at..].iter().any(|word| word.dynamic) {
                    self.opaque(format!("a `{program}` command built by an expansion"));
                }
                self.line(&rest.join(" "), depth + 1);
                return;
            }
            if script.dynamic {
                self.opaque(format!("a `{program} -c` string built by an expansion"));
            }
            self.line(&script.text, depth + 1);
            return;
        }
        self.opaque(format!("`{program}` reading a script or standard input"));
    }
}

/// Whether any option of `words` (the program first) gives the program code or
/// a command to run.
pub(super) fn carries_payload(payload: &Payload, words: &[&Word]) -> bool {
    words.iter().skip(1).any(|word| {
        let text = word.text.as_str();
        payload.long.iter().any(|long| {
            text == *long
                || text
                    .strip_prefix(long)
                    .is_some_and(|rest| rest.starts_with('='))
        }) || (!text.starts_with("--")
            && text.len() > 1
            && text.starts_with('-')
            && !text[1..].chars().all(|c| c.is_ascii_digit())
            && text[1..].chars().any(|c| payload.short.contains(c)))
            || (payload.plus && text.len() > 1 && text.starts_with('+'))
    })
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
pub(super) fn collect(tokens: &[Token], mut at: usize) -> (Vec<&Word>, Vec<&Word>, usize) {
    let mut words: Vec<&Word> = Vec::new();
    let mut assignments: Vec<&Word> = Vec::new();
    loop {
        match tokens.get(at) {
            Some(Token::Word(word)) => {
                if words.is_empty() && word.assignment {
                    assignments.push(word);
                } else {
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
            _ => return (words, assignments, at),
        }
    }
}

/// An awk program that calls `system(` or pipes to or from a command.
fn awk_runs_commands(arg: &str) -> bool {
    if arg.starts_with("-F") {
        return false;
    }
    arg.contains("system(") || arg.replace("||", "").contains('|') && arg.trim() != "|"
}

/// A sed script (or an argument that holds one) with an `e` command or the `e`
/// flag of `s`, which run a shell command.
fn sed_runs_commands(arg: &str) -> bool {
    let script = arg.strip_prefix("--expression=").unwrap_or(arg);
    let chars: Vec<char> = script.chars().collect();
    let skip_section = |at: &mut usize, delimiter: char| {
        while let Some(&c) = chars.get(*at) {
            *at += 1;
            if c == '\\' {
                *at += 1;
            } else if c == delimiter {
                return;
            }
        }
    };
    let mut at = 0;
    while at < chars.len() {
        // At the start of a command: skip an address.
        while let Some(&c) = chars.get(at) {
            if c.is_whitespace() || c.is_ascii_digit() || ",$!~+;{}".contains(c) {
                at += 1;
            } else if c == '/' {
                at += 1;
                skip_section(&mut at, '/');
            } else {
                break;
            }
        }
        let Some(&command) = chars.get(at) else {
            break;
        };
        at += 1;
        match command {
            'e' => return true,
            's' | 'y' => {
                let Some(&delimiter) = chars.get(at) else {
                    break;
                };
                at += 1;
                skip_section(&mut at, delimiter);
                skip_section(&mut at, delimiter);
                let flags: String = chars[at.min(chars.len())..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                if command == 's' && flags.contains('e') {
                    return true;
                }
                at += flags.chars().count();
            }
            _ => {
                while chars.get(at).is_some_and(|c| !matches!(c, ';' | '\n')) {
                    at += 1;
                }
            }
        }
    }
    false
}

/// `make -f -` and `make -f /dev/stdin`: the makefile is the input.
fn make_reads_input(args: Vec<&str>) -> bool {
    let input = |value: &str| matches!(value, "-" | "/dev/stdin");
    args.iter().enumerate().any(|(index, arg)| {
        let next = args.get(index + 1).copied().unwrap_or("");
        if let Some(value) = arg
            .strip_prefix("--file=")
            .or(arg.strip_prefix("--makefile="))
        {
            return input(value);
        }
        if matches!(*arg, "--file" | "--makefile") {
            return input(next);
        }
        match arg.strip_prefix('-') {
            Some(cluster) if !cluster.starts_with('-') => match cluster.split_once('f') {
                Some((_, "")) => input(next),
                Some((_, value)) => input(value),
                None => false,
            },
            _ => false,
        }
    })
}
