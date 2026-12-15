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
//! ask) on the network. [`urls`] lists the same addresses for the daemon's
//! `web.status`.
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

use super::app::App;
use super::daemon::{Daemon, Socket};
use super::devices::Devices;
use super::state::Dashboard;
use super::{assets, http, network};

pub const DEFAULT_PORT: u16 = crate::daemon_config::WEB_PORT;

fn listen_on(reach: WebReach) -> IpAddr {
    match reach {
        WebReach::Machine => IpAddr::V4(Ipv4Addr::LOCALHOST),
        WebReach::Network => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

pub fn here(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn on_network(lan: Option<Ipv4Addr>, port: u16) -> Option<String> {
    lan.map(|lan| format!("http://{lan}:{port}/"))
}

fn network(reach: WebReach, lan: impl FnOnce() -> Option<Ipv4Addr>, port: u16) -> Option<String> {
    match reach {
        WebReach::Machine => None,
        WebReach::Network => on_network(lan(), port),
    }
}

fn banner(reach: WebReach, network: Option<&str>, port: u16) -> String {
    let here = here(port);
    match (reach, network) {
        (WebReach::Machine, _) => format!("devsandbox web: {here} on this machine only"),
        (WebReach::Network, Some(network)) => format!("devsandbox web: {here} on this machine, {network} on your network"),
        (WebReach::Network, None) => format!("devsandbox web: {here} on this machine (no network address a phone could reach)"),
    }
}

pub fn urls(reach: WebReach, port: u16, lan: impl FnOnce() -> Option<Ipv4Addr>) -> Vec<String> {
    std::iter::once(here(port)).chain(network(reach, lan, port)).collect()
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

pub fn run(reach: WebReach, port: u16, exit_with_stdin: bool) -> Result<()> {
    if exit_with_stdin {
        std::thread::Builder::new()
            .name("serve-web-stdin".into())
            .spawn(|| exit_at_eof(std::io::stdin(), || std::process::exit(0)))
            .context("cannot watch stdin")?;
    }
    let listen = listen_on(reach);
    let listener = TcpListener::bind(SocketAddr::new(listen, port)).with_context(|| format!("cannot listen on {listen} port {port}"))?;
    let bound = listener.local_addr().context("cannot read the listening address")?.port();
    let address = move || network(reach, || network::lan_address(&network::interfaces()), bound);
    println!("{}", banner(reach, address().as_deref(), bound));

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

    fn shown(reach: WebReach, lan: impl FnOnce() -> Option<Ipv4Addr>) -> (Option<String>, String) {
        let network = network(reach, lan, 7690);
        let banner = banner(reach, network.as_deref(), 7690);
        (network, banner)
    }

    #[test]
    fn urls_list_where_the_banner_says() {
        assert_eq!(urls(WebReach::Network, 7690, lan), ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/"]);
        assert_eq!(urls(WebReach::Network, 7690, || None), ["http://127.0.0.1:7690/"]);
        assert_eq!(urls(WebReach::Machine, 7699, lan), ["http://127.0.0.1:7699/"]);
    }

    #[test]
    fn machine_listens_on_loopback_and_network_on_every_ipv4_interface() {
        assert_eq!(listen_on(WebReach::Machine).to_string(), "127.0.0.1");
        assert_eq!(listen_on(WebReach::Network).to_string(), "0.0.0.0");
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
