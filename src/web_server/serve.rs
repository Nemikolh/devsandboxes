//! `devsandbox serve-web` (hidden): the web dashboard's server, a client of
//! the running daemon. Listens on `--port` (7690 by default) where `--reach`
//! says, prints its plain addresses once, and serves the
//! embedded page, the door and the dashboard's routes ([`super::app`])
//! while the [`Dashboard`] follows the daemon (roots, instances, jobs,
//! sessions, and the device cache in step with `webDevices.changed`).
//!
//! Where it can be reached follows `--reach` ([`WebReach`]): `machine`
//! listens on `127.0.0.1`, that address here only; `network` on every IPv4
//! interface, `127.0.0.1` here and the LAN address (read again on each
//! ask) on the network; `tailscale` on `127.0.0.1` behind `tailscale
//! serve`, `https://<--tailnet-name>:<port>/` on the tailnet, the name
//! required with it and refused without. [`urls`] lists the same addresses
//! for the daemon's `web.status`.
//!
//! Under `--exit-with-stdin` (the daemon's child) it exits when its stdin
//! ends: the daemon holds the other end, so its death, `SIGKILL` included,
//! takes the server with it.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::daemon_config::WebReach;
use crate::serve::tailscale::{self, Tailscale};

use super::app::App;
use super::daemon::{Daemon, Socket};
use super::devices::Devices;
use super::state::Dashboard;
use super::{assets, http, network};

pub const DEFAULT_PORT: u16 = crate::daemon_config::WEB_PORT;
pub const PORT_TRIES: u16 = 20;

