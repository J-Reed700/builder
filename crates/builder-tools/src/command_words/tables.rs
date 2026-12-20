//! The static tables the resolver reads: shells, launchers, wrappers and the
//! option grammar of each subcommand CLI.

pub(super) const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "ash",
    "hush",
    "mksh",
    "pdksh",
    "yash",
    "rbash",
    "posh",
    "nu",
    "xonsh",
    "elvish",
    // Windows shells. Their `-c`-like flags are read in [`Resolver::shell`], and
    // their command strings are parsed as POSIX, which over-matches and is safe.
    "cmd",
    "pwsh",
    "powershell",
];

/// Launchers whose arguments run commands in ways this module does not follow.
pub(super) const OPAQUE_LAUNCHERS: &[&str] = &[
    "su", "chroot", "unshare", "nsenter", "strace", "ltrace", "script", "expect", "parallel",
    "ssh", "flock", "at", "batch", "crontab", "ed",
];

/// Programs that run a command they are given among their arguments, in ways
/// whose options this module does not parse. What they start is a
/// opaque payload: `tmux new pytest` is only put to the user when
/// the line names a program a rule is about. A subcommand CLI that also starts
/// commands (`uv`, `npx`) says so in its [`Options::starts_command`].
pub(super) const LAUNCHERS: &[&str] = &[
    "coproc",
    "taskset",
    "unbuffer",
    "setarch",
    "arch",
    "numactl",
    "pkexec",
    "runuser",
    "systemd-run",
    "caffeinate",
    "proxychains",
    "proxychains4",
    "tsocks",
    "torify",
    "tmux",
    "screen",
    "dtach",
    "zellij",
    "sg",
    "mise",
    "asdf",
    "direnv",
    "pipenv",
    "nix",
    "nix-shell",
];

/// The subcommands git itself provides. Any other word in the subcommand
/// position is an alias (`alias.ci = commit`) or an external `git-foo`, which a
/// rule for `git push` cannot see through (an opaque payload).
pub(super) const GIT_SUBCOMMANDS: &[&str] = &[
    "archimport",
    "backfill",
    "check-mailmap",
    "checkout-index",
    "contacts",
    "credential-cache",
    "credential-netrc",
    "credential-osxkeychain",
    "credential-store",
    "cvsexportcommit",
    "cvsimport",
    "cvsserver",
    "diagnose",
    "diff-pairs",
    "format-rev",
    "fsck-objects",
    "get-tar-commit-id",
    "history",
    "http-fetch",
    "http-push",
    "init-db",
    "jump",
    "last-modified",
    "merge-octopus",
    "merge-one-file",
    "merge-ours",
    "merge-recursive",
    "merge-recursive-ours",
    "merge-recursive-theirs",
    "merge-resolve",
    "merge-subtree",
    "p4",
    "pickaxe",
    "quiltimport",
    "remote-ext",
    "remote-fd",
    "remote-ftp",
    "remote-ftps",
    "remote-http",
    "remote-https",
    "repo",
    "shell",
    "subtree",
    "url-parse",
    "add",
    "am",
    "annotate",
    "apply",
    "archive",
    "bisect",
    "blame",
    "branch",
    "bugreport",
    "bundle",
    "cat-file",
    "check-attr",
    "check-ignore",
    "check-ref-format",
    "checkout",
    "cherry",
    "cherry-pick",
    "citool",
    "clean",
    "clone",
    "column",
    "commit",
    "commit-graph",
    "commit-tree",
    "config",
    "count-objects",
    "credential",
    "daemon",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "difftool",
    "fast-export",
    "fast-import",
    "fetch",
    "fetch-pack",
    "filter-branch",
    "fmt-merge-msg",
    "for-each-ref",
    "for-each-repo",
    "format-patch",
    "fsck",
    "gc",
    "gitk",
    "gitweb",
    "grep",
    "gui",
    "hash-object",
    "help",
    "hook",
    "http-backend",
    "imap-send",
    "index-pack",
    "init",
    "instaweb",
    "interpret-trailers",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "mailinfo",
    "mailsplit",
    "maintenance",
    "merge",
    "merge-base",
    "merge-file",
    "merge-index",
    "merge-tree",
    "mergetool",
    "mktag",
    "mktree",
    "multi-pack-index",
    "mv",
    "name-rev",
    "notes",
    "pack-objects",
    "pack-redundant",
    "pack-refs",
    "patch-id",
    "prune",
    "prune-packed",
    "pull",
    "push",
    "range-diff",
    "read-tree",
    "rebase",
    "receive-pack",
    "reflog",
    "refs",
    "remote",
    "repack",
    "replace",
    "replay",
    "request-pull",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "scalar",
    "send-email",
    "send-pack",
    "shortlog",
    "show",
    "show-branch",
    "show-index",
    "show-ref",
    "sparse-checkout",
    "stage",
    "stash",
    "status",
    "stripspace",
    "submodule",
    "switch",
    "symbolic-ref",
    "tag",
    "unpack-file",
    "unpack-objects",
    "update-index",
    "update-ref",
    "update-server-info",
    "upload-archive",
    "upload-pack",
    "var",
    "verify-commit",
    "verify-pack",
    "verify-tag",
    "version",
    "whatchanged",
    "worktree",
    "write-tree",
];

