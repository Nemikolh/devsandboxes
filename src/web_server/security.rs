//! The door's checks: the daemon socket acts as the user on every sandbox,
//! so only a browser whose device cookie the daemon verifies gets past the
//! door. A `Host` that is a loopback name or one of this machine's own
//! addresses stops DNS rebinding (a rebound name is neither); an exact
//! `Origin` on writes stops other sites (`SameSite` doesn't: every
//! localhost port is one site).
//!
//! Behind `tailscale serve`, a request whose `Host` is the tailnet name
//! came through serve ([`through_serve`]): the name is admitted, its
//! `Origin` is `https://`, its cookies `Secure`, and its client is the
//! `X-Forwarded-For` serve sets when its peer is loopback. The scheme
//! follows the host: no `X-Forwarded-Proto` nor `Tailscale-User-*` header
//! is read.
//!
//! On the Tailscale sidecar's unix listener every request came through the
//! node: its `Host` must be the node's DNS name ([`node_host`]), its
//! `Origin` `https://<that name>` ([`node_origin`]), its cookies `Secure`;
//! no forwarded header is read there at all.

use std::collections::HashSet;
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

pub fn through_serve(host: Option<&str>, tailnet: Option<&str>) -> bool {
    matches!((host, tailnet), (Some(host), Some(tailnet)) if !tailnet.is_empty() && host_name(host) == tailnet.to_ascii_lowercase())
}

pub fn host_allowed(host: Option<&str>, own: &HashSet<String>, tailnet: Option<&str>) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else { return false };
    let name = host_name(host);
    LOOPBACK_HOSTS.contains(&name.as_str()) || own.contains(&name) || through_serve(Some(host), tailnet)
}

pub fn node_host(host: Option<&str>, node: Option<&str>) -> bool {
    let (Some(host), Some(node)) = (host, node.filter(|n| !n.is_empty())) else { return false };
    host.strip_suffix(":443").unwrap_or(host).eq_ignore_ascii_case(node)
}

pub fn node_origin(origin: Option<&str>, node: Option<&str>) -> bool {
    matches!((origin, node), (Some(origin), Some(node)) if !node.is_empty() && origin.strip_prefix("https://") == Some(node))
}

pub fn client_address(peer: SocketAddr, forwarded_for: Option<&str>, through_serve: bool) -> String {
    let forwarded = forwarded_for.and_then(|f| f.trim().parse::<IpAddr>().ok());
    let ip = match forwarded {
        Some(forwarded) if through_serve && peer.ip().to_canonical().is_loopback() => forwarded,
        _ => peer.ip(),
    };
    ip.to_canonical().to_string()
}

pub fn same_origin(origin: Option<&str>, host: Option<&str>, through_serve: bool) -> bool {
    let scheme = if through_serve { "https://" } else { "http://" };
    matches!((origin, host), (Some(origin), Some(host)) if origin.strip_prefix(scheme) == Some(host))
}

pub fn cookie<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key.trim() == name).then(|| value.trim())
    })
}

fn secure(through_serve: bool) -> &'static str {
    if through_serve { "; Secure" } else { "" }
}

pub fn device_cookie(token: &str, through_serve: bool) -> String {
    format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={DEVICE_MAX_AGE}{}", secure(through_serve))
}

pub fn pair_cookie(id: &str, secret: &str, through_serve: bool) -> String {
    format!("{PAIR_COOKIE}={id}.{secret}; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age={PAIR_MAX_AGE}{}", secure(through_serve))
}

pub fn clear_pair_cookie(through_serve: bool) -> String {
    format!("{PAIR_COOKIE}=; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age=0{}", secure(through_serve))
}

