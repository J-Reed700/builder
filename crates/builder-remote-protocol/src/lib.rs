//! What the Builder host and the remote gateway share: the bounded wire
//! messages between them, shared HTTP DTOs, security constants/validators, and
//! the web client both serve.

pub mod dto;
pub use dto::*;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_REQUEST_BODY: usize = 128 * 1024;
pub const MAX_RESPONSE_BODY: usize = 8 * 1024 * 1024;
// A JSON response is carried as a JSON string, which can double quotes and
// backslashes on the wire while the decoded response remains capped at 8 MiB.
pub const MAX_WIRE_MESSAGE: usize = MAX_RESPONSE_BODY * 2 + 16 * 1024;
/// The route that starts a run, the one request that may carry pictures.
pub const RUN_PATH: &str = "/api/run";
/// The most a run request may hold. Pictures travel in it as base64, which the
/// wire's JSON string leaves as it is, so this fits [`MAX_WIRE_MESSAGE`] with
/// room for the text around them.
pub const MAX_RUN_REQUEST_BODY: usize = 15 * 1024 * 1024;

/// Maximum HTTP request body accepted for `method` and `path` (ignoring any
/// query string). Only `POST /api/run` receives [`MAX_RUN_REQUEST_BODY`]; all
/// other routes stay capped at [`MAX_REQUEST_BODY`].
pub fn request_body_limit(method: &str, path: &str) -> usize {
    let route = match path.split_once('?') {
        Some((route, _)) => route,
        None => path,
    };
    if method == "POST" && route == RUN_PATH {
        MAX_RUN_REQUEST_BODY
    } else {
        MAX_REQUEST_BODY
    }
}

/// Route path serving the sandboxed MCP App iframe shell.
pub const MCP_FRAME_PATH: &str = "/api/mcp/apps/frame";

/// Default Content-Security-Policy applied to all non-MCP-frame responses on
/// both the direct host and the gateway.
pub const CSP_DEFAULT: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; connect-src 'self'; img-src 'self' data: blob:; frame-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

/// Content-Security-Policy applied to the sandboxed MCP App iframe shell.
pub const CSP_MCP_FRAME: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

/// Cache-Control header value for content-hashed static assets under `/assets/` and `/fonts/`.
pub const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Whether `path` is a static immutable asset path (`/assets/*` or `/fonts/*`).
pub fn is_immutable_asset_path(path: &str) -> bool {
    path.starts_with("/assets/") || path.starts_with("/fonts/")
}

/// Whether an `If-None-Match` header value matches `etag` (supporting weak
/// prefixes `W/`, comma-separated ETag lists, and `*`).
pub fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let target = strip_weak_prefix(etag.trim());
    if_none_match.split(',').any(|part| {
        let candidate = part.trim();
        candidate == "*" || strip_weak_prefix(candidate) == target
    })
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/")
        .or_else(|| tag.strip_prefix("w/"))
        .unwrap_or(tag)
}

/// Whether an `Accept-Encoding` header permits `gzip` (rejecting explicit `q=0`).
pub fn accepts_gzip(accept_encoding: &str) -> bool {
    accept_encoding.split(',').any(|item| {
        let mut parts = item.split(';');
        let encoding = parts.next().unwrap_or("").trim();
        if !encoding.eq_ignore_ascii_case("gzip") {
            return false;
        }
        for param in parts {
            if let Some((key, value)) = param.split_once('=')
                && key.trim().eq_ignore_ascii_case("q")
            {
                return value.trim().parse::<f32>().is_ok_and(|q| q > 0.0);
            }
        }
        true
    })
}

/// Security headers attached to every HTTP response on both host and gateway.
pub const COMMON_SECURITY_HEADERS: &[(&str, &str)] = &[
    ("cache-control", "no-store"),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
    ),
];

/// Security headers attached to non-MCP-frame HTTP responses on both host and gateway.
pub const DEFAULT_SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-frame-options", "DENY"),
    ("cross-origin-opener-policy", "same-origin"),
    ("content-security-policy", CSP_DEFAULT),
];

