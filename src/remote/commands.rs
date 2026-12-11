//! `GET /api/commands`: the slash commands the web client can run, taken from
//! the one command table that also generates `/help` and the composer's menu.
//! The web palette is built from this response rather than a hard-coded list.

use super::Shared;
use crate::presentation::command_table;
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn router() -> Router<Arc<Shared>> {
    Router::new().route("/api/commands", get(|| async { Json(commands()) }))
}

fn commands() -> Value {
    let commands: Vec<Value> = command_table::remote()
        .map(|command| {
            json!({
                "name": command.name,
                "summary": command.summary,
                "usage": command.usage,
                "options": command
                    .options
                    .iter()
                    .map(|option| json!({
                        "term": option.term,
                        "description": option.description,
                    }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "commands": commands })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_exactly_the_remote_rows_of_the_table() {
        let value = commands();
        let served: Vec<&str> = value["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|command| command["name"].as_str().unwrap())
            .collect();
        let table: Vec<&str> = command_table::remote().map(|c| c.name).collect();
        assert_eq!(served, table);
        assert!(!served.contains(&"/trust"));
        let first = &value["commands"][0];
        assert_eq!(
            first["usage"],
            command_table::remote().next().unwrap().usage
        );
    }
}
