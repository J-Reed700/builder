use super::{
    fetch::{WebFetchRequest, web_fetch, web_fetch_with_policy},
    html::{decode_entities, extract_attr, extract_focused_sections, html_to_markdown},
    search::{
        BingBackend, BraveBackend, DuckDuckGoBackend, SearxngBackend, TavilyBackend,
        WebSearchRequest, parse_duckduckgo_html, unwrap_ddg_url, web_search_with_backend,
    },
    ssrf::{SsrfPolicy, is_blocked_hostname, is_blocked_ip, parse_and_validate_url},
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use url::Url;

/// Minimal deterministic local HTTP/1.1 mock server for unit tests (zero live internet).
async fn spawn_mock_http<F>(handler: F) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(String) -> String + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let resp = handler(req);
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, task)
}

fn http_response(status: &str, content_type: &str, extra_headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    )
}

#[test]
fn ssrf_blocks_private_loopback_link_local_metadata_and_ipv6_ranges() {
    let blocked_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(127, 255, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), // AWS/GCP/Azure metadata
        IpAddr::V4(Ipv4Addr::new(169, 254, 170, 2)),   // ECS metadata
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),      // CGNAT
        IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)), // Alibaba metadata
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fd12:3456::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
        IpAddr::V6("ff02::1".parse().unwrap()),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
        IpAddr::V6("::ffff:10.0.0.5".parse().unwrap()),
        IpAddr::V6("64:ff9b::10.0.0.1".parse().unwrap()),
        IpAddr::V6("64:ff9b:1::1".parse().unwrap()),
        IpAddr::V6("2002:0a00:0001::1".parse().unwrap()),
    ];
    for ip in blocked_ips {
        assert!(is_blocked_ip(*ip), "expected {ip} to be blocked");
    }

    let allowed_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()),
        IpAddr::V6("::ffff:93.184.216.34".parse().unwrap()),
    ];
    for ip in allowed_ips {
        assert!(!is_blocked_ip(*ip), "expected {ip} to be allowed");
    }

    for host in [
        "localhost",
        "LOCALHOST.",
        "sub.localhost",
        "printer.local",
        "metadata.google.internal",
        "metadata.google.internal.",
        "metadata.goog",
        "service.internal",
        "redis",
    ] {
        assert!(is_blocked_hostname(host), "expected `{host}` to be blocked");
    }
    assert!(!is_blocked_hostname("docs.rs"));
    assert!(!is_blocked_hostname("example.com"));
}

#[test]
fn ssrf_rejects_bad_schemes_userinfo_and_metadata_urls() {
    for bad in [
        "",
        "file:///etc/passwd",
        "ftp://example.com/file",
        "gopher://127.0.0.1:6379/_INFO",
        "javascript:alert(1)",
        "https://user:pass@example.com/secret",
        "http://127.0.0.1:8080/admin",
        "http://[::1]:8080/",
        "http://169.254.169.254/latest/meta-data/",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://10.0.0.1/internal",
        "http://192.168.1.1/",
        "http://2130706433/", // decimal 127.0.0.1
    ] {
        assert!(
            parse_and_validate_url(bad).is_err(),
            "expected `{bad}` to be rejected"
        );
    }
    assert!(parse_and_validate_url("https://example.com/docs").is_ok());
}

#[tokio::test]
async fn web_fetch_strict_policy_blocks_loopback_and_redirects_to_blocked_targets() {
    let dir = tempfile::tempdir().unwrap();
    // Strict production policy refuses loopback directly before connecting.
    let err = web_fetch(
        dir.path(),
        &WebFetchRequest {
            url: "http://127.0.0.1:9/secret".into(),
            max_bytes: None,
            focus: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("Blocked SSRF"),
        "expected SSRF error, got: {err:#}"
    );

    // Even when loopback is allowed for the initial mock server, redirecting to
    // AWS metadata (169.254.169.254) MUST be blocked on the redirect hop!
    let (addr, server) = spawn_mock_http(|_| {
        http_response(
            "302 Found",
            "text/plain",
            "Location: http://169.254.169.254/latest/meta-data/\r\n",
            "",
        )
    })
    .await;

    let err = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/start"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("Blocked SSRF"),
        "expected SSRF block on redirect, got: {err:#}"
    );
    server.abort();
}