/// Security headers attached to the sandboxed MCP App iframe response.
pub const MCP_FRAME_SECURITY_HEADERS: &[(&str, &str)] =
    &[("content-security-policy", CSP_MCP_FRAME)];

/// Validate an exact browser origin (`http://host[:port]` or `https://host[:port]`)
/// with no path, query, fragment, userinfo, quotes, whitespace, or control chars.
pub fn validate_origin(origin: &str) -> Result<(), &'static str> {
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return Err("Origin must start with http:// or https://");
    };
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@', '"', '\''])
        || authority.chars().any(char::is_whitespace)
        || !origin.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err("Origin must be an exact browser origin without a path or trailing slash");
    }
    Ok(())
}

/// Whether `value` is a 64-character ASCII hex secret (256-bit token/code).
pub fn is_hex_secret(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// One embedded static file served by both the direct host and the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub body: &'static [u8],
    pub gzip: Option<&'static [u8]>,
    pub etag: &'static str,
    pub immutable: bool,
}

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
    },
    Event {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        event: String,
        data: String,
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
    EventSubscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_event_id: Option<String>,
    },
    EventUnsubscribe,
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
    fn response_content_type_is_optional_for_backwards_compatibility() {
        let legacy = r#"{"type":"response","request_id":"r1","status":200,"body":"{}"}"#;
        let parsed: HostMessage = serde_json::from_str(legacy).unwrap();
        assert!(matches!(
            parsed,
            HostMessage::Response {
                ref request_id,
                status: 200,
                ref body,
                content_type: None,
            } if request_id == "r1" && body == "{}"
        ));
        let encoded = serde_json::to_string(&HostMessage::Response {
            request_id: "r2".into(),
            status: 200,
            body: "<html/>".into(),
            content_type: Some("text/html; charset=utf-8".into()),
        })
        .unwrap();
        assert!(encoded.contains("\"content_type\":\"text/html; charset=utf-8\""));
    }

    #[test]
    fn request_body_limit_raises_only_post_api_run() {
        assert_eq!(request_body_limit("POST", "/api/run"), MAX_RUN_REQUEST_BODY);
        assert_eq!(
            request_body_limit("POST", "/api/run?debug=1"),
            MAX_RUN_REQUEST_BODY
        );
        assert_eq!(request_body_limit("GET", "/api/run"), MAX_REQUEST_BODY);
        assert_eq!(request_body_limit("POST", "/api/pause"), MAX_REQUEST_BODY);
        assert_eq!(request_body_limit("POST", "/api/runs"), MAX_REQUEST_BODY);
        // Pictures are base64 text, which a wire message carries unescaped.
        const { assert!(MAX_RUN_REQUEST_BODY + MAX_REQUEST_BODY < MAX_WIRE_MESSAGE) };
    }

    #[test]
    fn validate_origin_and_hex_secret_enforce_canonical_rules() {
        assert!(validate_origin("https://builder.example.com").is_ok());
        assert!(validate_origin("http://127.0.0.1:7432").is_ok());
        for bad in [
            "",
            "ws://builder.example.com",
            "https://",
            "https://builder.example.com/",
            "https://builder.example.com/path",
            "https://user@builder.example.com",
            "https://builder.example.com?a=1",
            "https://builder.example.com#frag",
            "https://builder.example.com\"",
            "https://builder.example.com\n",
        ] {
            assert!(validate_origin(bad).is_err(), "{bad:?}");
        }
        assert!(is_hex_secret(&"ab".repeat(32)));
        assert!(!is_hex_secret(&"ab".repeat(31)));
        assert!(!is_hex_secret(&"zz".repeat(32)));
    }

    #[test]
    fn approval_reply_accepts_omitted_or_present_run_id() {
        let without_run: ApprovalReply =
            serde_json::from_str(r#"{"approval_id":"a1","allow":true}"#).unwrap();
        assert_eq!(without_run.run_id, None);
        assert_eq!(without_run.scope, ApprovalScope::Once);
        let with_run: ApprovalReply = serde_json::from_str(
            r#"{"run_id":"r1","approval_id":"a2","allow":true,"scope":"grant"}"#,
        )
        .unwrap();
        assert_eq!(with_run.run_id.as_deref(), Some("r1"));
        assert_eq!(with_run.scope, ApprovalScope::Grant);
    }

    fn assert_clone_eq<T: Clone + PartialEq + std::fmt::Debug>(value: &T) {
        assert_eq!(&value.clone(), value);
        assert!(!format!("{value:?}").is_empty());
    }

    #[test]
    fn event_relay_messages_round_trip_and_keep_optional_fields_clean() {
        let sub = serde_json::to_string(&GatewayMessage::EventSubscribe {
            last_event_id: Some("42".into()),
        })
        .unwrap();
        let parsed_sub = serde_json::from_str::<GatewayMessage>(&sub).unwrap();
        assert!(!format!("{parsed_sub:?}").is_empty());
        assert!(matches!(
            parsed_sub,
            GatewayMessage::EventSubscribe {
                last_event_id: Some(ref id),
            } if id == "42"
        ));
        let sub_plain_encoded = serde_json::to_string(&GatewayMessage::EventSubscribe {
            last_event_id: None,
        })
        .unwrap();
        assert_eq!(sub_plain_encoded, r#"{"type":"event_subscribe"}"#);
        let parsed_sub_plain = serde_json::from_str::<GatewayMessage>(&sub_plain_encoded).unwrap();
        assert!(!format!("{parsed_sub_plain:?}").is_empty());
        assert!(matches!(
            parsed_sub_plain,
            GatewayMessage::EventSubscribe {
                last_event_id: None
            }
        ));
        let unsub = serde_json::to_string(&GatewayMessage::EventUnsubscribe).unwrap();
        let parsed_unsub = serde_json::from_str::<GatewayMessage>(&unsub).unwrap();
        assert!(!format!("{parsed_unsub:?}").is_empty());
        assert!(matches!(parsed_unsub, GatewayMessage::EventUnsubscribe));
        let event = serde_json::to_string(&HostMessage::Event {
            id: Some("7".into()),
            event: "delta".into(),
            data: r#"{"seq":7}"#.into(),
        })
        .unwrap();
        let parsed_event = serde_json::from_str::<HostMessage>(&event).unwrap();
        assert!(!format!("{parsed_event:?}").is_empty());
        assert!(matches!(
            parsed_event,
            HostMessage::Event {
                id: Some(ref id),
                ref event,
                ref data,
            } if id == "7" && event == "delta" && data == r#"{"seq":7}"#
        ));
        let event_no_id = serde_json::to_string(&HostMessage::Event {
            id: None,
            event: "ping".into(),
            data: String::new(),
        })
        .unwrap();
        assert!(!event_no_id.contains("\"id\""));
        let parsed_no_id = serde_json::from_str::<HostMessage>(&event_no_id).unwrap();
        assert!(!format!("{parsed_no_id:?}").is_empty());
        assert!(matches!(
            parsed_no_id,
            HostMessage::Event {
                id: None,
                ref event,
                ref data,
            } if event == "ping" && data.is_empty()
        ));
    }

    #[test]
    fn immutable_paths_etags_and_gzip_negotiation_follow_http_rules() {
        assert!(is_immutable_asset_path("/assets/app-abc123.js"));
        assert!(is_immutable_asset_path("/fonts/inter-var.woff2"));
        assert!(!is_immutable_asset_path("/"));
        assert!(!is_immutable_asset_path("/style.css"));
        assert!(!is_immutable_asset_path("/js/app.js"));
        assert!(!is_immutable_asset_path("/api/status"));

        assert!(etag_matches("\"abc123\"", "\"abc123\""));
        assert!(etag_matches("W/\"abc123\"", "\"abc123\""));
        assert!(etag_matches("w/\"abc123\"", "W/\"abc123\""));
        assert!(etag_matches("\"other\", \"abc123\"", "\"abc123\""));
        assert!(etag_matches("*", "\"abc123\""));
        assert!(!etag_matches("\"other\"", "\"abc123\""));
        assert!(!etag_matches("", "\"abc123\""));

        assert!(accepts_gzip("gzip, deflate, br"));
        assert!(accepts_gzip("br, GZIP;q=0.8"));
        assert!(accepts_gzip("gzip;level=1"));
        assert!(accepts_gzip("gzip;bare"));
        assert!(!accepts_gzip("br, deflate"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("gzip; q=0.0, br"));
        assert!(!accepts_gzip("gzip;q=invalid"));
        assert!(!accepts_gzip(""));

        assert!(CSP_DEFAULT.contains("font-src 'self' data:;"));
        assert!(CSP_MCP_FRAME.contains("img-src data:;"));
        assert_clone_eq(&WEB_ASSETS[0]);
        assert_ne!(WEB_ASSETS[0], WEB_ASSETS[1]);
        assert_eq!(
            script_srcs(
                r#"<script src="/js/app.js"></script><script src='/js/theme-init.js'></script><img src=bare>"#
            ),
            vec!["/js/app.js".to_owned(), "/js/theme-init.js".to_owned()]
        );
    }

    #[test]
    fn the_served_table_lists_every_file_of_the_web_client_and_each_is_an_import_or_entry() {
        fn walk(dir: &std::path::Path, prefix: &str, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if !name.starts_with('.') {
                    if entry.file_type().unwrap().is_dir() {
                        walk(&entry.path(), &format!("{prefix}{name}/"), files);
                    } else if prefix == "/" && name == "index.html" {
                        files.push("/".into());
                    } else {
                        files.push(format!("{prefix}{name}"));
                    }
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../remote/web"),
            "/",
            &mut files,
        );
        let mut served: Vec<String> = WEB_ASSETS
            .iter()
            .map(|asset| asset.path.to_owned())
            .collect();
        files.sort();
        served.sort();
        assert_eq!(served, files);
        let mut imported = std::collections::BTreeSet::new();
        for asset in WEB_ASSETS {
            assert!(!asset.content_type.is_empty());
            assert!(asset.etag.starts_with('"') && asset.etag.ends_with('"'));
            assert_eq!(asset.immutable, is_immutable_asset_path(asset.path));
            if let Some(gz) = asset.gzip {
                assert!(gz.len() >= 18);
                assert_eq!(&gz[..3], &[0x1f, 0x8b, 0x08]);
                assert!(gz.len() < asset.body.len());
                let trailer_len = u32::from_le_bytes(gz[gz.len() - 4..].try_into().unwrap());
                assert_eq!(trailer_len, asset.body.len() as u32);
            }
        }
        let mut html_entries = std::collections::BTreeSet::new();
        for (path, kind, body) in WEB_CLIENT {
            assert!(kind.starts_with(if path.ends_with(".js") {
                "text/javascript"
            } else {
                "text/"
            }));
            if *path == "/" {
                html_entries.extend(script_srcs(body));
            }
            imported.extend(imports(path, body));
        }
        for (path, ..) in WEB_CLIENT
            .iter()
            .filter(|(path, ..)| path.ends_with(".js") && !is_immutable_asset_path(path))
        {
            assert!(
                *path == "/js/app.js" || html_entries.contains(*path) || imported.contains(*path),
                "{path} is served but nothing imports or loads it"
            );
        }
    }

    /// Script URLs referenced via `src="..."` or `src='...'` inside `index.html`.
    fn script_srcs(html: &str) -> Vec<String> {
        html.match_indices("src=")
            .filter_map(|(at, _)| {
                let rest = &html[at + 4..];
                let quote = rest.bytes().next()?;
                if quote != b'"' && quote != b'\'' {
                    return None;
                }
                let inner = &rest[1..];
                let end = inner.find(quote as char)?;
                Some(inner[..end].to_owned())
            })
            .collect()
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

    #[test]
    fn the_web_client_imports_form_no_cycle() {
        let graph = WEB_CLIENT
            .iter()
            .filter(|(path, ..)| path.ends_with(".js") && !is_immutable_asset_path(path))
            .map(|(path, _, body)| ((*path).to_owned(), imports(path, body)))
            .collect();
        // On failure the assertion shows the modules along the cycle.
        assert_eq!(cycle(&graph), None);
    }
}
