use anyhow::Result;
use builder::{presentation, terminal::ui};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::Store;

pub(crate) fn list(store: &Store) -> Result<()> {
    let sessions = store.sessions()?;
    if sessions.is_empty() {
        println!("No sessions yet. Run builder to start one.");
        return Ok(());
    }
    for session in &sessions {
        println!("{}", ui::safe(&presentation::format_session_row(session)));
    }
    Ok(())
}

pub(crate) fn export(store: &Store, id: &str, json: bool) -> Result<()> {
    let rendered = render_export(store, id, json)?;
    print!("{rendered}");
    Ok(())
}

fn render_export(store: &Store, id: &str, json: bool) -> Result<String> {
    let session = store.resolve(id)?;
    let messages = store.history_messages(&session.id)?;
    if json {
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(
                &serde_json::json!({"session": session, "messages": messages})
            )?
        ));
    }
    let markdown = presentation::format_session_markdown(&session, &messages);
    Ok(ui::safe(&markdown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use builder_core::domain::session::JournalRepository;

    #[test]
    fn render_export_supports_json_and_sanitized_markdown() {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let id = store
            .create(
                "Audit \x1b[31mTitle\x1b[0m",
                "local",
                workspace.path(),
                "sys",
            )
            .unwrap();
        store
            .append(&id, &Message::text(Role::User, "Check status"))
            .unwrap();
        store
            .append(
                &id,
                &Message {
                    images: vec![],
                    role: Role::Assistant,
                    content: Some("Running check".into()),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "tc1".into(),
                        kind: "function".into(),
                        function: Function {
                            name: "list_files".into(),
                            arguments: "{}".into(),
                        },
                    }],
                    tool_call_id: None,
                    provider_state: None,
                },
            )
            .unwrap();

        let md = render_export(&store, &id[..8], false).unwrap();
        assert!(md.starts_with("# Audit Title\n\n"));
        assert!(!md.contains('\x1b'));
        assert!(md.contains("## user\n\nCheck status"));
        assert!(md.contains("Tool: list_files\n\n```json\n{}\n```"));

        let json_text = render_export(&store, &id[..8], true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed["session"]["id"], id);
        assert_eq!(parsed["messages"].as_array().unwrap().len(), 3);
    }
}