#[test]
fn html_to_markdown_strips_chrome_decodes_entities_and_resolves_links() {
    let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>Rust &amp; Friends &mdash; Guide</title>
  <style>body { color: red; }</style>
  <script>window.secret = "ignore me";</script>
</head>
<body>
  <header><nav><a href="/home">Home</a></nav></header>
  <main>
    <h1>Welcome to <code>Builder</code></h1>
    <p>Visit <a href="/docs/start">Getting Started</a> or <a href="javascript:evil()">bad</a>.</p>
    <ul>
      <li>Fast &amp; safe &#x2713;</li>
      <li>Zero unsafe code</li>
    </ul>
    <pre><code>fn main() {
    println!("hi");
}</code></pre>
  </main>
  <footer>Copyright 2026</footer>
</body>
</html>"#;
    let base = Url::parse("https://example.com/guide/intro").unwrap();
    let extracted = html_to_markdown(html, Some(&base));
    assert_eq!(extracted.title.as_deref(), Some("Rust & Friends — Guide"));
    assert!(extracted.markdown.contains("# Welcome to `Builder`"));
    assert!(
        extracted
            .markdown
            .contains("[Getting Started](https://example.com/docs/start)")
    );
    assert!(extracted.markdown.contains("- Fast & safe ✓"));
    assert!(extracted.markdown.contains("fn main()"));
    assert!(!extracted.markdown.contains("color: red"));
    assert!(!extracted.markdown.contains("ignore me"));
    assert!(!extracted.markdown.contains("Copyright 2026"));
    assert!(!extracted.markdown.contains("Home"));
    assert!(!extracted.markdown.contains("javascript:"));
    assert_eq!(
        decode_entities("a &lt; b &amp; &#65; &#x42;"),
        "a < b & A B"
    );
}

#[test]
fn focus_extracts_relevant_sections_on_long_documents() {
    let mut doc = String::new();
    doc.push_str("# Introduction\n\n");
    doc.push_str(&"General background text. ".repeat(80));
    doc.push_str(
        "\n\n# Authentication\n\nUse Bearer tokens and rotate API credentials regularly.\n",
    );
    doc.push_str("\n\n# Appendix\n\n");
    doc.push_str(&"Unrelated appendix notes. ".repeat(80));

    let focused = extract_focused_sections(&doc, "authentication bearer", 1024);
    assert!(focused.contains("# Authentication"), "{focused}");
    assert!(focused.contains("Bearer tokens"), "{focused}");
    assert!(!focused.contains("Unrelated appendix"), "{focused}");
}

#[tokio::test]
async fn web_fetch_extracts_redacts_secrets_follows_safe_redirects_and_spills_large_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, server) = spawn_mock_http(|req| {
        if req.starts_with("GET /redirect ") {
            http_response("302 Found", "text/plain", "Location: /page\r\n", "")
        } else if req.starts_with("GET /page ") {
            let body = "<html><head><title>Docs</title></head><body><h1>API</h1>\
                <p>Leaked token: sk-ant-api03-abcdefghijklmnop1234567890</p></body></html>";
            http_response("200 OK", "text/html; charset=utf-8", "", body)
        } else if req.starts_with("GET /binary ") {
            http_response("200 OK", "application/pdf", "", "%PDF-1.7 binary")
        } else if req.starts_with("GET /large ") {
            let mut body = String::from("<html><body><h1>Large</h1>");
            for i in 0..600 {
                body.push_str(&format!(
                    "<p>Paragraph {i:04}: content padding padding padding.</p>\n"
                ));
            }
            body.push_str("</body></html>");
            http_response("200 OK", "text/html", "", &body)
        } else {
            http_response("404 Not Found", "text/plain", "", "missing")
        }
    })
    .await;

    // 1. Safe redirect + HTML extraction + secret redaction.
    let fetched = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/redirect"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap();
    assert!(
        fetched.contains(&format!("URL: http://{addr}/page")),
        "{fetched}"
    );
    assert!(fetched.contains("Title: Docs"), "{fetched}");
    assert!(fetched.contains("# API"), "{fetched}");
    assert!(fetched.contains("[REDACTED:ANTHROPIC_KEY]"), "{fetched}");
    assert!(!fetched.contains("sk-ant-api03-"), "{fetched}");

    // 2. Binary content rejected cleanly.
    let bin_err = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/binary"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap_err();
    assert!(
        bin_err.to_string().contains("application/pdf"),
        "{bin_err:#}"
    );

    // 3. Large page spills to `.builder/tool-outputs/web-fetch-*.log`.
    let spilled = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/large"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap();
    assert!(
        spilled.contains(".builder/tool-outputs/web-fetch-"),
        "{spilled}"
    );
    assert!(spilled.contains("middle truncated"), "{spilled}");

    // 4. `max_bytes` bounds download and reports truncation.
    let capped = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/large"),
            max_bytes: Some(2048),
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap();
    assert!(capped.contains("truncated before extraction"), "{capped}");

    server.abort();
}