/// The subcommands only Git for Windows provides. Git ignores an alias that
/// shadows a command it has, so on Windows these are never aliases; elsewhere
/// they are free for one (`alias.update = push --force`), so they count only
/// on Windows.
pub(super) const GIT_FOR_WINDOWS_SUBCOMMANDS: &[&str] =
    &["credential-wincred", "gui.tcl", "survey", "update"];

/// Builtins that run text or a file the line does not contain.
pub(super) const OPAQUE_BUILTINS: &[&str] = &["eval", "source", "."];

/// Programs that run code or a command given through particular options, and
/// the options. Without one of them the program runs nothing it is handed
/// (`python script.py`, `man ls`, `vim file`).
pub(super) struct Payload {
    pub(super) programs: &'static [&'static str],
    /// Long options (and the single-dash words some programs use for them),
    /// with a value attached by `=` or given as the next word.
    pub(super) long: &'static [&'static str],
    /// Letters that, anywhere in a single-dash cluster, take code or a command
    /// (`-c`, `-pe`, `-ne`).
    pub(super) short: &'static str,
    /// A word that starts with `+` is an ex command (`vim +'!rm x'`).
    pub(super) plus: bool,
}

pub(super) const PAYLOAD: Payload = Payload {
    programs: &[],
    long: &[],
    short: "",
    plus: false,
};

pub(super) const PAYLOADS: &[Payload] = &[
    // Interpreters given code (`-c`, `-e`, `-r`). A trailing version
    // (`python3.12`) is ignored.
    Payload {
        programs: &["python", "pypy"],
        short: "c",
        ..PAYLOAD
    },
    Payload {
        programs: &["perl"],
        short: "eE",
        ..PAYLOAD
    },
    Payload {
        programs: &["ruby"],
        short: "er",
        ..PAYLOAD
    },
    Payload {
        programs: &["node", "nodejs"],
        long: &["--eval", "--print", "--require"],
        short: "erp",
        ..PAYLOAD
    },
    Payload {
        programs: &["php"],
        long: &["--run"],
        short: "r",
        ..PAYLOAD
    },
    Payload {
        programs: &["lua", "luajit", "rscript", "osascript"],
        short: "e",
        ..PAYLOAD
    },
    // Programs that start a pager, editor, shell or transport of the user's.
    Payload {
        programs: &["man"],
        long: &["--pager", "--html", "--browser"],
        short: "PH",
        ..PAYLOAD
    },
    Payload {
        programs: &["vim", "vi", "nvim", "view", "gvim", "nvi"],
        long: &["--cmd"],
        short: "cSs",
        plus: true,
    },
    Payload {
        programs: &["gdb"],
        long: &[
            "--ex",
            "--eval-command",
            "--command",
            "-ex",
            "-iex",
            "--init-eval-command",
        ],
        short: "x",
        ..PAYLOAD
    },
    Payload {
        programs: &["emacs"],
        long: &["--eval", "--funcall", "--load", "--script"],
        short: "fl",
        ..PAYLOAD
    },
    Payload {
        programs: &["rg", "ripgrep"],
        long: &["--pre", "--hostname-bin"],
        ..PAYLOAD
    },
    // `scp -S program` is the ssh it runs, `-o ProxyCommand=...` a command.
    Payload {
        programs: &["scp", "sftp"],
        short: "So",
        ..PAYLOAD
    },
    Payload {
        programs: &["nc", "ncat", "netcat"],
        long: &["--exec", "--sh-exec"],
        short: "ec",
        ..PAYLOAD
    },
    // `zip -T -TT 'cmd'` tests the archive with `cmd`.
    Payload {
        programs: &["zip"],
        long: &["--unzip-command", "-TT"],
        ..PAYLOAD
    },
    Payload {
        programs: &["less"],
        plus: true,
        ..PAYLOAD
    },
    Payload {
        programs: &["nano", "pico"],
        short: "s",
        ..PAYLOAD
    },
    // Runtimes given code. `deno eval` and `bun run` are in RUNNING_SUBCOMMANDS.
    Payload {
        programs: &["bun", "tsx", "ts-node"],
        long: &["--eval", "--print"],
        short: "ep",
        ..PAYLOAD
    },
    Payload {
        programs: &["julia"],
        long: &["--eval", "--print"],
        short: "eE",
        ..PAYLOAD
    },
    Payload {
        programs: &["elixir", "groovy"],
        short: "e",
        ..PAYLOAD
    },
    Payload {
        programs: &["erl"],
        long: &["-eval"],
        ..PAYLOAD
    },
    // `hash -p /bin/rm r` makes `r` run `rm`.
    Payload {
        programs: &["hash"],
        short: "p",
        ..PAYLOAD
    },
    Payload {
        programs: &["rsync"],
        long: &["--rsh", "--rsync-path"],
        short: "e",
        ..PAYLOAD
    },
    Payload {
        programs: &["tar", "bsdtar", "gtar"],
        long: &[
            "--to-command",
            "--checkpoint-action",
            "--use-compress-program",
            "--info-script",
            "--new-volume-script",
            "--rsh-command",
        ],
        short: "I",
        ..PAYLOAD
    },
];

