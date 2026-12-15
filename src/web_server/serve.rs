//! `devsandbox serve-web` (hidden): the web dashboard's server, a client of
//! the running daemon. Listens on `--listen`:`--port` (every IPv4 interface,
//! 7690 by default), prints its plain addresses once, and serves the
//! embedded page, the door and the dashboard's routes ([`super::app`])
//! while the [`Dashboard`] follows the daemon (roots, instances, jobs,
//! sessions, and the device cache in step with `webDevices.changed`).
//!
//! Where it can be reached follows `--listen` ([`Reach`]): on every
//! interface, `127.0.0.1` here and the LAN address (read again on each
//! ask) on the network; on loopback, that address here only; on one
//! address, that address alone, for this machine and the network.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;

use super::app::App;
use super::daemon::{Daemon, Socket};
use super::devices::Devices;
use super::state::Dashboard;
use super::{assets, http, network};

pub const DEFAULT_PORT: u16 = 7690;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Everywhere,
    Loopback(SocketAddr),
    Only(SocketAddr),
}

impl Reach {
    fn new(listen: IpAddr, port: u16) -> Reach {
        let at = SocketAddr::new(listen, port);
        if listen.is_unspecified() {
            Reach::Everywhere
        } else if listen.is_loopback() {
            Reach::Loopback(at)
        } else {
            Reach::Only(at)
        }
    }

    fn network(self, lan: impl FnOnce() -> Option<Ipv4Addr>, port: u16) -> Option<String> {
        match self {
            Reach::Everywhere => lan().map(|lan| format!("http://{lan}:{port}/")),
            Reach::Loopback(_) => None,
            Reach::Only(at) => Some(format!("http://{at}/")),
        }
    }

    fn banner(self, network: Option<&str>, port: u16) -> String {
        match (self, network) {
            (Reach::Only(_), Some(network)) => format!("devsandbox web: {network} on this machine and your network"),
            (Reach::Loopback(at), _) => {
                format!("devsandbox web: http://{at}/ on this machine (no network address a phone could reach)")
            }
            (_, Some(network)) => format!("devsandbox web: http://127.0.0.1:{port}/ on this machine, {network} on your network"),
            (_, None) => {
                format!("devsandbox web: http://127.0.0.1:{port}/ on this machine (no network address a phone could reach)")
            }
        }
    }
}

pub fn run(listen: IpAddr, port: u16) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(listen, port)).with_context(|| format!("cannot listen on {listen} port {port}"))?;
    let bound = listener.local_addr().context("cannot read the listening address")?.port();
    let reach = Reach::new(listen, bound);
    let address = move || reach.network(|| network::lan_address(&network::interfaces()), bound);
    println!("{}", reach.banner(address().as_deref(), bound));

    let socket: Arc<dyn Daemon> = Arc::new(Socket);
    let verifier = socket.clone();
    let devices = Devices::new(Arc::new(move |token: &str| verifier.verify(token).map_err(|e| e.to_string())));
    let env = std::env::vars().map(|(k, v)| (k, Value::String(v))).collect();
    let dashboard = Arc::new(Dashboard::new(socket.clone(), devices.clone(), env));
    dashboard.start();

    let hosts = Arc::new(network::Hosts::new(network::interfaces));
    let app = App::new(socket, devices, dashboard, Arc::new(move || hosts.get()), Arc::new(address), assets::ASSETS);
    http::serve(listener, Arc::new(app).handler());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lan() -> Option<Ipv4Addr> {
        Some(Ipv4Addr::new(192, 168, 0, 237))
    }

    fn shown(listen: &str, lan: impl FnOnce() -> Option<Ipv4Addr>) -> (Option<String>, String) {
        let reach = Reach::new(listen.parse().unwrap(), 7690);
        let network = reach.network(lan, 7690);
        let banner = reach.banner(network.as_deref(), 7690);
        (network, banner)
    }

    #[test]
    fn on_every_interface_it_is_127_0_0_1_here_and_the_lan_address_on_the_network() {
        for listen in ["0.0.0.0", "::"] {
            let (network, banner) = shown(listen, lan);
            assert_eq!(network.as_deref(), Some("http://192.168.0.237:7690/"), "{listen}");
            assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine, http://192.168.0.237:7690/ on your network");
        }
        let (network, banner) = shown("0.0.0.0", || None);
        assert_eq!(network, None);
        assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine (no network address a phone could reach)");
    }

    #[test]
    fn on_one_address_it_is_that_address_alone() {
        let (network, banner) = shown("192.168.0.50", lan);
        assert_eq!(network.as_deref(), Some("http://192.168.0.50:7690/"));
        assert_eq!(banner, "devsandbox web: http://192.168.0.50:7690/ on this machine and your network");
        assert_eq!(shown("fe80::1", lan).0.as_deref(), Some("http://[fe80::1]:7690/"));
    }

    #[test]
    fn on_loopback_it_is_that_address_here_and_nothing_on_the_network() {
        let (network, banner) = shown("127.0.0.1", lan);
        assert_eq!(network, None);
        assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine (no network address a phone could reach)");
        assert_eq!(shown("::1", lan).1, "devsandbox web: http://[::1]:7690/ on this machine (no network address a phone could reach)");
    }
}
