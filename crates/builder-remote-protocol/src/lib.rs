//! What the Builder host and the remote gateway share: the bounded wire
//! messages between them and the web client both serve.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_REQUEST_BODY: usize = 128 * 1024;
pub const MAX_RESPONSE_BODY: usize = 8 * 1024 * 1024;
// A JSON response is carried as a JSON string, which can double quotes and
// backslashes on the wire while the decoded response remains capped at 8 MiB.
pub const MAX_WIRE_MESSAGE: usize = MAX_RESPONSE_BODY * 2 + 16 * 1024;

/// The web client the host and the gateway both serve, from this one table:
/// path, content type and bytes.
/// `app.js` is the entry module `index.html` loads; the rest are the modules it
/// imports, each at the path its `import` names.
pub const WEB_CLIENT: &[(&str, &str, &str)] = &[
    (
        "/",
        "text/html; charset=utf-8",
        include_str!("../../../remote/web/index.html"),
    ),
    (
        "/style.css",
        "text/css; charset=utf-8",
        include_str!("../../../remote/web/style.css"),
    ),
    (
        "/api.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/api.js"),
    ),
    (
        "/app.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/app.js"),
    ),
    (
        "/chat.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/chat.js"),
    ),
    (
        "/composer.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/composer.js"),
    ),
    (
        "/connection.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/connection.js"),
    ),
    (
        "/doctor.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/doctor.js"),
    ),
    (
        "/dom.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/dom.js"),
    ),
    (
        "/drawer.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/drawer.js"),
    ),
    (
        "/files.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/files.js"),
    ),
    (
        "/inspector.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/inspector.js"),
    ),
    (
        "/manage.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/manage.js"),
    ),
    (
        "/markdown.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/markdown.js"),
    ),
    (
        "/memories.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/memories.js"),
    ),
    (
        "/models.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/models.js"),
    ),
    (
        "/schedules.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/schedules.js"),
    ),
    (
        "/sessions.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/sessions.js"),
    ),
    (
        "/settings.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/settings.js"),
    ),
    (
        "/shell.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/shell.js"),
    ),
    (
        "/state.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/state.js"),
    ),
    (
        "/transcript.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/transcript.js"),
    ),
];

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostMessage {
    Hello {
        protocol: u16,
        device_id: String,
        device_name: String,
        credential: Credential,
    },
    Response {
        request_id: String,
        status: u16,
        body: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Credential {
    Enroll { code: String },
    Device { token: String },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayMessage {
    Ready {
        protocol: u16,
        device_id: String,
        device_token: Option<String>,
    },
    Request {
        request_id: String,
        method: String,
        path: String,
        body: String,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_kind_is_explicit_on_the_wire() {
        let value = serde_json::to_value(HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: "device".into(),
            device_name: "laptop".into(),
            credential: Credential::Enroll {
                code: "secret".into(),
            },
        })
        .unwrap();
        assert_eq!(value["type"], "hello");
        assert_eq!(value["credential"]["kind"], "enroll");
    }

    #[test]
    fn the_served_table_lists_every_file_of_the_web_client_and_each_is_an_import_or_entry() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../remote/web");
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .map(|name| {
                if name == "index.html" {
                    "/".into()
                } else {
                    format!("/{name}")
                }
            })
            .collect();
        let mut served: Vec<String> = WEB_CLIENT
            .iter()
            .map(|(path, ..)| (*path).to_owned())
            .collect();
        files.sort();
        served.sort();
        assert_eq!(served, files);
        let mut imported = std::collections::BTreeSet::new();
        for (path, kind, body) in WEB_CLIENT {
            assert!(kind.starts_with(if path.ends_with(".js") {
                "text/javascript"
            } else {
                "text/"
            }));
            for line in body.lines().filter(|line| line.starts_with("import ")) {
                let from = line.rsplit('\'').nth(1).unwrap();
                imported.insert(from.trim_start_matches('.').to_owned());
            }
        }
        for (path, ..) in WEB_CLIENT.iter().filter(|(path, ..)| path.ends_with(".js")) {
            assert!(
                *path == "/app.js" || imported.contains(*path),
                "{path} is served but nothing imports it"
            );
        }
    }
}