#[test]
fn ddg_html_parser_unwraps_redirects_and_extracts_snippets() {
    assert_eq!(
        unwrap_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Fserde&rut=abc").as_deref(),
        Some("https://docs.rs/serde")
    );
    let sample = r##"
    <div class="result">
      <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F">The Rust <b>Book</b></a>
      <a class="result__snippet" href="#">Learn Rust &amp; ownership.</a>
    </div>
    <div class="result">
      <a class="result__a" href="https://example.org/post">Other Post</a>
      <div class="result__snippet">Another snippet</div>
    </div>"##;
    let parsed = parse_duckduckgo_html(sample);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].title, "The Rust Book");
    assert_eq!(parsed[0].url, "https://doc.rust-lang.org/book/");
    assert_eq!(parsed[0].snippet, "Learn Rust & ownership.");
    assert_eq!(parsed[1].url, "https://example.org/post");
}

#[tokio::test]
async fn web_search_backends_work_against_local_mock_servers_with_domain_filter_and_redaction() {
    let (addr, server) = spawn_mock_http(|req| {
        if req.starts_with("GET /ddg") {
            let body = r#"
            <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio">Tokio Docs</a>
            <a class="result__snippet">Async runtime token=sk-proj-1234567890abcdefghijklmnop</a>
            <a class="result__a" href="https://unrelated.example/page">Unrelated</a>
            <a class="result__snippet">Should be filtered out by domain</a>"#;
            http_response("200 OK", "text/html", "", body)
        } else if req.starts_with("GET /brave") {
            let body = serde_json::json!({
                "web": {
                    "results": [
                        {"title": "Brave Hit", "url": "https://docs.rs/reqwest", "description": "HTTP client"}
                    ]
                }
            })
            .to_string();
            http_response("200 OK", "application/json", "", &body)
        } else if req.starts_with("POST /tavily") {
            let body = serde_json::json!({
                "results": [
                    {"title": "Tavily Hit", "url": "https://docs.rs/axum", "content": "Web framework"}
                ]
            })
            .to_string();
            http_response("200 OK", "application/json", "", &body)
        } else if req.starts_with("GET /bing") {
            let body = serde_json::json!({
                "webPages": {
                    "value": [
                        {"name": "Bing Hit", "url": "https://docs.rs/serde", "snippet": "Serialization"}
                    ]
                }
            })
            .to_string();
            http_response("200 OK", "application/json", "", &body)
        } else if req.starts_with("GET /searxng/search") {
            let body = serde_json::json!({
                "results": [
                    {"title": "SearXNG Hit", "url": "https://docs.rs/clap", "content": "CLI parser"}
                ]
            })
            .to_string();
            http_response("200 OK", "application/json", "", &body)
        } else {
            http_response("404 Not Found", "text/plain", "", "not found")
        }
    })
    .await;

    let req = WebSearchRequest {
        query: "rust async".into(),
        max_results: Some(5),
        domains: Some(vec!["docs.rs".into()]),
    };

    // DuckDuckGo with domain filtering + secret redaction.
    let ddg = DuckDuckGoBackend::with_endpoint_for_test(format!("http://{addr}/ddg"));
    let ddg_out = web_search_with_backend(&ddg, &req).await.unwrap();
    assert!(ddg_out.contains("Tokio Docs"), "{ddg_out}");
    assert!(ddg_out.contains("https://docs.rs/tokio"), "{ddg_out}");
    assert!(ddg_out.contains("[REDACTED:API_KEY]"), "{ddg_out}");
    assert!(!ddg_out.contains("sk-proj-"), "{ddg_out}");
    assert!(!ddg_out.contains("unrelated.example"), "{ddg_out}");

    // Brave
    let brave = BraveBackend::with_endpoint_for_test("k".into(), format!("http://{addr}/brave"));
    let brave_out = web_search_with_backend(&brave, &req).await.unwrap();
    assert!(brave_out.contains("Brave Hit") && brave_out.contains("https://docs.rs/reqwest"));

    // Tavily
    let tavily = TavilyBackend::with_endpoint_for_test("k".into(), format!("http://{addr}/tavily"));
    let tavily_out = web_search_with_backend(&tavily, &req).await.unwrap();
    assert!(tavily_out.contains("Tavily Hit") && tavily_out.contains("https://docs.rs/axum"));

    // Bing
    let bing = BingBackend::with_endpoint_for_test("k".into(), format!("http://{addr}/bing"));
    let bing_out = web_search_with_backend(&bing, &req).await.unwrap();
    assert!(bing_out.contains("Bing Hit") && bing_out.contains("https://docs.rs/serde"));

    // SearXNG
    let searxng = SearxngBackend::new(format!("http://{addr}/searxng")).unwrap();
    let searxng_out = web_search_with_backend(&searxng, &req).await.unwrap();
    assert!(searxng_out.contains("SearXNG Hit") && searxng_out.contains("https://docs.rs/clap"));

    server.abort();
}

