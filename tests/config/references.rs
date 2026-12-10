//! A profile reference that names nothing is reported where it would be used,
//! never when the config loads, so `builder config` can always repair it.
use std::{path::Path, process::Output};

const DANGLING: &str = r#"default_profile = "local"

[profiles.local]
base_url = "http://127.0.0.1:9/v1"
model = "m"

[profiles.local.routing.planner]
profile = "clod"
"#;

fn builder(home: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_builder"))
        .env_remove("BUILDER_HOME")
        .arg("--home")
        .arg(home)
        .arg("-C")
        .arg(home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn home_with_dangling_reference() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.toml"), DANGLING).unwrap();
    home
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn config_commands_work_while_a_reference_dangles_and_can_repair_it() {
    let home = home_with_dangling_reference();

    let shown = builder(home.path(), &["config", "show"]);
    assert!(shown.status.success(), "{}", text(&shown.stderr));
    assert!(text(&shown.stdout).contains("clod"));

    let added = builder(
        home.path(),
        &[
            "config",
            "add",
            "clod",
            "--base-url",
            "http://127.0.0.1:9/v1",
            "--model",
            "m2",
        ],
    );
    assert!(added.status.success(), "{}", text(&added.stderr));
    let used = builder(home.path(), &["config", "use", "clod"]);
    assert!(used.status.success(), "{}", text(&used.stderr));
}

#[test]
fn starting_an_agent_fails_with_the_setting_and_the_fix() {
    let home = home_with_dangling_reference();
    let run = builder(home.path(), &["run", "hello"]);
    assert!(!run.status.success());
    let error = text(&run.stderr);
    assert!(
        error.contains("profiles.local.routing.planner.profile")
            && error.contains("'clod'")
            && error.contains("builder config add clod"),
        "{error}"
    );
}

#[test]
fn doctor_reports_the_dangling_reference() {
    let home = home_with_dangling_reference();
    let doctor = builder(home.path(), &["doctor"]);
    let report = text(&doctor.stdout);
    assert!(
        report.contains("configuration references") && report.contains("'clod'"),
        "{report}\n{}",
        text(&doctor.stderr)
    );
}

#[test]
fn a_config_error_is_reported_before_the_server_is_asked_anything() {
    // `--model` makes a start ask the server to resolve the name; a start that
    // cannot go ahead must say so first, without touching the network.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        DANGLING.replace("127.0.0.1:9", &listener.local_addr().unwrap().to_string()),
    )
    .unwrap();

    let run = builder(home.path(), &["--model", "other", "run", "hello"]);

    assert!(!run.status.success());
    assert!(
        text(&run.stderr).contains("'clod'"),
        "{}",
        text(&run.stderr)
    );
    assert!(
        listener.accept().is_err(),
        "the server was contacted before the config error was reported"
    );
}