pub fn parse_pair_cookie(value: Option<&str>) -> Option<(&str, &str)> {
    let (id, secret) = value?.split_once('.')?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAILNET: &str = "mac.tail1.ts.net";

    #[test]
    fn host_allowed_admits_loopback_names_and_this_machines_own_addresses_on_any_port() {
        let own: HashSet<String> = ["192.168.0.237".to_string(), "[fe80::1]".to_string()].into();
        for host in ["127.0.0.1:7690", "localhost:5173", "LOCALHOST", "[::1]:7690", "192.168.0.237:7690", "[FE80::1]:7690"] {
            assert!(host_allowed(Some(host), &own, None), "{host}");
        }
    }

    #[test]
    fn host_allowed_admits_the_tailnet_name_on_any_port_and_only_it() {
        let own = HashSet::new();
        for host in ["mac.tail1.ts.net:7690", "MAC.Tail1.TS.net", "mac.tail1.ts.net:443"] {
            assert!(host_allowed(Some(host), &own, Some(TAILNET)), "{host}");
        }
        for host in ["mac.tail1.ts.net.evil.example", "other.tail1.ts.net:7690", "tail1.ts.net"] {
            assert!(!host_allowed(Some(host), &own, Some(TAILNET)), "{host}");
        }
        assert!(!host_allowed(Some("mac.tail1.ts.net:7690"), &own, None), "no tailnet name, no tailnet host");
    }

    #[test]
    fn a_request_came_through_serve_when_its_host_is_the_tailnet_name_whatever_its_case_and_port() {
        for host in ["mac.tail1.ts.net", "mac.tail1.ts.net:7690", "Mac.TAIL1.ts.net:7690"] {
            assert!(through_serve(Some(host), Some(TAILNET)), "{host}");
        }
        for (host, tailnet) in [(Some("127.0.0.1:7690"), Some(TAILNET)), (Some("mac.tail1.ts.net:7690"), None), (None, Some(TAILNET)), (Some(""), Some(""))] {
            assert!(!through_serve(host, tailnet), "{host:?} {tailnet:?}");
        }
    }

    #[test]
    fn host_allowed_refuses_every_other_name_so_a_rebound_dns_name_gets_nothing() {
        let own: HashSet<String> = ["192.168.0.237".to_string(), "[fe80::1]".to_string()].into();
        for host in [None, Some(""), Some("evil.example:7690"), Some("127.0.0.1.evil.example"), Some("0.0.0.0:7690"), Some("[::2]:1"), Some("192.168.0.238"), Some("[::1")] {
            assert!(!host_allowed(host, &own, Some(TAILNET)), "{host:?}");
        }
    }

    #[test]
    fn same_origin_wants_the_exact_origin_of_the_host_the_request_came_to() {
        assert!(same_origin(Some("http://127.0.0.1:7690"), Some("127.0.0.1:7690"), false));
        assert!(!same_origin(Some("http://localhost:5173"), Some("127.0.0.1:7690"), false));
        assert!(!same_origin(Some("http://127.0.0.1:7691"), Some("127.0.0.1:7690"), false));
        assert!(!same_origin(Some("https://127.0.0.1:7690"), Some("127.0.0.1:7690"), false));
        assert!(!same_origin(None, Some("127.0.0.1:7690"), false));
        assert!(!same_origin(Some("http://"), None, false));
    }

    #[test]
    fn same_origin_wants_https_through_serve_and_http_everywhere_else() {
        let host = "mac.tail1.ts.net:7690";
        assert!(same_origin(Some("https://mac.tail1.ts.net:7690"), Some(host), through_serve(Some(host), Some(TAILNET))));
        assert!(!same_origin(Some("http://mac.tail1.ts.net:7690"), Some(host), through_serve(Some(host), Some(TAILNET))));
        let lan = "192.168.0.237:7690";
        assert!(!same_origin(Some("https://192.168.0.237:7690"), Some(lan), through_serve(Some(lan), Some(TAILNET))));
        assert!(same_origin(Some("http://192.168.0.237:7690"), Some(lan), through_serve(Some(lan), Some(TAILNET))));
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
    fn cookies_are_secure_through_serve_only() {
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
        assert_eq!(client_address("127.0.0.1:5000".parse().unwrap(), None, false), "127.0.0.1");
        assert_eq!(client_address("[::ffff:192.168.1.23]:5000".parse().unwrap(), None, false), "192.168.1.23");
        assert_eq!(client_address("[::1]:5000".parse().unwrap(), None, false), "::1");
    }

    #[test]
    fn through_serve_from_loopback_the_client_is_the_forwarded_address() {
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(client_address(loopback, Some("100.101.102.103"), true), "100.101.102.103");
        assert_eq!(client_address(loopback, Some(" fd7a:115c:a1e0::1 "), true), "fd7a:115c:a1e0::1");
        assert_eq!(client_address(loopback, Some("::ffff:100.64.0.1"), true), "100.64.0.1");
        assert_eq!(client_address("[::1]:5000".parse().unwrap(), Some("100.64.0.1"), true), "100.64.0.1");
        for unusable in [None, Some(""), Some("100.64.0.1, 10.0.0.1"), Some("phone"), Some("100.64.0.1:443")] {
            assert_eq!(client_address(loopback, unusable, true), "127.0.0.1", "{unusable:?}");
        }
    }

    #[test]
    fn a_forwarded_address_counts_only_through_serve_from_a_loopback_peer() {
        let lan: SocketAddr = "192.168.1.23:5000".parse().unwrap();
        assert_eq!(client_address(lan, Some("100.64.0.1"), true), "192.168.1.23", "a non-loopback peer's header is its own");
        assert_eq!(client_address("127.0.0.1:5000".parse().unwrap(), Some("100.64.0.1"), false), "127.0.0.1", "not through serve");
    }
}
