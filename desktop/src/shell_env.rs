//! The environment of the user's shell. An app opened from the Dock or a
//! launcher gets a bare one, without the `PATH` and API keys the shell sets up,
//! so the agent would not find `cargo` or a key that work in a terminal.

use std::{
    ffi::OsString,
    io::Read,
    os::unix::{ffi::OsStringExt, process::CommandExt},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Set in the copy of this program that has the shell's environment.
const ADOPTED: &str = "BUILDOG_DESKTOP_SHELL_ENV";
/// Set in the shell that is asked, so a profile can skip slow parts.
const RESOLVING: &str = "BUILDOG_RESOLVING_ENVIRONMENT";
/// A profile that waits for something must not keep the app from opening.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Shell profiles print things; what `env` prints is between two of these.
const MARK: &str = "__buildog_env__";

/// Start this program again with the environment of the user's shell, unless it
/// already has one. Returns when there is nothing to do or the shell fails.
pub fn adopt() {
    let from_terminal = std::env::var_os("TERM").is_some();
    if from_terminal || std::env::var_os(ADOPTED).is_some() {
        return;
    }
    let (Some(environment), Ok(program)) = (from_shell(), std::env::current_exe()) else {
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

fn from_shell() -> Option<Vec<(OsString, OsString)>> {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let mut child = Command::new(shell)
        .args(["-ilc", &format!("printf {MARK}; env -0; printf {MARK}")])
        .env(RESOLVING, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // A group of its own, so the shell cannot take the terminal or signals.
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
    let variables = receive.recv_timeout(TIMEOUT).ok();
    let _ = child.kill();
    let _ = child.wait();
    variables
}

/// The variables between the marks, without those that belong to the shell that
/// printed them.
fn parse(bytes: &[u8]) -> Option<Vec<(OsString, OsString)>> {
    let mark = MARK.as_bytes();
    let find = |from: usize| {
        bytes[from..]
            .windows(mark.len())
            .position(|window| window == mark)
            .map(|at| from + at)
    };
    let start = find(0)? + mark.len();
    let end = find(start)?;
    let variables = bytes[start..end]
        .split(|byte| *byte == 0)
        .filter_map(|line| {
            let equals = line.iter().position(|byte| *byte == b'=')?;
            let (name, value) = (&line[..equals], &line[equals + 1..]);
            let own: [&[u8]; 5] = [b"_", b"PWD", b"OLDPWD", b"SHLVL", RESOLVING.as_bytes()];
            (!name.is_empty() && !own.contains(&name)).then(|| {
                (
                    OsString::from_vec(name.to_vec()),
                    OsString::from_vec(value.to_vec()),
                )
            })
        })
        .collect();
    Some(variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_read_from_between_what_a_profile_prints() {
        let output = format!(
            "Welcome!\n{MARK}PATH=/a:/b\0KEY=a=b\nc\0EMPTY=\0SHLVL=2\0PWD=/\0{MARK}bye\0NOT=this"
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
}
