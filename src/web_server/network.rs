//! This machine's addresses, as the Node server's `web/server/network.ts`:
//! the `Host` values the door accepts besides loopback names
//! ([`own_addresses`], read again at most every [`HOSTS_TTL`] by
//! [`Hosts`]), and the one the pairing QR points a phone at
//! ([`lan_address`]). Read with `getifaddrs`.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const HOSTS_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub address: IpAddr,
    pub internal: bool,
}

pub fn interfaces() -> Vec<Interface> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut at = head;
        while !at.is_null() {
            let ifa = &*at;
            at = ifa.ifa_next;
            if ifa.ifa_addr.is_null() {
                continue;
            }
            let internal = ifa.ifa_flags & libc::IFF_LOOPBACK as libc::c_uint != 0;
            let address = match (*ifa.ifa_addr).sa_family as libc::c_int {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
                }
                _ => continue,
            };
            out.push(Interface { address, internal });
        }
        libc::freeifaddrs(head);
    }
    out
}

pub fn own_addresses(interfaces: &[Interface]) -> HashSet<String> {
    interfaces
        .iter()
        .map(|i| match i.address {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        })
        .collect()
}

pub fn lan_address(interfaces: &[Interface]) -> Option<Ipv4Addr> {
    let v4: Vec<Ipv4Addr> = interfaces
        .iter()
        .filter(|i| !i.internal)
        .filter_map(|i| match i.address {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
        .collect();
    v4.iter().find(|a| a.is_private()).or(v4.first()).copied()
}

pub struct Hosts {
    seen: Mutex<Option<(Instant, Arc<HashSet<String>>)>>,
    read: Box<dyn Fn() -> Vec<Interface> + Send + Sync>,
}

impl Hosts {
    pub fn new(read: impl Fn() -> Vec<Interface> + Send + Sync + 'static) -> Hosts {
        Hosts { seen: Mutex::new(None), read: Box::new(read) }
    }

    pub fn get(&self) -> Arc<HashSet<String>> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        match &*seen {
            Some((at, set)) if at.elapsed() <= HOSTS_TTL => set.clone(),
            _ => {
                let set = Arc::new(own_addresses(&(self.read)()));
                *seen = Some((Instant::now(), set.clone()));
                set
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn iface(address: &str, internal: bool) -> Interface {
        Interface { address: address.parse().unwrap(), internal }
    }

    #[test]
    fn own_addresses_bracket_ipv6_as_a_host_header_does() {
        let own = own_addresses(&[iface("127.0.0.1", true), iface("192.168.0.237", false), iface("fe80::1", false)]);
        assert_eq!(own, ["127.0.0.1", "192.168.0.237", "[fe80::1]"].map(String::from).into());
    }

    #[test]
    fn the_lan_address_is_the_first_private_ipv4_of_a_non_internal_interface_else_the_first_ipv4() {
        let ifaces = [iface("127.0.0.1", true), iface("fe80::1", false), iface("100.64.0.3", false), iface("10.0.0.2", false), iface("192.168.1.4", false)];
        assert_eq!(lan_address(&ifaces), Some("10.0.0.2".parse().unwrap()));
        assert_eq!(lan_address(&ifaces[..3]), Some("100.64.0.3".parse().unwrap()));
        assert_eq!(lan_address(&ifaces[..2]), None);
        for private in ["172.16.0.1", "172.31.255.1", "192.168.0.1"] {
            assert_eq!(lan_address(&[iface("8.8.8.8", false), iface(private, false)]), Some(private.parse().unwrap()));
        }
        assert_eq!(lan_address(&[iface("172.32.0.1", false), iface("172.15.0.1", false)]), Some("172.32.0.1".parse().unwrap()));
    }

    #[test]
    fn hosts_are_read_again_only_after_their_ttl() {
        let reads = Arc::new(AtomicUsize::new(0));
        let r = reads.clone();
        let hosts = Hosts::new(move || {
            r.fetch_add(1, Ordering::SeqCst);
            vec![iface("192.168.0.237", false)]
        });
        assert!(hosts.get().contains("192.168.0.237"));
        hosts.get();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn this_machine_has_a_loopback_interface() {
        assert!(interfaces().iter().any(|i| i.internal && i.address.is_loopback()), "{:?}", interfaces());
    }
}
