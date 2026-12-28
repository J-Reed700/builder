//! Built-in SSRF-hardened `web_fetch` and pluggable `web_search` tools.

pub mod fetch;
pub mod html;
pub mod search;
pub mod ssrf;

#[cfg(test)]
mod tests;

pub use fetch::{
    DEFAULT_MAX_FETCH_BYTES, MAX_FETCH_BYTES, MIN_FETCH_BYTES, WebFetchRequest, web_fetch,
};
pub use html::{ExtractedHtml, decode_entities, extract_focused_sections, html_to_markdown};
pub use search::{
    BingBackend, BraveBackend, DEFAULT_MAX_RESULTS, DuckDuckGoBackend, MAX_DOMAINS,
    MAX_QUERY_BYTES, MAX_RESULT_SNIPPET_BYTES, MAX_RESULT_TITLE_BYTES, MAX_SEARCH_OUTPUT_BYTES,
    MAX_SEARCH_RESULTS, SearchBackend, SearchResult, SearxngBackend, TavilyBackend,
    WebSearchRequest, default_search_backend, web_search, web_search_with_backend,
};
pub use ssrf::{
    MAX_REDIRECTS, MAX_URL_BYTES, is_blocked_hostname, is_blocked_ip, is_blocked_ipv4,
    is_blocked_ipv6, parse_and_validate_url,
};
