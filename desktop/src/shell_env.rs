//! The environment of the user's shell. An app opened from the Dock or a
//! launcher gets a bare one, without the `PATH` and API keys the shell sets up,
//! so the agent would not find `cargo` or a key that work in a terminal.

use std::{
    ffi::{OsStr, OsString},
    io::{IsTerminal, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Set in the copy of this program that has the shell's environment.
const ADOPTED: &str = "BUILDOG_DESKTOP_SHELL_ENV";
/// Set in the shell that is asked, so a profile can skip slow parts.
const RESOLVING: &str = "BUILDOG_RESOLVING_ENVIRONMENT";
/// Set when this program invokes itself from the user's shell only to print
/// every environment variable NUL-delimited between two marks and exit.
const DUMP_ENV: &str = "BUILDOG_DUMP_ENV";
/// Path to this executable passed through the environment so shell quoting
/// rules cannot break paths with spaces or special characters.
const DUMP_EXE: &str = "BUILDOG_DUMP_EXE";
/// A profile that waits for something must not keep the app from opening.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Shell profiles print things; what the helper prints is between two of these.
const MARK: &str = "__buildog_env__";

/// When invoked by [`adopt`] from the user's shell, write the inherited
/// environment NUL-delimited between two marks to standard output and exit.
pub fn maybe_dump_and_exit() {
    if std::env::var_os(DUMP_ENV).is_none() {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = write_env_dump(&mut out, std::env::vars_os());
    let _ = out.flush();
    std::process::exit(0);
}

fn write_env_dump(
    out: &mut impl Write,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> std::io::Result<()> {
    out.write_all(MARK.as_bytes())?;
    for (name, value) in vars {
        out.write_all(name.as_bytes())?;
        out.write_all(b"=")?;
        out.write_all(value.as_bytes())?;
        out.write_all(&[0])?;
    }
    out.write_all(MARK.as_bytes())
}

fn is_terminal_env(term: Option<&OsStr>, stdin_is_terminal: bool) -> bool {
    if stdin_is_terminal {
        return true;
    }
    term.is_some_and(|value| !value.is_empty() && value != OsStr::new("dumb"))
}

/// Start this program again with the environment of the user's shell, unless it
/// already has one. Returns when there is nothing to do or the shell fails.
pub fn adopt() {
    let term = std::env::var_os("TERM");
    let from_terminal = is_terminal_env(term.as_deref(), std::io::stdin().is_terminal());
    if from_terminal || std::env::var_os(ADOPTED).is_some() {
        return;
    }
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    let Some(environment) = from_shell(&program) else {
        return;
    };
    // `exec` keeps the process, so the Dock and the launcher follow the app.
    let error = Command::new(program)
        .args(std::env::args_os().skip(1))
        .envs(environment)
        .env(ADOPTED, "1")
        .exec();
    eprintln!("Could not use the shell's environment: {error}");
}

fn shell_name(shell: &OsStr) -> Option<String> {
    Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_ascii_lowercase())
}

/// Build the flags and command string for `shell` so it loads the user's
/// startup files and invokes the helper binary named in `BUILDOG_DUMP_EXE`.
fn shell_args(shell: &OsStr) -> &'static [&'static str] {
    match shell_name(shell).as_deref() {
        // csh/tcsh reject `-lc` and `-ilc`, only allowing `-ic` with a command.
        Some("tcsh" | "csh") => &["-ic", r#"exec "$BUILDOG_DUMP_EXE""#],
        // Nushell uses separate `-l -c` flags and `$env.<NAME>`.
        Some("nu") => &["-l", "-c", "^$env.BUILDOG_DUMP_EXE"],
        // Fish accepts separate `-i -l -c` flags and `"$VAR"` expansion.
        Some("fish") => &["-i", "-l", "-c", r#"exec "$BUILDOG_DUMP_EXE""#],
        // POSIX-compatible shells (zsh, bash, sh, dash, ksh, etc.).
        _ => &["-ilc", r#"exec "$BUILDOG_DUMP_EXE""#],
    }
}

fn from_shell(program: &Path) -> Option<Vec<(OsString, OsString)>> {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    if let Some(variables) = run_shell(&shell, shell_args(&shell), program, TIMEOUT) {
        return Some(variables);
    }
    // Fallback to a plain POSIX login shell if `$SHELL` is missing, non-POSIX,
    // or its interactive profile failed or timed out.
    run_shell(
        OsStr::new("/bin/sh"),
        &["-lc", r#"exec "$BUILDOG_DUMP_EXE""#],
        program,
        TIMEOUT,
    )
}

fn kill_process_group(child: &mut Child) {
    let pid = child.id();
    // Because the child was spawned with `.process_group(0)`, its PID equals
    // its PGID. Signaling `-<pid>` terminates hung profile subprocesses too.
    let _ = Command::new("kill")
        .args(["-9", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

fn run_shell(
    shell: &OsStr,
    args: &[&str],
    program: &Path,
    timeout: Duration,
) -> Option<Vec<(OsString, OsString)>> {
    let mut child = Command::new(shell)
        .args(args)
        .env(RESOLVING, "1")
        .env(DUMP_ENV, "1")
        .env(DUMP_EXE, program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A group of its own, so the shell cannot take the terminal or signals
        // and we can terminate the whole group on timeout.
        .process_group(0)
        .spawn()
        .ok()?;
    let mut output = child.stdout.take()?;
    let (send, receive) = mpsc::channel();
    // Reads up to the second mark, not to the end: a program that the profile
    // leaves running in the background holds the output open.
    std::thread::spawn(move || {
        let (mut bytes, mut chunk) = (Vec::new(), [0; 8192]);
        while let Ok(read @ 1..) = output.read(&mut chunk) {
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(variables) = parse(&bytes) {
                let _ = send.send(variables);
                return;
            }
        }
    });
    let variables = receive.recv_timeout(timeout).ok();
    if variables.is_none() {
        kill_process_group(&mut child);
    } else {
        let _ = child.kill();
        let _ = child.wait();
    }
    variables
}

/// The variables between the marks, without those that belong to the shell or
/// helper that printed them.
fn parse(bytes: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let mark = MARK.as_bytes();
    let find = |from: usize| {
        bytes[from..]
            .windows(mark.len())
            .position(|window| window == mark)
            .map(|at| from + at)
    };
    let start = find(0)? + mark.len();
    // Unix environment values can never contain NUL bytes, whereas every dumped
    // `NAME=VALUE` entry ends with NUL. Requiring the closing mark to sit on a
    // NUL boundary prevents an env value containing `MARK` from truncating the dump.
    let mut search = start;
    let end = loop {
        let at = find(search)?;
        if at == start || bytes[at - 1] == 0 {
            break at;
        }
        search = at + 1;
    };
    let own: [&[u8]; 7] = [
        b"_",
        b"PWD",
        b"OLDPWD",
        b"SHLVL",
        RESOLVING.as_bytes(),
        DUMP_ENV.as_bytes(),
        DUMP_EXE.as_bytes(),
    ];
    let variables: Vec<_> = bytes[start..end]
        .split(|byte| *byte == 0)
        .filter_map(|line| {
            let equals = line.iter().position(|byte| *byte == b'=')?;
            let (name, value) = (&line[..equals], &line[equals + 1..]);
            (!name.is_empty() && !own.contains(&name)).then(|| {
                (
                    OsString::from_vec(name.to_vec()),
                    OsString::from_vec(value.to_vec()),
                )
            })
        })
        .collect();
    (!variables.is_empty()).then_some(variables)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn variables_are_read_from_between_what_a_profile_prints() {
        let output = format!(
            "Welcome!\n{MARK}PATH=/a:/b\0KEY=a=b\nc\0EMPTY=\0SHLVL=2\0PWD=/\0{DUMP_ENV}=1\0{DUMP_EXE}=/bin/app\0{RESOLVING}=1\0{MARK}bye\0NOT=this"
        );
        let variables = parse(output.as_bytes()).unwrap();
        let expected = [("PATH", "/a:/b"), ("KEY", "a=b\nc"), ("EMPTY", "")];
        assert_eq!(
            variables,
            expected.map(|(name, value)| (name.into(), value.into()))
        );
        assert!(parse(b"no marks").is_none());
        assert!(parse(MARK.as_bytes()).is_none());
    }

    #[test]
    fn empty_or_shell_only_markers_are_rejected() {
        let empty = format!("banner\n{MARK}{MARK}");
        assert!(parse(empty.as_bytes()).is_none());

        let only_own = format!("{MARK}SHLVL=1\0PWD=/\0OLDPWD=/tmp\0_=env\0{DUMP_ENV}=1\0{MARK}");
        assert!(parse(only_own.as_bytes()).is_none());
    }

    #[test]
    fn env_dump_round_trips_through_parse() {
        let mut buf = Vec::new();
        write_env_dump(
            &mut buf,
            [
                ("PATH".into(), "/opt/homebrew/bin:/usr/bin".into()),
                ("API_KEY".into(), "sk=123\nline2".into()),
                ("EMPTY".into(), "".into()),
                (DUMP_ENV.into(), "1".into()),
                (DUMP_EXE.into(), "/Applications/Buildog.app/buildog".into()),
                (RESOLVING.into(), "1".into()),
            ],
        )
        .unwrap();
        let parsed = parse(&buf).unwrap();
        assert_eq!(
            parsed,
            vec![
                (
                    OsString::from("PATH"),
                    OsString::from("/opt/homebrew/bin:/usr/bin")
                ),
                (OsString::from("API_KEY"), OsString::from("sk=123\nline2")),
                (OsString::from("EMPTY"), OsString::from("")),
            ]
        );
    }

    #[test]
    fn env_value_containing_mark_does_not_truncate_dump() {
        let mut buf = Vec::new();
        write_env_dump(
            &mut buf,
            [
                (
                    "NOTE".into(),
                    format!("mentions {MARK} inside value").into(),
                ),
                ("AFTER".into(), "kept".into()),
            ],
        )
        .unwrap();
        let parsed = parse(&buf).unwrap();
        assert_eq!(
            parsed,
            vec![
                (
                    OsString::from("NOTE"),
                    OsString::from(format!("mentions {MARK} inside value"))
                ),
                (OsString::from("AFTER"), OsString::from("kept")),
            ]
        );
    }

    #[test]
    fn terminal_detection_ignores_empty_and_dumb_term() {
        assert!(!is_terminal_env(None, false));
        assert!(!is_terminal_env(Some(OsStr::new("")), false));
        assert!(!is_terminal_env(Some(OsStr::new("dumb")), false));
        assert!(is_terminal_env(Some(OsStr::new("xterm-256color")), false));
        assert!(is_terminal_env(None, true));
        assert!(is_terminal_env(Some(OsStr::new("dumb")), true));
    }

    #[test]
    fn shell_args_handle_posix_and_non_posix_shells() {
        assert_eq!(shell_args(OsStr::new("/bin/zsh"))[0], "-ilc");
        assert_eq!(shell_args(OsStr::new("/bin/bash"))[0], "-ilc");
        assert_eq!(shell_args(OsStr::new("/bin/tcsh"))[0], "-ic");
        assert_eq!(shell_args(OsStr::new("/bin/csh"))[0], "-ic");
        assert_eq!(
            shell_args(OsStr::new("/opt/homebrew/bin/nu")),
            &["-l", "-c", "^$env.BUILDOG_DUMP_EXE"]
        );
        assert_eq!(
            shell_args(OsStr::new("/opt/homebrew/bin/fish")),
            &["-i", "-l", "-c", r#"exec "$BUILDOG_DUMP_EXE""#]
        );
    }

    #[test]
    fn run_shell_captures_helper_output_and_kills_process_group_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("dump helper.sh");
        std::fs::write(
            &helper,
            format!("#!/bin/sh\nprintf '{MARK}BUILDOG_TEST_VAR=hello_world\\0{MARK}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let vars = run_shell(
            OsStr::new("/bin/sh"),
            &["-c", r#"exec "$BUILDOG_DUMP_EXE""#],
            &helper,
            Duration::from_secs(3),
        )
        .expect("helper script should produce parsed variables");
        assert!(
            vars.contains(&(
                OsString::from("BUILDOG_TEST_VAR"),
                OsString::from("hello_world")
            )),
            "unexpected vars: {vars:?}"
        );

        // Verify timeout kills the whole process group including background children.
        let pid_file = dir.path().join("grandchild.pid");
        let hanging_cmd = format!("sleep 30 & echo $! > '{}' ; wait", pid_file.display());
        let timed_out = run_shell(
            OsStr::new("/bin/sh"),
            &["-c", &hanging_cmd],
            &helper,
            Duration::from_millis(250),
        );
        assert!(timed_out.is_none());
        if let Ok(pid_text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_text.trim().parse::<u32>()
        {
            // Give the OS a moment to reap the SIGKILLed grandchild.
            std::thread::sleep(Duration::from_millis(50));
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            assert!(!alive, "hung grandchild {pid} should have been killed");
        }
    }
}
