use super::*;

fn commands(line: &str) -> Vec<String> {
    resolve(line)
        .commands
        .iter()
        .map(|command| command.join(" "))
        .collect()
}

fn runs(line: &str, command: &str) -> bool {
    commands(line).iter().any(|c| c == command)
}

fn is_opaque(line: &str) -> bool {
    let resolved = resolve(line);
    !resolved.opaque.is_empty() || !resolved.blind.is_empty()
}

#[test]
fn a_path_and_quotes_reduce_to_the_program_name() {
    for line in [
        "/bin/rm x",
        "./rm x",
        // A local script named `rm` is read as `rm`: a rule over-matches it,
        // which is the safe side.
        "~/bin/rm x",
        "'rm' x",
        "\"rm\" x",
        "\\rm x",
        "r\"\"m x",
        "r\\m x",
        "/usr/bin/../bin/'r'm x",
        "$'\\x72m' x",
        "$'\\162\\155' x",
        "$'r\\x6d' x",
        "gxargs rm x",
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
            resolve(line).opaque.is_empty(),
            "{line:?}: {:?}",
            resolve(line).opaque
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
        assert!(!is_opaque(line), "{line:?}: {:?}", resolve(line).opaque);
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
        assert!(!is_opaque(line), "{line:?}: {:?}", resolve(line).opaque);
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
        assert!(is_opaque(line), "{line:?} resolved: {:?}", resolve(line));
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
        assert!(!is_opaque(line), "{line:?}: {:?}", resolve(line).opaque);
    }
}

#[test]
fn program_names_are_always_lowercased() {
    let out = resolve("RM -rf x; SUDO Rm y");
    assert!(
        out.commands
            .contains(&vec!["rm".into(), "-rf".into(), "x".into()])
    );
    assert!(out.commands.contains(&vec!["rm".into(), "y".into()]));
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
        "exec", "command", "tmux", "npx", "taskset", "coproc", "toybox", "pwsh",
    ] {
        assert!(runs_other_commands(program), "{program}");
    }
    for program in ["cargo", "rm", "git", "ls"] {
        assert!(!runs_other_commands(program), "{program}");
    }
    assert!(is_subcommand_cli("git") && !is_subcommand_cli("rm"));
}

#[test]
fn no_program_is_in_two_of_the_kind_tables() {
    for launcher in LAUNCHERS {
        assert!(
            !SUBCOMMAND_CLIS.iter().any(|(name, _)| name == launcher),
            "{launcher} is in LAUNCHERS and SUBCOMMAND_CLIS; set `starts_command` instead"
        );
        assert!(matches!(kind_of(launcher), Kind::Launcher), "{launcher}");
    }
    assert!(matches!(kind_of("uv"), Kind::SubcommandCli(o) if o.starts_command));
    assert!(runs_other_commands("uv") && runs_other_commands("tmux"));
    assert!(!runs_other_commands("git"));
}

/// Elsewhere a Git for Windows command's name is free for an alias, which a
/// rule for the command it runs could not see through.
#[test]
fn a_git_for_windows_command_is_a_known_subcommand_only_on_windows() {
    for name in GIT_FOR_WINDOWS_SUBCOMMANDS {
        assert_eq!(is_git_subcommand(name), cfg!(windows), "{name}");
    }
}

#[test]
fn deeply_nested_parameter_expansions_do_not_stack_overflow() {
    let mut line = String::from("echo ");
    for _ in 0..500 {
        line.push_str("${a:-");
    }
    line.push_str("$(rm x)");
    for _ in 0..500 {
        line.push('}');
    }
    let resolved = resolve(&line);
    assert!(
        !resolved.opaque.is_empty(),
        "deeply nested parameter expansion must be marked opaque: {resolved:?}"
    );
}