#[test]
fn html_raw_text_script_and_style_with_less_than_and_quotes_preserve_body() {
    let html = r#"<html><head>
<style>.a::before { content: "x < y 'don't > break'"; }</style>
</head><body>
<script>for (let i = 0; i < 10; i++) { const s = "don't > break"; }</script>
<h1>Body</h1>
<p>Visible after script.</p>
<header><script>if (a < b) { let x = 'unclosed'; }</script></header>
<p>Also visible.</p>
</body></html>"#;
    let extracted = html_to_markdown(html, None);
    assert!(
        extracted.markdown.contains("# Body"),
        "{}",
        extracted.markdown
    );
    assert!(
        extracted.markdown.contains("Visible after script."),
        "{}",
        extracted.markdown
    );
    assert!(
        extracted.markdown.contains("Also visible."),
        "{}",
        extracted.markdown
    );
    assert!(!extracted.markdown.contains("don't > break"));
    assert!(!extracted.markdown.contains("for (let i"));
}

#[tokio::test]
async fn web_fetch_rejects_empty_mime_and_handles_multibyte_utf8_across_byte_64() {
    let dir = tempfile::tempdir().unwrap();
    // Place a 4-byte emoji right across byte offset 64 of a text/plain response.
    let utf8_body = format!("{}🦀 trailing text after byte 64", "a".repeat(62));
    assert_eq!(utf8_body.as_bytes()[62], 0xF0); // 4-byte char spans bytes 62..66
    let utf8_body_clone = utf8_body.clone();
    let (addr, server) = spawn_mock_http(move |req| {
        if req.starts_with("GET /empty-mime ") {
            http_response("200 OK", "; charset=utf-8", "", "raw payload")
        } else if req.starts_with("GET /utf8 ") {
            http_response("200 OK", "text/plain; charset=utf-8", "", &utf8_body_clone)
        } else {
            http_response("404 Not Found", "text/plain", "", "missing")
        }
    })
    .await;

    let empty_err = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/empty-mime"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap_err();
    assert!(
        empty_err.to_string().contains("binary/non-text"),
        "{empty_err:#}"
    );

    let utf8_out = web_fetch_with_policy(
        dir.path(),
        &WebFetchRequest {
            url: format!("http://{addr}/utf8"),
            max_bytes: None,
            focus: None,
        },
        SsrfPolicy::AllowLoopbackForTest,
    )
    .await
    .unwrap();
    assert!(
        utf8_out.contains("🦀 trailing text after byte 64"),
        "{utf8_out}"
    );
    server.abort();
}

