//! The door's checks: the daemon socket acts as the user on every sandbox,
//! so only a browser whose device cookie the daemon verifies gets past the
//! door. A `Host` naming the address the connection arrived on (loopback
//! names on `127.0.0.1`, the LAN address itself on the LAN listener) stops
//! DNS rebinding (a rebound name is neither); an exact `Origin` on writes
//! stops other sites (`SameSite` doesn't: every localhost port is one site).
//!
//! The rules are by listener, never by a header. On TCP the client is the
//! peer, the `Origin` `http://<Host>` and cookies aren't `Secure`. On the
//! Tailscale sidecar's unix listener every request came through the node:
//! its `Host` must be the node's DNS name ([`node_host`]), its `Origin`
//! `https://<that name>` ([`node_origin`]), its cookies `Secure`. No
//! forwarded header is read anywhere.

use std::net::{IpAddr, SocketAddr};

pub const COOKIE: &str = "devsandbox_web";
pub const PAIR_COOKIE: &str = "devsandbox_pair";

const DEVICE_MAX_AGE: u64 = 400 * 24 * 60 * 60;
const PAIR_MAX_AGE: u64 = 5 * 60;
const PAIR_PATH: &str = "/api/pair";

const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

fn host_name(host: &str) -> String {
    let name = if host.starts_with('[') {
        host.find(']').map_or("", |end| &host[..=end])
    } else {
        host.split(':').next().unwrap_or("")
    };
    name.to_ascii_lowercase()
}

pub fn host_allowed(host: Option<&str>, local: IpAddr) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else { return false };
    let name = host_name(host);
    match local.to_canonical() {
        local if local.is_loopback() => LOOPBACK_HOSTS.contains(&name.as_str()),
        IpAddr::V4(v4) => name == v4.to_string(),
        IpAddr::V6(v6) => name == format!("[{v6}]"),
    }
}

pub fn node_host(host: Option<&str>, node: Option<&str>) -> bool {
    let (Some(host), Some(node)) = (host, node.filter(|n| !n.is_empty())) else { return false };
    host.strip_suffix(":443").unwrap_or(host).eq_ignore_ascii_case(node)
}

pub fn node_origin(origin: Option<&str>, node: Option<&str>) -> bool {
    matches!((origin, node), (Some(origin), Some(node)) if !node.is_empty() && origin.strip_prefix("https://") == Some(node))
}

pub fn client_address(peer: SocketAddr) -> String {
    peer.ip().to_canonical().to_string()
}

pub fn same_origin(origin: Option<&str>, host: Option<&str>) -> bool {
    matches!((origin, host), (Some(origin), Some(host)) if origin.strip_prefix("http://") == Some(host))
}

pub fn cookie<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key.trim() == name).then(|| value.trim())
    })
}

fn secure(on_node: bool) -> &'static str {
    if on_node { "; Secure" } else { "" }
}

pub fn device_cookie(token: &str, on_node: bool) -> String {
    format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={DEVICE_MAX_AGE}{}", secure(on_node))
}

pub fn pair_cookie(id: &str, secret: &str, on_node: bool) -> String {
    format!("{PAIR_COOKIE}={id}.{secret}; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age={PAIR_MAX_AGE}{}", secure(on_node))
}

pub fn clear_pair_cookie(on_node: bool) -> String {
    format!("{PAIR_COOKIE}=; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age=0{}", secure(on_node))
}

