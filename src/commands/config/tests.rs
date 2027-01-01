use super::{secret::apply_secret_event, update_profile, validate_transient_override_scope};
use crate::cli::Cli;
use builder_config::{self as config, Config};
use clap::Parser;

#[test]
fn transient_override_scope_rejects_unsupported_subcommands() {
    for bad in [
        vec!["buildog", "--model", "qwen4", "config", "show"],
        vec!["buildog", "--pick-model", "remote"],
        vec!["buildog", "--base-url", "http://127.0.0.1:1/v1", "sessions"],
        vec!["buildog", "--pick-model", "config", "show"],
        vec!["buildog", "--pick-model", "models"],
        vec!["buildog", "--pick-model", "doctor"],
        vec!["buildog", "--model", "qwen4", "config", "pipeline", "show"],
    ] {
        let cli = Cli::try_parse_from(bad.clone()).unwrap();
        assert!(
            validate_transient_override_scope(&cli).is_err(),
            "expected error for {bad:?}"
        );
    }

    for good in [
        vec!["buildog", "--model", "qwen4", "models"],
        vec![
            "buildog",
            "--model",
            "qwen4",
            "config",
            "show",
            "--effective",
        ],
        vec!["buildog", "--set", "stream=false", "config", "validate"],
        vec!["buildog", "--set", "stream=false", "doctor"],
        vec![
            "buildog",
            "--model",
            "qwen4",
            "--set",
            "stream=false",
            "acp",
        ],
        vec!["buildog", "--pipeline", "subagents=false", "acp"],
        vec![
            "buildog",
            "--pipeline",
            "subagents=false",
            "config",
            "show",
            "--effective",
        ],
        vec![
            "buildog",
            "--pipeline",
            "subagents=false",
            "config",
            "validate",
        ],
        vec![
            "buildog",
            "--model",
            "qwen4",
            "--set",
            "stream=false",
            "remote",
        ],
        vec!["buildog", "--pipeline", "subagents=false", "remote"],
        vec!["buildog", "--pick-model", "chat"],
        vec![
            "buildog",
            "--pipeline",
            "enabled=false",
            "config",
            "pipeline",
            "show",
        ],
    ] {
        let cli = Cli::try_parse_from(good.clone()).unwrap();
        assert!(
            validate_transient_override_scope(&cli).is_ok(),
            "expected ok for {good:?}"
        );
    }
}

#[test]
fn profile_updates_persist_valid_edits_and_reject_concurrent_changes() {
    let home = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.save(home.path()).unwrap();
    let (_, mut baseline) = Config::load_with_baseline(home.path()).unwrap();

    let (name, ()) = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
        profile.model = "qwen4-35b".into();
        Ok(())
    })
    .unwrap();
    assert_eq!(name, "local");
    assert_eq!(config.profiles["local"].model, "qwen4-35b");
    assert_eq!(
        Config::load(home.path()).unwrap().profiles["local"].model,
        "qwen4-35b"
    );

    // Invalid profile updates fail validation without modifying disk.
    let invalid = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
        profile.model.clear();
        Ok(())
    });
    assert!(invalid.is_err());
    assert_eq!(
        Config::load(home.path()).unwrap().profiles["local"].model,
        "qwen4-35b"
    );

    // Concurrent external edit triggers optimistic-lock conflict without clobbering.
    let mut external = Config::load(home.path()).unwrap();
    external.profiles.get_mut("local").unwrap().api_key =
        Some(config::Secret::Literal("super-secret-token".into()));
    external.save(home.path()).unwrap();

    let err = update_profile(home.path(), &mut baseline, &mut config, None, |profile| {
        profile.model = "stale-overwrite".into();
        Ok(())
    })
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("changed elsewhere"), "{msg}");
    assert!(!msg.contains("super-secret-token"), "must not leak secrets");
    assert_eq!(
        Config::load(home.path()).unwrap().profiles["local"].model,
        "qwen4-35b"
    );
}

#[test]
fn hidden_secret_input_handles_typing_backspace_release_and_ctrl_c() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    let mut buf = String::new();
    let press = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));

    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('s'), KeyModifiers::NONE))
            .unwrap()
            .is_continue()
    );
    // Release events (emitted on Windows) must be ignored.
    let mut release = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;
    assert!(
        apply_secret_event(&mut buf, Event::Key(release))
            .unwrap()
            .is_continue()
    );
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('x'), KeyModifiers::NONE))
            .unwrap()
            .is_continue()
    );
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Backspace, KeyModifiers::NONE))
            .unwrap()
            .is_continue()
    );
    assert!(
        apply_secret_event(&mut buf, Event::Paste("k-123\n".into()))
            .unwrap()
            .is_continue()
    );
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap()
            .is_break()
    );
    assert_eq!(buf, "sk-123");

    // Windows AltGr (CONTROL | ALT) characters like '@' and '\\' must be kept.
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('@'), altgr))
            .unwrap()
            .is_continue()
    );
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('\\'), altgr))
            .unwrap()
            .is_continue()
    );
    assert_eq!(buf, "sk-123@\\");

    // Caps Lock Ctrl+U clears the buffer; Caps Lock Ctrl+D ends input.
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('U'), KeyModifiers::CONTROL))
            .unwrap()
            .is_continue()
    );
    assert!(buf.is_empty());
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('D'), KeyModifiers::CONTROL))
            .unwrap()
            .is_break()
    );

    // Ctrl+C (with or without Caps Lock) cancels with an error.
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('c'), KeyModifiers::CONTROL)).is_err()
    );
    assert!(
        apply_secret_event(&mut buf, press(KeyCode::Char('C'), KeyModifiers::CONTROL)).is_err()
    );
}