#[tokio::test]
async fn web_search_bounds_oversized_titles_snippets_and_total_output() {
    use super::search::{
        MAX_RESULT_SNIPPET_BYTES, MAX_RESULT_TITLE_BYTES, MAX_SEARCH_OUTPUT_BYTES, SearchBackend,
        SearchResult,
    };
    use std::{future::Future, pin::Pin};

    struct HugeBackend;
    impl SearchBackend for HugeBackend {
        fn name(&self) -> &'static str {
            "huge-mock"
        }
        fn search<'a>(
            &'a self,
            _: &'a WebSearchRequest,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<SearchResult>>> + Send + 'a>> {
            Box::pin(async {
                Ok((0..20)
                    .map(|i| SearchResult {
                        title: format!("Title {i} {}", "é".repeat(400)),
                        url: format!("https://example.com/item/{i}"),
                        snippet: format!("Snippet {i} {}", "🦀".repeat(1000)),
                    })
                    .collect())
            })
        }
    }

    let out = web_search_with_backend(
        &HugeBackend,
        &WebSearchRequest {
            query: "huge".into(),
            max_results: Some(20),
            domains: None,
        },
    )
    .await
    .unwrap();

    assert!(
        out.len() <= MAX_SEARCH_OUTPUT_BYTES,
        "output len {} exceeded cap {MAX_SEARCH_OUTPUT_BYTES}",
        out.len()
    );
    // Individual lines must stay bounded well under raw unclipped sizes.
    for line in out.lines() {
        assert!(
            line.len() <= MAX_RESULT_SNIPPET_BYTES.max(MAX_RESULT_TITLE_BYTES) + 64,
            "line exceeded per-field bound: {} bytes",
            line.len()
        );
    }
}

/// Each of these once kept the parser busy forever, or for a time that grows
/// with the square of the page.
#[test]
fn hostile_or_broken_markup_is_converted_in_one_pass() {
    let shown = html_to_markdown("<p>5 < 6 is true</p> and a last <", None).markdown;
    assert!(shown.contains("5 < 6 is true"), "{shown}");
    assert!(shown.contains("and a last <"), "{shown}");

    let started = std::time::Instant::now();
    for page in [
        "<".repeat(1_000_000),
        "a < b ".repeat(200_000),
        "&".repeat(1_000_000),
        "<nav>".repeat(200_000),
        "<div ".repeat(200_000),
        "<!--".repeat(200_000),
    ] {
        html_to_markdown(&page, None);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        decode_entities("a &amp; b &nosuchentityatall; &#x41;"),
        "a & b &nosuchentityatall; A"
    );
}

#[test]
fn entities_become_the_characters_they_name() {
    for (entity, text) in [
        ("&amp;&lt;&gt;&quot;&apos;&nbsp;", "&<>\"' "),
        ("&mdash;&ndash;&hellip;&bull;&middot;", "—–…•·"),
        ("&lsquo;&rsquo;&ldquo;&rdquo;", "''\"\""),
        ("&copy;&reg;&trade;&laquo;&raquo;&rarr;&larr;", "©®™«»→←"),
        ("&#233;&#xe9;&#XE9;", "ééé"),
        // Not a character, or not an entity: left as it is.
        (
            "&#xD800; &#x; &#abc; &nosuch; & ; &;",
            "&#xD800; &#x; &#abc; &nosuch; & ; &;",
        ),
    ] {
        assert_eq!(decode_entities(entity), text);
    }
}

