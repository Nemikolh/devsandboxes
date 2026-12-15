//! The door's checks, as the Node server's (`web/server/security.ts`): the
//! daemon socket acts as the user on every sandbox, so only a browser whose
//! device cookie the daemon verifies gets past the door. A `Host` that is a
//! loopback name or one of this machine's own addresses stops DNS rebinding
//! (a rebound name is neither); an exact `Origin` on writes stops other
//! sites (`SameSite` doesn't: every localhost port is one site).

use std::collections::HashSet;
use std::net::SocketAddr;

pub const COOKIE: &str = "devsandbox_web";
pub const PAIR_COOKIE: &str = "devsandbox_pair";

const DEVICE_MAX_AGE: u64 = 400 * 24 * 60 * 60;
const PAIR_MAX_AGE: u64 = 5 * 60;
const PAIR_PATH: &str = "/api/pair";

const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

pub fn host_allowed(host: Option<&str>, own: &HashSet<String>) -> bool {
    let Some(host) = host.filter(|h| !h.is_empty()) else { return false };
    let name = if host.starts_with('[') {
        host.find(']').map_or("", |end| &host[..=end])
    } else {
        host.split(':').next().unwrap_or("")
    };
    let name = name.to_ascii_lowercase();
    LOOPBACK_HOSTS.contains(&name.as_str()) || own.contains(&name)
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

pub fn device_cookie(token: &str) -> String {
    format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={DEVICE_MAX_AGE}")
}

pub fn pair_cookie(id: &str, secret: &str) -> String {
    format!("{PAIR_COOKIE}={id}.{secret}; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age={PAIR_MAX_AGE}")
}

pub fn clear_pair_cookie() -> String {
    format!("{PAIR_COOKIE}=; HttpOnly; SameSite=Strict; Path={PAIR_PATH}; Max-Age=0")
}

pub fn parse_pair_cookie(value: Option<&str>) -> Option<(&str, &str)> {
    let (id, secret) = value?.split_once('.')?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_allowed_admits_loopback_names_and_this_machines_own_addresses_on_any_port() {
        let own: HashSet<String> = ["192.168.0.237".to_string(), "[fe80::1]".to_string()].into();
        for host in ["127.0.0.1:7690", "localhost:5173", "LOCALHOST", "[::1]:7690", "192.168.0.237:7690", "[FE80::1]:7690"] {
            assert!(host_allowed(Some(host), &own), "{host}");
        }
    }

    #[test]
    fn host_allowed_refuses_every_other_name_so_a_rebound_dns_name_gets_nothing() {
        let own: HashSet<String> = ["192.168.0.237".to_string(), "[fe80::1]".to_string()].into();
        for host in [None, Some(""), Some("evil.example:7690"), Some("127.0.0.1.evil.example"), Some("0.0.0.0:7690"), Some("[::2]:1"), Some("192.168.0.238"), Some("[::1")] {
            assert!(!host_allowed(host, &own), "{host:?}");
        }
    }

    #[test]
    fn same_origin_wants_the_exact_origin_of_the_host_the_request_came_to() {
        assert!(same_origin(Some("http://127.0.0.1:7690"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://localhost:5173"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://127.0.0.1:7691"), Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("https://127.0.0.1:7690"), Some("127.0.0.1:7690")));
        assert!(!same_origin(None, Some("127.0.0.1:7690")));
        assert!(!same_origin(Some("http://"), None));
    }

    #[test]
    fn cookie_finds_one_among_several() {
        assert_eq!(cookie(Some("a=1; devsandbox_web=tok; b=2"), COOKIE), Some("tok"));
        assert_eq!(cookie(Some("a=1"), COOKIE), None);
        assert_eq!(cookie(None, COOKIE), None);
    }

    #[test]
    fn the_device_cookie_lasts_as_long_as_browsers_allow_and_the_pair_cookie_5_minutes_on_api_pair() {
        assert_eq!(device_cookie("tok"), "devsandbox_web=tok; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000");
        assert_eq!(pair_cookie("P-1", "sec"), "devsandbox_pair=P-1.sec; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300");
        assert_eq!(clear_pair_cookie(), "devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0");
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