fn listen_on(reach: WebReach) -> IpAddr {
    match reach {
        WebReach::Machine | WebReach::Tailscale => IpAddr::V4(Ipv4Addr::LOCALHOST),
        WebReach::Network => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

pub fn free_port(reach: WebReach, port: u16) -> u16 {
    let listen = listen_on(reach);
    let taken = |p: u16| {
        matches!(TcpListener::bind(SocketAddr::new(listen, p)), Err(e) if e.kind() == std::io::ErrorKind::AddrInUse)
    };
    (port..=port.saturating_add(PORT_TRIES)).find(|&p| !taken(p)).unwrap_or(port)
}

pub fn tailnet_name(reach: WebReach, name: Option<&str>) -> Result<Option<String>, String> {
    let name = match (reach, name) {
        (WebReach::Tailscale, Some(name)) => name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase(),
        (WebReach::Tailscale, None) => return Err("`--reach tailscale` needs `--tailnet-name`".into()),
        (_, None) => return Ok(None),
        (_, Some(_)) => return Err(format!("`--tailnet-name` goes with `--reach tailscale` only, not `{reach}`")),
    };
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    let labels: Vec<&str> = name.split('.').collect();
    let numeric = |l: &&str| l.bytes().all(|b| b.is_ascii_digit());
    let dns = name.len() <= 253 && labels.len() >= 2 && labels.iter().all(|l| label(l)) && !labels.iter().any(numeric);
    if !dns || name.parse::<IpAddr>().is_ok() || labels.contains(&"localhost") {
        return Err(format!("`--tailnet-name` must be this machine's tailnet DNS name, got `{}`", crate::open::printable(&name)));
    }
    Ok(Some(name))
}

pub fn here(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn on_network(lan: Option<Ipv4Addr>, port: u16) -> Option<String> {
    lan.map(|lan| format!("http://{lan}:{port}/"))
}

pub fn on_tailnet(tailnet: Option<&str>, port: u16) -> Option<String> {
    tailnet.map(|name| format!("https://{name}:{port}/"))
}

fn network(reach: WebReach, tailnet: Option<&str>, lan: impl FnOnce() -> Option<Ipv4Addr>, port: u16) -> Option<String> {
    match reach {
        WebReach::Machine => None,
        WebReach::Network => on_network(lan(), port),
        WebReach::Tailscale => on_tailnet(tailnet, port),
    }
}

fn banner(reach: WebReach, network: Option<&str>, port: u16) -> String {
    let here = here(port);
    match (reach, network) {
        (WebReach::Machine, _) => format!("devsandbox web: {here} on this machine only"),
        (WebReach::Network, Some(network)) => format!("devsandbox web: {here} on this machine, {network} on your network"),
        (WebReach::Network, None) => format!("devsandbox web: {here} on this machine (no network address a phone could reach)"),
        (WebReach::Tailscale, Some(tailnet)) => {
            format!("devsandbox web: {tailnet} on your tailnet (through tailscale serve), {here} on this machine")
        }
        (WebReach::Tailscale, None) => format!("devsandbox web: {here} on this machine (no tailnet name)"),
    }
}

pub fn urls(reach: WebReach, port: u16, tailnet: Option<&str>, lan: impl FnOnce() -> Option<Ipv4Addr>) -> Vec<String> {
    std::iter::once(here(port)).chain(network(reach, tailnet, lan, port)).collect()
}

fn exit_at_eof(mut input: impl Read, exit: impl FnOnce()) {
    let mut buf = [0u8; 256];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    exit();
}

pub fn run(reach: WebReach, port: u16, tailnet: Option<&str>, exit_with_stdin: bool) -> Result<()> {
    let tailnet = tailnet_name(reach, tailnet).map_err(anyhow::Error::msg)?;
    if exit_with_stdin {
        std::thread::Builder::new()
            .name("serve-web-stdin".into())
            .spawn(|| exit_at_eof(std::io::stdin(), || std::process::exit(0)))
            .context("cannot watch stdin")?;
    }
    let listen = listen_on(reach);
    let listener = TcpListener::bind(SocketAddr::new(listen, port)).with_context(|| format!("cannot listen on {listen} port {port}"))?;
    let bound = listener.local_addr().context("cannot read the listening address")?.port();
    let named = tailnet.clone();
    let address = move || network(reach, named.as_deref(), || network::lan_address(&network::interfaces()), bound);
    println!("{}", banner(reach, address().as_deref(), bound));

    let socket: Arc<dyn Daemon> = Arc::new(Socket);
    let verifier = socket.clone();
    let devices = Devices::new(Arc::new(move |token: &str| verifier.verify(token).map_err(|e| e.to_string())));
    let env = std::env::vars().map(|(k, v)| (k, Value::String(v))).collect();
    let dashboard = Arc::new(Dashboard::new(socket.clone(), devices.clone(), env));
    dashboard.start();

    let hosts = Arc::new(network::Hosts::new(network::interfaces));
    let mut app = App::new(socket, devices, dashboard, Arc::new(move || hosts.get()), Arc::new(address), tailnet, assets::ASSETS);
    if reach == WebReach::Tailscale {
        let tailscale = Tailscale::new(tailscale::system_cli(), tailscale::WHOIS_TIMEOUT);
        app = app.with_whois(Arc::new(move |ip| tailscale.whois(ip)));
    }
    http::serve(listener, Arc::new(app).handler());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lan() -> Option<Ipv4Addr> {
        Some(Ipv4Addr::new(192, 168, 0, 237))
    }

    fn shown(reach: WebReach, lan: impl FnOnce() -> Option<Ipv4Addr>) -> (Option<String>, String) {
        let network = network(reach, None, lan, 7690);
        let banner = banner(reach, network.as_deref(), 7690);
        (network, banner)
    }

    #[test]
    fn urls_list_where_the_banner_says() {
        assert_eq!(urls(WebReach::Network, 7690, None, lan), ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/"]);
        assert_eq!(urls(WebReach::Network, 7690, None, || None), ["http://127.0.0.1:7690/"]);
        assert_eq!(urls(WebReach::Machine, 7699, None, lan), ["http://127.0.0.1:7699/"]);
        let tailnet = Some("mac.tail1.ts.net");
        assert_eq!(urls(WebReach::Tailscale, 7690, tailnet, lan), ["http://127.0.0.1:7690/", "https://mac.tail1.ts.net:7690/"]);
        assert_eq!(urls(WebReach::Tailscale, 7690, None, lan), ["http://127.0.0.1:7690/"]);
    }

    #[test]
    fn on_the_tailnet_it_is_https_on_the_tailnet_name_and_127_0_0_1_here() {
        let network = network(WebReach::Tailscale, Some("mac.tail1.ts.net"), || panic!("never asks for the LAN address"), 7690);
        assert_eq!(network.as_deref(), Some("https://mac.tail1.ts.net:7690/"));
        assert_eq!(
            banner(WebReach::Tailscale, network.as_deref(), 7690),
            "devsandbox web: https://mac.tail1.ts.net:7690/ on your tailnet (through tailscale serve), http://127.0.0.1:7690/ on this machine"
        );
    }

    #[test]
    fn the_tailnet_name_goes_with_tailscale_only_and_is_a_lowercase_dns_name_without_its_root_dot() {
        assert_eq!(tailnet_name(WebReach::Tailscale, Some("Mac.Tail1.ts.net.")), Ok(Some("mac.tail1.ts.net".into())));
        assert_eq!(tailnet_name(WebReach::Network, None), Ok(None));
        assert_eq!(tailnet_name(WebReach::Machine, None), Ok(None));
        assert_eq!(tailnet_name(WebReach::Tailscale, None), Err("`--reach tailscale` needs `--tailnet-name`".into()));
        assert_eq!(
            tailnet_name(WebReach::Network, Some("mac.tail1.ts.net")),
            Err("`--tailnet-name` goes with `--reach tailscale` only, not `network`".into())
        );
        assert_eq!(tailnet_name(WebReach::Tailscale, Some("mac-1.tail1.ts.net")), Ok(Some("mac-1.tail1.ts.net".into())));
        for bad in ["", ".", "mac..ts.net", "-mac.ts.net", "mac-.ts.net", "mac.ts.net:7690", "mac_1.ts.net", "[::1]", "évil.ts.net"] {
            assert!(tailnet_name(WebReach::Tailscale, Some(bad)).is_err(), "{bad}");
        }
        assert!(tailnet_name(WebReach::Tailscale, Some(&format!("{}.ts.net", "a".repeat(64)))).is_err(), "a label past 63");
    }

    #[test]
    fn the_tailnet_name_is_never_a_loopback_name_an_ip_literal_or_a_single_label() {
        for bad in ["localhost", "LOCALHOST.", "localhost.localdomain", "mac.localhost", "127.0.0.1", "100.64.0.1", "::1", "fd7a:115c:a1e0::1", "mac", "mac.", "1.ts.net", "mac.123"] {
            assert!(tailnet_name(WebReach::Tailscale, Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn machine_and_tailscale_listen_on_loopback_and_network_on_every_ipv4_interface() {
        assert_eq!(listen_on(WebReach::Machine).to_string(), "127.0.0.1");
        assert_eq!(listen_on(WebReach::Network).to_string(), "0.0.0.0");
        assert_eq!(listen_on(WebReach::Tailscale).to_string(), "127.0.0.1", "tailscale serve reaches it on loopback");
    }

    #[test]
    fn a_port_in_use_gives_the_next_free_one() {
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let free = free_port(WebReach::Machine, port);
        assert!(free > port && free <= port.saturating_add(PORT_TRIES), "{port} -> {free}");
        drop(held);
        assert_eq!(free_port(WebReach::Machine, port), port, "free again: the port asked for");
    }

    #[test]
    fn it_exits_once_stdin_ends() {
        let (mut read, write) = std::io::pipe().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || exit_at_eof(&mut read, move || tx.send(()).unwrap()));
        let mut write = write;
        std::io::Write::write_all(&mut write, b"noise\n").unwrap();
        assert!(rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "input is not an end");
        drop(write);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        watcher.join().unwrap();
    }

    #[test]
    fn on_the_network_it_is_127_0_0_1_here_and_the_lan_address_there() {
        let (network, banner) = shown(WebReach::Network, lan);
        assert_eq!(network.as_deref(), Some("http://192.168.0.237:7690/"));
        assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine, http://192.168.0.237:7690/ on your network");
        let (network, banner) = shown(WebReach::Network, || None);
        assert_eq!(network, None);
        assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine (no network address a phone could reach)");
    }

    #[test]
    fn on_this_machine_it_is_127_0_0_1_here_and_nothing_on_the_network() {
        let (network, banner) = shown(WebReach::Machine, || panic!("never asks for the LAN address"));
        assert_eq!(network, None);
        assert_eq!(banner, "devsandbox web: http://127.0.0.1:7690/ on this machine only");
    }
}