/// Subcommands of a subcommand CLI that run an arbitrary program.
pub(super) const RUNNING_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("npm", &["exec", "x"]),
    ("pnpm", &["exec", "dlx", "x"]),
    ("deno", &["eval", "run", "repl", "task"]),
    ("bun", &["run", "x", "exec"]),
    ("yarn", &["exec", "dlx"]),
];

/// Variables whose value is a command line some program runs. Assigning one on
/// the line (`GIT_PAGER='rm x' git log`, `env EDITOR=... git commit`,
/// `export BASH_ENV=...`) is reading that line as a command.
pub(super) const COMMAND_VARIABLES: &[&str] = &[
    "GIT_SSH_COMMAND",
    "GIT_SSH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_ASKPASS",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PROXY_COMMAND",
    "SSH_ASKPASS",
    "PAGER",
    "EDITOR",
    "VISUAL",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
];

/// Whether `git -c key=value` makes git run `value` as a command.
pub(super) fn git_key_runs_value(key: &str) -> bool {
    matches!(
        key,
        "core.fsmonitor"
            | "core.sshcommand"
            | "core.pager"
            | "core.editor"
            | "core.askpass"
            | "sequence.editor"
            | "diff.external"
            | "gpg.program"
            | "gpg.ssh.program"
            | "gpg.x509.program"
            | "protocol.ext.allow"
    ) || key.starts_with("filter.")
        || key.starts_with("alias.")
        || [
            ".helper",
            ".textconv",
            ".cmd",
            ".command",
            ".driver",
            ".program",
            ".path",
        ]
        .iter()
        .any(|suffix| key.ends_with(suffix))
}

/// The options a program accepts before the word that matters to a caller: the
/// command a wrapper runs, or the subcommand of a subcommand CLI.
pub(super) struct Options {
    pub(super) short_flags: &'static str,
    pub(super) short_values: &'static str,
    /// Short options whose value may only be attached (`-i{}`).
    pub(super) short_optional: &'static str,
    pub(super) long_flags: &'static [&'static str],
    pub(super) long_values: &'static [&'static str],
    /// `-5` is an option (`nice -5`).
    pub(super) numeric: bool,
    /// `+nightly` is an option (`cargo +nightly`).
    pub(super) plus: bool,
    /// The program also starts a command it is given (`uv run`, `npx`), which
    /// this module does not follow.
    pub(super) starts_command: bool,
}

pub(super) const NO_OPTIONS: Options = Options {
    short_flags: "",
    short_values: "",
    short_optional: "",
    long_flags: &[],
    long_values: &[],
    numeric: false,
    plus: false,
    starts_command: false,
};

/// What a subcommand CLI accepts that is not a help or version request.
pub(super) const HELP_AND_VERSION: Options = Options {
    short_flags: "hV",
    long_flags: &["help", "version"],
    ..NO_OPTIONS
};

pub(super) struct Wrapper {
    pub(super) name: &'static str,
    pub(super) options: Options,
    /// Positional arguments before the command (`timeout 5 cmd`).
    pub(super) positional: usize,
    /// Leading `NAME=value` words are assignments (`env`).
    pub(super) assignments: bool,
    /// The command is given to a shell as one string (`watch`).
    pub(super) shell_string: bool,
    /// Short options that make it look a name up instead of running it
    /// (`command -v rm`).
    pub(super) lookup: &'static str,
    /// What it runs is named by its input as well as by its arguments (`xargs`).
    pub(super) reads_command_from_input: bool,
}