#[test]
fn windows_backslash_paths_reduce_to_program_name() {
    assert_eq!(program_name(r"C:\bin\rm.exe"), "rm");
    assert_eq!(program_name(r"C:\Windows\System32\CMD.EXE"), "CMD");
    assert_eq!(program_name(r"C:/tools\git.bat"), "git");
    assert!(runs(r#""C:\bin\rm.exe" -rf x"#, "rm -rf x"));
    assert!(runs(r#"'C:\bin\RM.EXE' x"#, "rm x"));
}

#[test]
fn git_config_env_exec_path_and_clone_config_are_resolved_or_flagged() {
    // Space-separated `--config-env` must be flagged opaque just like `--config-env=`.
    for line in [
        "git --config-env core.pager=P log",
        "git --config-env core.sshCommand=CMD fetch",
        "git --config-env=core.pager=P log",
    ] {
        assert!(is_opaque(line), "{line}: {:?}", resolve(line));
    }

    // `--exec-path=...` and `--exec-path <dir>` must NEVER be skipped as benign flags.
    for line in [
        "git --exec-path=/tmp/evil status",
        "git --exec-path /tmp/evil status",
        "git --exec-path",
    ] {
        let resolved = resolve(line);
        assert!(
            !resolved.blind.is_empty(),
            "{line} must be flagged blind: {resolved:?}"
        );
    }
    // `--exec-path=/tmp/evil push` still resolves `git push` AND flags blind.
    let exec_push = resolve("git --exec-path=/tmp/evil push");
    assert!(!exec_push.blind.is_empty(), "{exec_push:?}");
    assert!(
        exec_push.commands.iter().any(|c| c == &["git", "push"]),
        "{exec_push:?}"
    );

    // `git clone -c` / `--config` must resolve command-running config keys.
    for line in [
        "git clone -c core.sshCommand='rm x' https://example.com/repo",
        "git clone -ccore.sshCommand='rm x' https://example.com/repo",
        "git clone --config core.fsmonitor='rm x' https://example.com/repo",
        "git clone --config=core.pager='rm x' https://example.com/repo",
    ] {
        assert!(runs(line, "rm x"), "{line}: {:?}", resolve(line));
    }
    // `core.hooksPath` overrides where git runs hooks -> flagged blind.
    assert!(
        !resolve("git clone -c core.hooksPath=/tmp/evil https://example.com/repo")
            .blind
            .is_empty()
    );
    // Benign clone config stays clean.
    assert!(!is_opaque(
        "git clone -c user.name=alice https://example.com/repo"
    ));
}

#[test]
fn ansi_c_escapes_decode_the_way_bash_does() {
    for (quoted, word) in [
        (
            r"$'\a\b\e\E\f\n\r\t\v'",
            "\u{7}\u{8}\u{1b}\u{1b}\u{c}\n\r\t\u{b}",
        ),
        (r#"$'\\\'\"\?'"#, "\\'\"?"),
        (r"$'\162\0155'", "r\r5"),
        (r"$'\x72\x6D'", "rm"),
        (r"$'\xZZ'", "\\xZZ"),
        (r"$'\u0072\U0000006d'", "rm"),
        (r"$'\uZZ'", "\\uZZ"),
        (r"$'\UFFFFFFFF'", "\\UFFFFFFFF"),
        (r"$'\cA'", "\u{1}"),
        (r"$'\c'", "\\c"),
        (r"$'\q'", "\\q"),
        // Bash ends the string at an escape that makes a NUL.
        (r"$'rm\0gone'", "rm"),
        (r"$'rm\x00gone'", "rm"),
        (r"$'rm\u0000gone'", "rm"),
        (r"$'rm\c@gone'", "rm"),
    ] {
        let resolved = resolve(&format!("echo {quoted}"));
        assert_eq!(resolved.commands[0][1], word, "{quoted}");
    }
}

#[test]
fn a_command_is_found_past_quotes_and_brackets_inside_an_expansion() {
    for line in [
        r#"echo $(echo ')' ; rm x)"#,
        r#"echo $(echo "a\")" ; rm x)"#,
        r"echo $(echo \) ; rm x)",
        r"echo $( (true) ; rm x)",
        r#"echo "$(rm x)""#,
        r#"echo "\"`rm x`""#,
        r"echo `echo \`rm x\``",
        r"echo ${a:-${b:-$(rm x)}}",
        r"echo ${a:-\}$(rm x)}",
    ] {
        assert!(runs(line, "rm x"), "{line}: {:?}", commands(line));
    }
}

#[test]
fn an_unfinished_line_is_opaque() {
    for line in [
        "echo $(rm x",
        "echo `rm x",
        "echo ${a:-rm x",
        r#"echo "rm x"#,
        r#"echo $(echo "rm x"#,
        "echo $(echo 'rm x",
    ] {
        assert!(is_opaque(line), "{line}");
    }
}

#[test]
fn malformed_substitutions_fail_closed_in_control_operator_check() {
    for line in [
        "echo $(evil",
        "echo `evil",
        "echo ${unterminated",
        "echo \"unterminated",
    ] {
        assert!(
            super::has_unquoted_control_operator(line),
            "expected malformed command to fail closed: {line}"
        );
    }
    assert!(!super::has_unquoted_control_operator(
        "echo 'safe $(literal)'"
    ));
}
