//! The `builder` commands around a managed local `llama-server`, run against a
//! stand-in for that server.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Answers `/props` and chat like `llama-server`. It is still loading while a
/// file `loading` is next to it, and holds its answers while `hold` is.
const SERVER: &str = r#"#!/usr/bin/env python3
import http.server, json, os, socket, sys, time
# Python looks the host's name up before it listens, for half a minute on some Macs.
socket.getfqdn = lambda host="": host
here = os.path.dirname(os.path.abspath(sys.argv[0]))
args = sys.argv[1:]
value = lambda flag: args[args.index(flag) + 1]
exists = lambda name: os.path.exists(os.path.join(here, name))

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, code, body):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_GET(self):
        if self.headers.get("Authorization") != "Bearer " + os.environ["LLAMA_API_KEY"]:
            self.reply(401, {})
        elif exists("loading"):
            self.reply(503, {})
        elif self.path.startswith("/props"):
            window = {"n_ctx": int(value("--ctx-size"))}
            self.reply(200, {"default_generation_settings": window, "total_slots": 1})
        elif self.path == "/v1/models":
            self.reply(200, {"data": [{"id": value("--alias")}]})
        else:
            self.reply(200 if self.path == "/health" else 404, {})

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        open(os.path.join(here, "asked"), "w").close()
        while exists("hold"):
            time.sleep(0.02)
        message = {"role": "assistant", "content": "hello from " + value("--alias")}
        self.reply(200, {"choices": [{"index": 0, "finish_reason": "stop", "message": message}]})

http.server.ThreadingHTTPServer(("127.0.0.1", int(value("--port"))), Handler).serve_forever()
"#;

struct Setup {
    dir: tempfile::TempDir,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = self.command(&["local", "stop"]).output();
    }
}

impl Setup {
    /// Model files `one.gguf` and `two.gguf`, each set up as the profile of
    /// that name.
    fn new() -> Self {
        let setup = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let server = setup.path("llama-server");
        fs::write(&server, SERVER).unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["one", "two"] {
            let model = setup.path(&format!("{name}.gguf"));
            fs::write(&model, "gguf").unwrap();
            setup.ok(&[
                "local",
                "setup",
                model.to_str().unwrap(),
                "--profile",
                name,
                "--binary",
                server.to_str().unwrap(),
            ]);
        }
        setup.ok(&["--profile", "one", "config", "set", "stream=false"]);
        setup
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_builder"));
        command
            .arg("--home")
            .arg(self.path("home"))
            .args(args)
            .current_dir(self.dir.path())
            .stdin(Stdio::null());
        command
    }

    fn output(&self, args: &[&str]) -> (bool, String) {
        said(&self.command(args).output().unwrap())
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, text) = self.output(args);
        assert!(ok, "{args:?}: {text}");
        text
    }

    fn refused(&self, args: &[&str]) -> String {
        let (ok, text) = self.output(args);
        assert!(!ok, "{args:?}: {text}");
        text
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// The process id of the server Builder has on record.
    fn pid(&self) -> Option<u64> {
        let state = fs::read(self.path("home").join("local-server.json")).ok()?;
        serde_json::from_slice::<serde_json::Value>(&state).ok()?["pid"].as_u64()
    }
}

fn said(output: &Output) -> (bool, String) {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    (output.status.success(), String::from_utf8(text).unwrap())
}

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: u64) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8(output.stdout).unwrap();
    !state.trim().is_empty() && !state.contains('Z')
}

fn exists(path: &Path) -> Option<()> {
    path.exists().then_some(())
}

