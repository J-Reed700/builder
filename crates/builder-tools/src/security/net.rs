//! Unified anti-SSRF IP address classification shared by web tools (`web::ssrf`)
//! and the OS sandbox egress proxy (`security::sandbox::egress`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns `true` if `ip` belongs to a loopback, private, link-local,
/// metadata, multicast, broadcast, CGNAT, documentation, tunneling, or
/// otherwise non-globally-routable address range.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

/// Returns `true` if `ip` is a non-globally-routable IPv4 address.
pub fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 0.0.0.0/8 ("this network")
        || a == 0
        // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space & cloud metadata 100.100.100.200)
        || (a == 100 && (b & 0b1100_0000) == 64)
        // 192.0.0.0/24 (IETF protocol assignments)
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15 (benchmarking)
        || (a == 198 && (b & 0b1111_1110) == 18)
        // 240.0.0.0/4 (reserved for future use)
        || a >= 240
}

/// Returns `true` if `ip` is a non-globally-routable IPv6 address (including
/// IPv4-mapped, IPv4-translated `::ffff:0:0/96`, IPv4-compatible, NAT64
/// `64:ff9b::/96` and `64:ff9b:1::/48`, 6to4 `2002::/16`, and Teredo `2001::/32`).
pub fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let seg = ip.segments();
    // Unique Local Addresses: fc00::/7
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-Local Addresses: fe80::/10
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Deprecated Site-Local: fec0::/10
    if (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // Documentation: 2001:db8::/32
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return true;
    }
    // Discard-only: 100::/64
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return true;
    }
    // RFC 2765 IPv4-translated: ::ffff:0:0/96
    if seg[0..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0 {
        return true;
    }
    // IPv4-compatible (deprecated ::a.b.c.d)
    if seg[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(v4);
    }
    // Well-known NAT64 prefix: 64:ff9b::/96 -> inspect embedded IPv4
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let v4 = Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
        return is_blocked_ipv4(v4);
    }
    // Local-use NAT64 prefix: 64:ff9b:1::/48
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 {
        return true;
    }
    // 6to4 prefix: 2002::/16 (can tunnel arbitrary private IPv4)
    if seg[0] == 0x2002 {
        return true;
    }
    // Teredo tunneling: 2001:0000::/32 (can tunnel private IPv4)
    seg[0] == 0x2001 && seg[1] == 0x0000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_union_of_ipv4_and_ipv6_non_public_ranges() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "100.100.100.200",
            "169.254.169.254",
            "192.0.2.1",
            "198.18.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "2001:db8::1",
            "100::1",
            "::ffff:127.0.0.1",
            "::ffff:0:10.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "2002:0a00:0001::1",
            "2002:c000:0204::1",
            "2001::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_blocked_ip(ip), "{blocked} must be blocked");
        }
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_blocked_ip(ip), "{allowed} must be allowed");
        }
    }
}
