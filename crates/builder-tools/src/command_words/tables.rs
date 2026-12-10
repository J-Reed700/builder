//! The static tables the resolver reads: shells, launchers, wrappers and the
//! option grammar of each subcommand CLI.

pub(super) const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "ksh", "csh", "tcsh"];

/// Launchers whose arguments run commands in ways this module does not follow.
pub(super) const OPAQUE_LAUNCHERS: &[&str] = &[
    "su", "chroot", "unshare", "nsenter", "strace", "ltrace", "script", "expect", "parallel",
    "ssh", "flock",
];

/// Builtins that run text or a file the line does not contain.
pub(super) const OPAQUE_BUILTINS: &[&str] = &["eval", "source", "."];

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
}

pub(super) const NO_OPTIONS: Options = Options {
    short_flags: "",
    short_values: "",
    short_optional: "",
    long_flags: &[],
    long_values: &[],
    numeric: false,
    plus: false,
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
}

pub(super) const WRAPPER: Wrapper = Wrapper {
    name: "",
    options: NO_OPTIONS,
    positional: 0,
    assignments: false,
    shell_string: false,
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