#[test]
fn looking_at_a_profile_never_loads_its_model_and_a_run_does() {
    let setup = Setup::new();
    let listed = setup.ok(&["--profile", "one", "models"]);
    assert!(listed.contains("stopped"), "{listed}");
    assert!(listed.lines().any(|line| line == "one"), "{listed}");
    let checked = setup.ok(&["--profile", "one", "doctor"]);
    assert!(checked.contains("local server: stopped"), "{checked}");
    assert_eq!(setup.pid(), None);

    let answer = setup.ok(&["--profile", "one", "run", "hi"]);
    assert!(answer.contains("Starting local llama-server"), "{answer}");
    assert!(answer.contains("hello from one"), "{answer}");
    let status = setup.ok(&["local", "status"]);
    assert!(status.contains("by no session"), "{status}");
    let again = setup.ok(&["--profile", "one", "run", "hi"]);
    assert!(!again.contains("Starting local"), "{again}");

    let pid = setup.pid().unwrap();
    setup.ok(&["local", "stop"]);
    assert!(!alive(pid));

    // A missing model is a finding of the checks, not a failure to run them.
    fs::remove_file(setup.path("one.gguf")).unwrap();
    let checked = setup.refused(&["--profile", "one", "doctor"]);
    assert!(checked.contains("✗ local model missing"), "{checked}");
    assert!(checked.contains("see the lines marked ✗"), "{checked}");
}

#[test]
fn a_server_another_session_uses_is_kept_until_that_session_ends() {
    let setup = Setup::new();
    fs::write(setup.path("hold"), "").unwrap();
    let session = setup.spawn(&["--profile", "one", "run", "hi"]);
    wait_for("request", || exists(&setup.path("asked")));
    let pid = setup.pid().unwrap();

    let refused = setup.refused(&["--profile", "two", "local", "start"]);
    assert!(refused.contains("in use by a Builder session"), "{refused}");
    let refused = setup.refused(&["--profile", "two", "run", "hi"]);
    assert!(refused.contains("builder local stop"), "{refused}");
    assert_eq!(setup.pid(), Some(pid));
    assert!(alive(pid));

    fs::remove_file(setup.path("hold")).unwrap();
    let (ok, answer) = said(&session.wait_with_output().unwrap());
    assert!(ok && answer.contains("hello from one"), "{answer}");
    let started = setup.ok(&["--profile", "two", "local", "start"]);
    assert!(started.contains("that ran 'one'"), "{started}");
    assert!(!alive(pid));
}

#[test]
fn ctrl_c_while_the_model_loads_stops_the_server() {
    let setup = Setup::new();
    fs::write(setup.path("loading"), "").unwrap();
    for args in [
        &["--profile", "one", "local", "start"][..],
        &["--profile", "one", "run", "hi"],
    ] {
        let start = setup.spawn(args);
        let pid = wait_for("server", || setup.pid());
        // Builder listens for ctrl+c before it starts the server.
        Command::new("kill")
            .args(["-INT", &start.id().to_string()])
            .status()
            .unwrap();
        let (ok, text) = said(&start.wait_with_output().unwrap());
        assert!(!ok && text.contains("Cancelled"), "{text}");
        assert!(!alive(pid), "{args:?}");
        assert_eq!(setup.pid(), None);
    }
}

#[test]
fn setup_does_not_take_over_a_profile_of_another_server() {
    let setup = Setup::new();
    let model = setup.path("one.gguf");
    setup.ok(&[
        "--profile",
        "local",
        "config",
        "set",
        "context_tokens=48000",
    ]);
    let config = setup.path("home").join("config.toml");
    let before = fs::read(&config).unwrap();
    let refused = setup.refused(&["local", "setup", model.to_str().unwrap()]);
    assert!(refused.contains("'local' already exists"), "{refused}");
    assert_eq!(fs::read(&config).unwrap(), before);

    // Its own profiles it changes, but only as asked.
    setup.ok(&["--profile", "one", "local", "setup", "--ctx-size", "65536"]);
    let shown = fs::read_to_string(&config).unwrap();
    assert!(shown.contains("ctx_size = 65536"), "{shown}");
    assert!(shown.contains("one.gguf"), "{shown}");
}