pub fn parse_pair_cookie(value: Option<&str>) -> Option<(&str, &str)> {
    let (id, secret) = value?.split_once('.')?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOPBACK: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    fn lan() -> IpAddr {
        "192.168.0.237".parse().unwrap()
    }

    #[test]
    fn on_127_0_0_1_loopback_names_pass_on_any_port_and_nothing_else() {
        for host in ["127.0.0.1:7690", "127.0.0.1", "localhost:5173", "LOCALHOST", "[::1]:7690"] {
            assert!(host_allowed(Some(host), LOOPBACK), "{host}");
        }
        for host in ["192.168.0.237:7690", "192.168.1.2", "mac.tail1.ts.net", "devsandbox-mac.tail1.ts.net:443", "100.64.0.1:7690"] {
            assert!(!host_allowed(Some(host), LOOPBACK), "{host}");
        }
        assert!(host_allowed(Some("localhost"), "::ffff:127.0.0.1".parse().unwrap()), "a mapped loopback is loopback");
    }

    #[test]
    fn on_the_lan_address_only_that_address_passes_on_any_port() {
        for host in ["192.168.0.237:7690", "192.168.0.237", "192.168.0.237:1"] {
            assert!(host_allowed(Some(host), lan()), "{host}");
        }
        for host in ["127.0.0.1:7690", "localhost", "[::1]:7690", "192.168.0.238:7690", "mac.tail1.ts.net", "100.64.0.1:7690"] {
            assert!(!host_allowed(Some(host), lan()), "{host}");
        }
        let v6: IpAddr = "fe80::1".parse().unwrap();
        assert!(host_allowed(Some("[FE80::1]:7690"), v6));
        assert!(!host_allowed(Some("fe80::1"), v6));
    }

    #[test]
    fn host_allowed_refuses_every_other_name_so_a_rebound_dns_name_gets_nothing() {
        for local in [LOOPBACK, lan()] {
            for host in [None, Some(""), Some("evil.example:7690"), Some("127.0.0.1.evil.example"), Some("192.168.0.237.evil.example"), Some("0.0.0.0:7690"), Some("[::2]:1"), Some("[::1")] {
                assert!(!host_allowed(host, local), "{local} {host:?}");
            }
        }
    }

    #[test]
    fn same_origin_wants_the_exact_origin_of_the_host_the_request_came_to() {
        assert!(same_origin(Some("http://127.0.0.1:7690"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://localhost:5173"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://127.0.0.1:7691"), Some("127.0.0.1:7690")));
        assert!(!same_origin(None, Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://"), None));
    }

    #[test]
    fn on_tcp_the_origin_is_http_whatever_the_host() {
        assert!(!same_origin(Some("https://127.0.0.1:7690"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("https://mac.tail1.ts.net:7690"), Some("mac.tail1.ts.net:7690")));
        assert!(same_origin(Some("http://192.168.0.237:7690"), Some("192.168.0.237:7690")));
    }

    const NODE: &str = "devsandbox-mac.tail1.ts.net";

    #[test]
    fn on_the_node_the_host_is_its_dns_name_on_443_or_no_port_in_any_case() {
        for host in [NODE, "devsandbox-mac.tail1.ts.net:443", "DevSandbox-Mac.TAIL1.ts.net"] {
            assert!(node_host(Some(host), Some(NODE)), "{host}");
        }
        for host in ["devsandbox-mac.tail1.ts.net:7690", "127.0.0.1", "localhost", "mac.tail1.ts.net", "devsandbox-mac.tail1.ts.net.", ""] {
            assert!(!node_host(Some(host), Some(NODE)), "{host}");
        }
        assert!(!node_host(None, Some(NODE)));
        assert!(!node_host(Some(NODE), None), "not ready: no name is the node's");
        assert!(!node_host(Some(""), Some("")));
    }

    #[test]
    fn on_the_node_the_origin_is_exactly_https_and_its_dns_name() {
        assert!(node_origin(Some("https://devsandbox-mac.tail1.ts.net"), Some(NODE)));
        for origin in ["http://devsandbox-mac.tail1.ts.net", "https://devsandbox-mac.tail1.ts.net:443", "https://evil.example", "https://", "null"] {
            assert!(!node_origin(Some(origin), Some(NODE)), "{origin}");
        }
        assert!(!node_origin(None, Some(NODE)));
        assert!(!node_origin(Some("https://devsandbox-mac.tail1.ts.net"), None));
        assert!(!node_origin(Some("https://"), Some("")));
    }

    #[test]
    fn cookie_finds_one_among_several() {
        assert_eq!(cookie(Some("a=1; devsandbox_web=tok; b=2"), COOKIE), Some("tok"));
        assert_eq!(cookie(Some("a=1"), COOKIE), None);
        assert_eq!(cookie(None, COOKIE), None);
    }

    #[test]
    fn the_device_cookie_lasts_as_long_as_browsers_allow_and_the_pair_cookie_5_minutes_on_api_pair() {
        assert_eq!(device_cookie("tok", false), "devsandbox_web=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000");
        assert_eq!(pair_cookie("P-1", "sec", false), "devsandbox_pair=P-1.sec; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300");
        assert_eq!(clear_pair_cookie(false), "devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0");
    }

    #[test]
    fn cookies_are_secure_on_the_node_only() {
        assert_eq!(device_cookie("tok", true), "devsandbox_web=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000; Secure");
        assert_eq!(pair_cookie("P-1", "sec", true), "devsandbox_pair=P-1.sec; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300; Secure");
        assert_eq!(clear_pair_cookie(true), "devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0; Secure");
        for cookie in [device_cookie("tok", false), pair_cookie("P-1", "sec", false), clear_pair_cookie(false)] {
            assert!(!cookie.contains("Secure"), "{cookie}");
        }
    }

    #[test]
    fn the_pair_cookie_splits_at_its_first_dot_and_a_missing_part_is_refused() {
        assert_eq!(parse_pair_cookie(Some("P-1.a.b")), Some(("P-1", "a.b")));
        for bad in [None, Some(""), Some("P-1"), Some(".sec"), Some("P-1.")] {
            assert_eq!(parse_pair_cookie(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_client_address_is_the_peer_ip_with_a_mapped_ipv4_unwrapped() {
        assert_eq!(client_address("127.0.0.1:5000".parse().unwrap()), "127.0.0.1");
        assert_eq!(client_address("[::ffff:192.168.1.23]:5000".parse().unwrap()), "192.168.1.23");
        assert_eq!(client_address("[::1]:5000".parse().unwrap()), "::1");
    }
}