#[test]
fn an_attribute_is_found_however_it_is_written() {
    for (attributes, value) in [
        (r#" href="a b" "#, Some("a b")),
        (" HREF = 'x' ", Some("x")),
        (" class=c href=/y?a&amp;b", Some("/y?a&b")),
        (" / href=z", Some("z")),
        (r#" data-href="no" href="yes""#, Some("yes")),
        (r#" href="never closed"#, Some("never closed")),
        (" href", None),
        (" title=href ", None),
        ("", None),
    ] {
        assert_eq!(
            extract_attr(attributes, "href").as_deref(),
            value,
            "{attributes}"
        );
    }
}

#[test]
fn a_page_keeps_its_structure_as_markdown() {
    let base = Url::parse("https://docs.example/a/").unwrap();
    for (html, markdown) in [
        (
            "<h1>A</h1><h2>B</h2><h3>C</h3><h4>D</h4><h5>E</h5><h6>F</h6>",
            "# A\n\n## B\n\n### C\n\n#### D\n\n##### E\n\n###### F",
        ),
        ("<p>one<br>two</p><hr><p>three", "one\ntwo\n\n---\n\nthree"),
        ("<ul><li>a</li><li>b</li></ul>", "- a\n\n- b"),
        (
            "<table><tr><th>k</th><th>v</th></tr><tr><td>a</td><td>1</td></tr></table>",
            "k | v\n\na | 1",
        ),
        (
            "<p>x</p><blockquote>said</blockquote><p>y</p>",
            "x\n\n> said\n\ny",
        ),
        ("<p>run <code>ls</code> now</p>", "run `ls` now"),
        ("<pre><code>a  b\n c</code></pre>", "```\na  b\n c\n```"),
        (
            r##"<a href="b?c">in</a> <a href="#x">here</a> <a href="javascript:x()">no</a>"##,
            "[in](https://docs.example/a/b?c) here no",
        ),
        (
            r#"<a href="https://e.example/">https://e.example/</a> <a href="ftp://e.example">f</a>"#,
            "https://e.example/ f",
        ),
        (
            r#"<a href="x"><b>two</b><i>words</i>!</a>"#,
            "[two words!](https://docs.example/a/x)",
        ),
        ("a<!-- <p>gone</p> -->b<!-- never closed", "ab"),
        ("<nav><form>gone</form></nav><svg/>kept</unknown>", "kept"),
    ] {
        assert_eq!(
            html_to_markdown(html, Some(&base)).markdown,
            markdown,
            "{html}"
        );
    }
    let page = html_to_markdown("<title>A &amp; B</title><p>x", None);
    assert_eq!(page.title.as_deref(), Some("A & B"));
}

#[test]
fn a_focus_keeps_the_best_sections_that_fit_in_page_order() {
    let filler = "filler ".repeat(30);
    let page = format!(
        "# Intro\n{filler}\n# Setup\ntoken once {filler}\n# Token\ntoken token {filler}\n# End\n{filler}"
    );
    let both = extract_focused_sections(&page, "token", 600);
    assert!(
        both.starts_with("[Focused on `token` — showing 2 of 4 sections]"),
        "{both}"
    );
    assert!(both.find("# Setup").unwrap() < both.find("# Token").unwrap());
    let best = extract_focused_sections(&page, "token", 300);
    assert!(
        best.contains("showing 1 of 4") && best.contains("# Token"),
        "{best}"
    );
    let none = extract_focused_sections(&page, "absent", 100);
    assert!(
        none.starts_with("[Focus `absent` matched 0 sections"),
        "{none}"
    );
    assert_eq!(
        extract_focused_sections(&page, "- !", 100),
        page,
        "no words"
    );

    // Without headings, paragraphs are the sections.
    let plain = format!("{filler}\n\nthe token is here\n\n{filler}");
    let found = extract_focused_sections(&plain, "token", 60);
    assert!(
        found.ends_with("showing 1 of 3 sections]\n\nthe token is here"),
        "{found}"
    );
}
