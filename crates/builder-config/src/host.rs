//! The one answer to "is this endpoint on this machine or its own network?".
use std::net::{Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

/// Whether `base_url` points at a loopback, private-network, link-local or
/// local-name host (`localhost`, `*.local`, `*.internal`). A URL that does not
/// parse or has no host is not known to be local.
pub fn is_local_url(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    match url.host() {
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost"
                || [".localhost", ".local", ".internal"]
                    .iter()
                    .any(|suffix| domain.ends_with(suffix))
        }
        Some(Host::Ipv4(ip)) => is_local_v4(ip),
        Some(Host::Ipv6(ip)) => is_local_v6(ip),
        None => false,
    }
}

fn is_local_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

fn is_local_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_local_v4(mapped);
    }
    let first = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || (first & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (first & 0xffc0) == 0xfe80 // fe80::/10 link local
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_private_and_local_names_are_local() {
        for url in [
            "http://localhost:11434/v1",
            "http://LOCALHOST./v1",
            "http://box.localhost/v1",
            "http://127.0.0.1:8080/v1",
            "http://0.0.0.0:8080",
            "http://[::1]:8080/v1",
            "http://[::]:8080/v1",
            "http://[fd12:3456::1]/v1",
            "http://[fe80::1]/v1",
            "http://[::ffff:10.0.0.1]/v1",
            "http://10.0.0.42:8000/v1",
            "http://192.168.1.50/v1",
            "http://172.16.0.10/v1",
            "http://169.254.1.1/v1",
            "http://llm-box.local:8080/v1",
            "http://gpu.internal/v1",
        ] {
            assert!(is_local_url(url), "{url}");
        }
    }

    #[test]
    fn public_hosts_and_unparseable_urls_are_not_local() {
        for url in [
            "https://api.openai.com/v1",
            "http://8.8.8.8/v1",
            "http://[2001:db8::1]/v1",
            "http://172.32.0.1/v1",
            "https://notlocal.example.com",
            "https://evil.com/.local",
            "not a url",
            "",
        ] {
            assert!(!is_local_url(url), "{url}");
        }
    }
}
