//! This machine's LAN address ([`lan_address`]): the one the `network`
//! reach listens on and the pairing QR points a phone at, read again every
//! [`LAN_TTL`]. Never in the tailnet range ([`in_tailnet_range`]): that
//! address is `tailscale`'s, whose node is the only way in from there.
//! Read with `getifaddrs`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

pub const LAN_TTL: Duration = Duration::from_secs(5);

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

pub fn in_tailnet_range(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    a == 100 && b & 0xc0 == 64
}

pub fn lan_address(interfaces: &[Interface]) -> Option<Ipv4Addr> {
    let v4: Vec<Ipv4Addr> = interfaces
        .iter()
        .filter(|i| !i.internal)
        .filter_map(|i| match i.address {
            IpAddr::V4(v4) if !in_tailnet_range(v4) => Some(v4),
            _ => None,
        })
        .collect();
    v4.iter().find(|a| a.is_private()).or(v4.first()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(address: &str, internal: bool) -> Interface {
        Interface { address: address.parse().unwrap(), internal }
    }

    #[test]
    fn the_lan_address_is_the_first_private_ipv4_of_a_non_internal_interface_else_the_first_ipv4() {
        let ifaces = [iface("127.0.0.1", true), iface("fe80::1", false), iface("8.8.4.4", false), iface("10.0.0.2", false), iface("192.168.1.4", false)];
        assert_eq!(lan_address(&ifaces), Some("10.0.0.2".parse().unwrap()));
        assert_eq!(lan_address(&ifaces[..3]), Some("8.8.4.4".parse().unwrap()));
        assert_eq!(lan_address(&ifaces[..2]), None);
        for private in ["172.16.0.1", "172.31.255.1", "192.168.0.1"] {
            assert_eq!(lan_address(&[iface("8.8.8.8", false), iface(private, false)]), Some(private.parse().unwrap()));
        }
        assert_eq!(lan_address(&[iface("172.32.0.1", false), iface("172.15.0.1", false)]), Some("172.32.0.1".parse().unwrap()));
    }

    #[test]
    fn the_tailnet_range_is_never_the_lan_address() {
        for tailnet in ["100.64.0.1", "100.101.0.7", "100.127.255.254"] {
            assert_eq!(lan_address(&[iface(tailnet, false)]), None, "{tailnet}");
            assert_eq!(lan_address(&[iface(tailnet, false), iface("8.8.4.4", false)]), Some("8.8.4.4".parse().unwrap()), "{tailnet}");
        }
        for outside in ["100.63.255.255", "100.128.0.1"] {
            assert_eq!(lan_address(&[iface(outside, false)]), Some(outside.parse().unwrap()), "{outside}");
        }
    }

    #[test]
    fn this_machine_has_a_loopback_interface() {
        assert!(interfaces().iter().any(|i| i.internal && i.address.is_loopback()), "{:?}", interfaces());
    }
}