pub(super) const WRAPPER: Wrapper = Wrapper {
    name: "",
    options: NO_OPTIONS,
    positional: 0,
    assignments: false,
    shell_string: false,
    lookup: "",
    reads_command_from_input: false,
};

pub(super) const WRAPPERS: &[Wrapper] = &[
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
        // `sudo FOO=1 cmd` sets FOO for cmd.
        assignments: true,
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
    // `xcrun [options] tool args` runs the tool it finds in the active toolchain.
    Wrapper {
        name: "xcrun",
        options: Options {
            short_flags: "vlnkrf",
            long_flags: &[
                "verbose",
                "log",
                "no-cache",
                "kill-cache",
                "run",
                "find",
                "show-sdk-path",
                "show-sdk-version",
                "show-sdk-platform-path",
                "show-sdk-platform-version",
                "show-toolchain-path",
            ],
            long_values: &["sdk", "toolchain"],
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
        lookup: "vV",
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
        reads_command_from_input: true,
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
        name: "toybox",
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

pub(super) const GIT: Options = Options {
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

pub(super) const DOCKER: Options = Options {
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

pub(super) const NODE_PACKAGE_MANAGER: Options = Options {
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

/// [`HELP_AND_VERSION`] for a CLI that also starts commands it is given.
const LAUNCHING_HELP_AND_VERSION: Options = Options {
    starts_command: true,
    ..HELP_AND_VERSION
};

/// Subcommand CLIs and the global options each accepts before its subcommand.
pub(super) const SUBCOMMAND_CLIS: &[(&str, Options)] = &[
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
            starts_command: true,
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
    ("bundle", LAUNCHING_HELP_AND_VERSION),
    ("bunx", LAUNCHING_HELP_AND_VERSION),
    ("bun", HELP_AND_VERSION),
    ("deno", HELP_AND_VERSION),
    ("dotnet", HELP_AND_VERSION),
    ("gh", HELP_AND_VERSION),
    ("go", HELP_AND_VERSION),
    ("mix", HELP_AND_VERSION),
    ("npx", LAUNCHING_HELP_AND_VERSION),
    ("pip", HELP_AND_VERSION),
    ("pipx", HELP_AND_VERSION),
    ("poetry", LAUNCHING_HELP_AND_VERSION),
    ("rails", HELP_AND_VERSION),
    ("systemctl", HELP_AND_VERSION),
    ("uv", LAUNCHING_HELP_AND_VERSION),
    ("uvx", LAUNCHING_HELP_AND_VERSION),
];

/// Programs that GNU tools installed beside the system's carry under a `g`
/// prefix (`gxargs`, `genv`, `gtimeout`), and that the tables know by their
/// plain name.
const GNU_PREFIXED: &[&str] = &[
    "env", "nice", "nohup", "stdbuf", "timeout", "xargs", "find", "sed", "make", "awk", "time",
];

/// The name the tables know `program` by: a `g`-prefixed GNU tool is the tool.
pub(super) fn canonical(program: &str) -> &str {
    match program.strip_prefix('g') {
        Some(rest) if GNU_PREFIXED.contains(&rest) => rest,
        _ => program,
    }
}

/// How [`Resolver::command`](super::resolver) treats a program, looked up once.
pub(super) enum Kind {
    Shell,
    /// `eval`, `source` and `.`.
    OpaqueBuiltin,
    OpaqueLauncher,
    Find,
    Wrapper(&'static Wrapper),
    SubcommandCli(&'static Options),
    Trap,
    Alias,
    /// `export`, `declare` and the like, which take assignments.
    Assigner,
    Launcher,
    Plain,
}

pub(super) fn kind_of(program: &str) -> Kind {
    if SHELLS.contains(&program) {
        Kind::Shell
    } else if OPAQUE_BUILTINS.contains(&program) {
        Kind::OpaqueBuiltin
    } else if OPAQUE_LAUNCHERS.contains(&program) {
        Kind::OpaqueLauncher
    } else if program == "find" {
        Kind::Find
    } else if let Some(wrapper) = WRAPPERS.iter().find(|wrapper| wrapper.name == program) {
        Kind::Wrapper(wrapper)
    } else if let Some((_, options)) = SUBCOMMAND_CLIS.iter().find(|(name, _)| *name == program) {
        Kind::SubcommandCli(options)
    } else if program == "trap" {
        Kind::Trap
    } else if program == "alias" {
        Kind::Alias
    } else if matches!(
        program,
        "export" | "declare" | "typeset" | "readonly" | "local"
    ) {
        Kind::Assigner
    } else if LAUNCHERS.contains(&program) {
        Kind::Launcher
    } else {
        Kind::Plain
    }
}
