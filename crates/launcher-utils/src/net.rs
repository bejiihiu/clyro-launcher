//! Host classification for SSRF checks.
//!
//! Download URLs and direct-URL probes are attacker-controlled, and both follow
//! redirect chains. A chain that starts on the public internet and then jumps
//! to loopback, link-local or a private range is the classic SSRF escalation,
//! so the download transport and the direct-http provider consult these helpers
//! before every hop.
//!
//! These functions never resolve DNS. A host name is classified only when it is
//! an IP literal or a `localhost` alias; blocking every name that resolves into
//! a private range needs a resolver, breaks normal CDNs and still loses to DNS
//! rebinding, so that part stays best effort on purpose. What they do catch is
//! the case that matters: a trusted public URL redirecting to `127.0.0.1`,
//! `169.254.169.254` or `10.0.0.5`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Drop a trailing `:port` without touching an IPv6 literal.
fn without_port(host: &str) -> &str {
    let host = host.trim();
    if host.starts_with('[') {
        return match host.find(']') {
            Some(index) => &host[..=index],
            None => host,
        };
    }
    // bare IPv6 (`fe80::1`) has several colons and no port
    if host.matches(':').count() > 1 {
        return host;
    }
    match host.rsplit_once(':') {
        Some((name, port))
            if !name.is_empty()
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            name
        }
        _ => host,
    }
}

/// Strip the brackets an IPv6 host carries in a URL.
fn bare_ip(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

fn is_localhost_name(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .to_ascii_lowercase()
            .strip_suffix(".localhost")
            .is_some()
}

fn v4_local(address: Ipv4Addr) -> bool {
    // 100.64.0.0/10 is carrier-grade NAT; it is not internet routable
    let [first, second, ..] = address.octets();
    let cgnat = first == 100 && (64..128).contains(&second);
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_unspecified()
        || address.is_broadcast()
        || cgnat
}

fn v6_local(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    // fc00::/7 unique local, fe80::/10 link local
    let unique_local = segments[0] & 0xfe00 == 0xfc00;
    let link_local = segments[0] & 0xffc0 == 0xfe80;
    address.is_loopback()
        || address.is_unspecified()
        || unique_local
        || link_local
        || address.to_ipv4_mapped().is_some_and(v4_local)
}

fn parsed(host: &str) -> Option<IpAddr> {
    bare_ip(without_port(host)).parse().ok()
}

/// Whether `host` is loopback: `localhost`, `*.localhost` or a loopback IP.
///
/// Accepts an optional port and bracketed IPv6.
pub fn is_loopback_host(host: &str) -> bool {
    let host = without_port(host);
    if is_localhost_name(host) {
        return true;
    }
    parsed(host).is_some_and(|address| address.is_loopback())
}

/// Whether `host` points inside the machine or the local network.
///
/// Covers loopback, RFC 1918, carrier-grade NAT, link-local (including the
/// `169.254.169.254` metadata address), unspecified/broadcast, IPv6 unique
/// local and IPv6 link-local.
pub fn is_local_or_private_host(host: &str) -> bool {
    let host = without_port(host);
    if is_localhost_name(host) {
        return true;
    }
    match parsed(host) {
        Some(IpAddr::V4(address)) => v4_local(address),
        Some(IpAddr::V6(address)) => v6_local(address),
        None => false,
    }
}

/// Whether `host` is an IPv4 or IPv6 link-local address.
///
/// Link-local space is where cloud metadata services live
/// (`169.254.169.254`), so a redirect into it is never a legitimate artifact
/// hop even when the chain started on loopback.
pub fn is_link_local_host(host: &str) -> bool {
    let host = without_port(host);
    match parsed(host) {
        Some(IpAddr::V4(address)) => address.is_link_local(),
        Some(IpAddr::V6(address)) => address.segments()[0] & 0xffc0 == 0xfe80,
        None => false,
    }
}

/// Whether a redirect chain that has already visited `previous_hosts` is about
/// to enter a local/private address from outside.
///
/// A chain that started on loopback (the local test/repository servers) may
/// keep hopping around loopback; a chain that started anywhere else may not
/// suddenly reach the machine or the LAN.
pub fn redirect_enters_local<'a, I>(previous_hosts: I, next_host: &str) -> bool
where
    I: IntoIterator<Item = &'a str>,
{
    if !is_local_or_private_host(next_host) {
        return false;
    }
    !previous_hosts.into_iter().any(is_local_or_private_host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_aliases_and_addresses() {
        for host in [
            "localhost",
            "LOCALHOST",
            "localhost:8080",
            "app.localhost",
            "localhost.",
            "127.0.0.1",
            "127.1.2.3:9000",
            "[::1]",
            "[::1]:25565",
        ] {
            assert!(is_loopback_host(host), "expected `{host}` to be loopback");
        }
        for host in ["8.8.8.8", "example.com", "notlocalhost", "0.0.0.0"] {
            assert!(
                !is_loopback_host(host),
                "expected `{host}` not to be loopback"
            );
        }
    }

    #[test]
    fn private_and_link_local_ranges() {
        for host in [
            "10.0.0.5",
            "172.16.5.4:80",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "fe80::1",
            "[fe80::1]:443",
            "fd00::1",
            "[::ffff:127.0.0.1]",
            "metadata.google.internal.localhost",
        ] {
            assert!(
                is_local_or_private_host(host),
                "expected `{host}` to be local"
            );
        }
        for host in [
            "8.8.8.8",
            "203.0.113.10",
            "example.com",
            "cdn.example.net:443",
            "[2001:db8::1]",
        ] {
            assert!(
                !is_local_or_private_host(host),
                "expected `{host}` to be public"
            );
        }
    }

    #[test]
    fn redirect_blocks_a_jump_from_public_into_local() {
        assert!(redirect_enters_local(["cdn.example.net"], "127.0.0.1"));
        assert!(redirect_enters_local(
            ["cdn.example.net", "mirror.example.net"],
            "169.254.169.254"
        ));
        assert!(redirect_enters_local(["cdn.example.net"], "10.0.0.5"));

        // a loopback chain may keep using loopback (local test servers)
        assert!(!redirect_enters_local(["127.0.0.1"], "127.0.0.1"));
        assert!(!redirect_enters_local(["localhost:8080"], "[::1]"));

        // public to public is fine
        assert!(!redirect_enters_local(
            ["cdn.example.net"],
            "mirror.example.net"
        ));
    }

    #[test]
    fn link_local_is_never_a_redirect_target() {
        for host in [
            "169.254.169.254",
            "169.254.0.1:80",
            "[fe80::1]",
            "fe80::abcd",
        ] {
            assert!(is_link_local_host(host), "expected `{host}` link-local");
        }
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "8.8.8.8",
            "example.com",
            "[fd00::1]",
        ] {
            assert!(
                !is_link_local_host(host),
                "expected `{host}` not link-local"
            );
        }
    }
}
