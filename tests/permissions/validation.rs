//! `builder config validate` on the `[permissions]` table: an `ask_tools` entry
//! that can never ask is reported, and one that can is not.
use builder_core::config::Config;
use std::process::Command;

fn validate(ask_tools: &[&str]) -> String {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.permissions.ask_tools = ask_tools.iter().map(|tool| (*tool).into()).collect();
    config.save(home.path()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_builder"))
        .env_remove("BUILDER_HOME")
        .arg("--home")
        .arg(home.path())
        .arg("-C")
        .arg(workspace.path())
        .args(["config", "validate"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn an_ask_for_a_tool_that_only_reads_is_a_warning() {
    let out = validate(&[
        "read_file",
        "research",
        "write_file",
        "edit_file",
        "multi_edit",
        "apply_patch",
    ]);
    assert!(
        out.contains("[warning] permissions: ask_tools entry `read_file` has no effect"),
        "{out}"
    );
    assert!(
        out.contains("ask_tools entry `research` only asks about the calls"),
        "{out}"
    );
    assert!(!out.contains("`write_file`"), "{out}");
    assert!(out.contains("(2 warning(s))"), "{out}");
}

#[test]
fn asking_about_only_some_of_the_file_writing_tools_names_the_others() {
    let out = validate(&["write_file"]);
    assert!(
        out.contains("ask_tools names write_file but not apply_patch, edit_file, multi_edit"),
        "{out}"
    );
    assert!(out.contains("(1 warning(s))"), "{out}");
}

#[test]
fn an_ask_that_can_fire_is_not_reported() {
    let out = validate(&[
        "shell",
        "write_file",
        "edit_file",
        "multi_edit",
        "apply_patch",
    ]);
    assert!(out.contains("(0 warning(s))"), "{out}");
}
