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
/// `js/app.js` is the entry module `index.html` loads; the rest are the modules
/// it imports, `js/core/` the shared leaves and `js/areas/` one module per area,
/// each at the path its `import` names.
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
        "/js/app.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/app.js"),
    ),
    (
        "/js/areas/changes.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/changes.js"),
    ),
    (
        "/js/areas/chat.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/chat.js"),
    ),
    (
        "/js/areas/connection.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/connection.js"),
    ),
    (
        "/js/areas/desktop.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/desktop.js"),
    ),
    (
        "/js/areas/doctor.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/doctor.js"),
    ),
    (
        "/js/areas/files.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/files.js"),
    ),
    (
        "/js/areas/manage.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/manage.js"),
    ),
    (
        "/js/areas/mcp_apps.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/mcp_apps.js"),
    ),
    (
        "/js/areas/memories.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/memories.js"),
    ),
    (
        "/js/areas/models.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/models.js"),
    ),
    (
        "/js/areas/schedules.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/schedules.js"),
    ),
    (
        "/js/areas/sessions.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/sessions.js"),
    ),
    (
        "/js/areas/settings.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/settings.js"),
    ),
    (
        "/js/areas/shell.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/shell.js"),
    ),
    (
        "/js/areas/subagents.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/subagents.js"),
    ),
    (
        "/js/areas/timeline.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/timeline.js"),
    ),
    (
        "/js/areas/transcript.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/transcript.js"),
    ),
    (
        "/js/areas/worktrees.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/areas/worktrees.js"),
    ),
    (
        "/js/core/api.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/api.js"),
    ),
    (
        "/js/core/composer.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/composer.js"),
    ),
    (
        "/js/core/desktop.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/desktop.js"),
    ),
    (
        "/js/core/diff.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/diff.js"),
    ),
    (
        "/js/core/dom.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/dom.js"),
    ),
    (
        "/js/core/drawer.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/drawer.js"),
    ),
    (
        "/js/core/highlight.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/highlight.js"),
    ),
    (
        "/js/core/icons.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/icons.js"),
    ),
    (
        "/js/core/inspector.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/inspector.js"),
    ),
    (
        "/js/core/markdown.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/markdown.js"),
    ),
    (
        "/js/core/messages.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/messages.js"),
    ),
    (
        "/js/core/state.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../remote/web/js/core/state.js"),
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
        fn walk(dir: &std::path::Path, prefix: &str, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), &format!("{prefix}{name}/"), files);
                } else if prefix == "/" && name == "index.html" {
                    files.push("/".into());
                } else {
                    files.push(format!("{prefix}{name}"));
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../remote/web"),
            "/",
            &mut files,
        );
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
            imported.extend(imports(path, body));
        }
        for (path, ..) in WEB_CLIENT.iter().filter(|(path, ..)| path.ends_with(".js")) {
            assert!(
                *path == "/js/app.js" || imported.contains(*path),
                "{path} is served but nothing imports it"
            );
        }
    }

    /// The modules the script served at `from` imports, as served paths: the
    /// quoted specifier that ends each static `import ... from '<path>';` or
    /// `import '<path>';` statement, whatever its quotes or line breaks,
    /// resolved against the folder of `from`.
    fn imports(from: &str, body: &str) -> Vec<String> {
        body.match_indices("import ")
            .filter(|(at, _)| *at == 0 || body[..*at].ends_with('\n'))
            .filter_map(|(at, _)| {
                let statement = body[at..].split(';').next()?;
                let end = statement.rfind(['\'', '"'])?;
                let start = statement[..end].rfind(['\'', '"'])?;
                let mut path: Vec<&str> = from.split('/').collect();
                path.pop();
                for part in statement[start + 1..end].split('/') {
                    match part {
                        "." => {}
                        ".." => {
                            path.pop();
                        }
                        part => path.push(part),
                    }
                }
                Some(path.join("/"))
            })
            .collect()
    }

    /// The modules of one import cycle, in order, or `None` when the graph has none.
    fn cycle(graph: &std::collections::BTreeMap<String, Vec<String>>) -> Option<Vec<String>> {
        fn visit(
            node: &str,
            graph: &std::collections::BTreeMap<String, Vec<String>>,
            path: &mut Vec<String>,
            done: &mut std::collections::BTreeSet<String>,
        ) -> Option<Vec<String>> {
            if let Some(at) = path.iter().position(|seen| seen == node) {
                let mut found = path[at..].to_vec();
                found.push(node.to_owned());
                return Some(found);
            }
            if !done.insert(node.to_owned()) {
                return None;
            }
            path.push(node.to_owned());
            for next in graph.get(node).into_iter().flatten() {
                if let Some(found) = visit(next, graph, path, done) {
                    return Some(found);
                }
            }
            path.pop();
            None
        }
        let mut done = std::collections::BTreeSet::new();
        graph
            .keys()
            .find_map(|node| visit(node, graph, &mut Vec::new(), &mut done))
    }

    #[test]
    fn imports_read_every_static_form_the_client_uses() {
        let body = "import { a } from './one.js';\nimport {\n  b,\n  c,\n} from \"./two.js\";\nimport './three.js';\nimport '../core/four.js';\nconst text = 'import x from \"./no.js\"';\n";
        assert_eq!(
            imports("/js/areas/page.js", body),
            [
                "/js/areas/one.js",
                "/js/areas/two.js",
                "/js/areas/three.js",
                "/js/core/four.js"
            ]
        );
    }

    #[test]
    fn a_cycle_is_reported_with_its_modules_and_a_tree_is_not() {
        let graph = |edges: &[(&str, &[&str])]| {
            edges
                .iter()
                .map(|(from, to)| {
                    (
                        (*from).to_owned(),
                        to.iter().map(|name| (*name).to_owned()).collect(),
                    )
                })
                .collect()
        };
        assert_eq!(
            cycle(&graph(&[
                ("/a.js", &["/b.js"]),
                ("/b.js", &["/c.js"]),
                ("/c.js", &["/a.js"])
            ])),
            Some(vec![
                "/a.js".into(),
                "/b.js".into(),
                "/c.js".into(),
                "/a.js".into()
            ])
        );
        assert_eq!(
            cycle(&graph(&[
                ("/a.js", &["/b.js", "/c.js"]),
                ("/b.js", &["/c.js"]),
                ("/c.js", &[])
            ])),
            None
        );
    }

    /// `js/core/` holds the leaves the areas share, so a leaf imports only
    /// other leaves (ARCHITECTURE.md).
    #[test]
    fn a_core_leaf_imports_only_other_leaves() {
        for (path, _, body) in WEB_CLIENT
            .iter()
            .filter(|(path, ..)| path.starts_with("/js/core/"))
        {
            let outside: Vec<String> = imports(path, body)
                .into_iter()
                .filter(|imported| !imported.starts_with("/js/core/"))
                .collect();
            assert_eq!(
                outside,
                Vec::<String>::new(),
                "{path} imports outside js/core/"
            );
        }
    }

    #[test]
    fn the_web_client_imports_form_no_cycle() {
        let graph = WEB_CLIENT
            .iter()
            .filter(|(path, ..)| path.ends_with(".js"))
            .map(|(path, _, body)| ((*path).to_owned(), imports(path, body)))
            .collect();
        // On failure the assertion shows the modules along the cycle.
        assert_eq!(cycle(&graph), None);
    }
}
