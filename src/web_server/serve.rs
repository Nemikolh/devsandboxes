//! `devsandbox serve-web` (hidden): the web dashboard's server, a client of
//! the running daemon. Listens on `--port` (7690 by default) once per
//! `--reach`, prints its plain addresses once, and serves the
//! embedded page, the door and the dashboard's routes ([`super::app`])
//! while the [`Dashboard`] follows the daemon (roots, instances, jobs,
//! sessions, and the device cache in step with `webDevices.changed`).
//!
//! A listener per reach ([`ReachSet`]), each its own door: `local` on
//! `127.0.0.1`; `network` on the LAN address alone ([`LanListener`],
//! following it as it changes); `tailscale` no TCP listener but the
//! Tailscale sidecar, its node's connections admitted on a unix socket
//! from its pid alone and its status lines passed on after the banner,
//! `https://<its DNS name>/` once it reports `ready`; the sidecar's exit is
//! serve-web's. [`urls`] lists the addresses for `web.status`.
//!
//! Under `--exit-with-stdin` (the daemon's child) it exits when its stdin
//! ends: the daemon holds the other end, so its death, `SIGKILL` included,
//! takes the server, and the sidecar holding its stdin, with it.

use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::daemon_config::WebReach;
use crate::serve::endpoint;

use super::app::App;
use super::daemon::{Daemon, Socket};
use super::devices::Devices;
use super::state::Dashboard;
use super::tailnet::{Status, parse_status};
use super::{assets, http, network};

pub const DEFAULT_PORT: u16 = crate::daemon_config::WEB_PORT;
pub const PORT_TRIES: u16 = 20;
pub const SIDECAR_SOCKET: &str = "web-tailnet.sock";
pub const SIDECAR_LOCK: &str = "web-tailnet.lock";
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(50);
const NODE_PREFIX: &str = "devsandbox-";
const SPAWN_TRIES: u32 = 10;
const SPAWN_PAUSE: Duration = Duration::from_millis(20);

type Latest = Arc<Mutex<Option<Status>>>;
type Bind = Box<dyn Fn(Ipv4Addr, u16) -> io::Result<TcpListener> + Send>;
type Serve = Box<dyn Fn(TcpListener, http::Stop) -> io::Result<()> + Send>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReachSet {
    pub local: bool,
    pub network: bool,
    pub tailscale: bool,
}

impl ReachSet {
    pub fn of(reaches: &[WebReach]) -> ReachSet {
        let on = |reach| reaches.contains(&reach);
        ReachSet { local: on(WebReach::Local), network: on(WebReach::Network), tailscale: on(WebReach::Tailscale) }
    }

    fn tcp_addresses(self, lan: impl FnOnce() -> Option<Ipv4Addr>) -> Vec<Ipv4Addr> {
        let local = self.local.then_some(Ipv4Addr::LOCALHOST);
        let network = if self.network { lan() } else { None };
        local.into_iter().chain(network).collect()
    }
}

fn lan_now() -> Option<Ipv4Addr> {
    network::lan_address(&network::interfaces())
}

pub fn free_port(reaches: &[WebReach], port: u16) -> u16 {
    free_on(&ReachSet::of(reaches).tcp_addresses(lan_now), port)
}

fn free_on(addresses: &[Ipv4Addr], port: u16) -> u16 {
    let taken = |p: u16| {
        addresses.iter().any(|&a| matches!(TcpListener::bind((a, p)), Err(e) if e.kind() == io::ErrorKind::AddrInUse))
    };
    (port..=port.saturating_add(PORT_TRIES)).find(|&p| !taken(p)).unwrap_or(port)
}

struct LanListener {
    port: u16,
    on: Option<(Ipv4Addr, http::Stop)>,
    failed: Option<String>,
    bind: Bind,
}

impl LanListener {
    fn new(port: u16, bind: Bind) -> LanListener {
        LanListener { port, on: None, failed: None, bind }
    }

    fn address(&self) -> Option<Ipv4Addr> {
        self.on.as_ref().map(|(address, _)| *address)
    }

    fn follow(&mut self, lan: Option<Ipv4Addr>, serve: &Serve) -> Result<(), Option<String>> {
        if self.address() == lan {
            return Ok(());
        }
        if let Some((_, stop)) = self.on.take() {
            stop.stop();
        }
        let Some(lan) = lan else {
            self.failed = None;
            return Ok(());
        };
        let stop = http::Stop::default();
        match (self.bind)(lan, self.port).and_then(|listener| serve(listener, stop.clone())) {
            Ok(()) => {
                self.on = Some((lan, stop));
                self.failed = None;
                Ok(())
            }
            Err(e) => {
                let why = format!("cannot listen on {lan} port {}: {e}", self.port);
                let new = self.failed.as_deref() != Some(why.as_str());
                self.failed = Some(why.clone());
                Err(new.then_some(why))
            }
        }
    }
}

fn locked(lan: &Mutex<LanListener>) -> std::sync::MutexGuard<'_, LanListener> {
    lan.lock().unwrap_or_else(|e| e.into_inner())
}

fn follow_lan(lan: &Mutex<LanListener>, read: impl Fn() -> Option<Ipv4Addr>, serve: &Serve, every: Duration) -> ! {
    loop {
        std::thread::sleep(every);
        let read = read();
        if let Err(Some(why)) = locked(lan).follow(read, serve) {
            eprintln!("{why}");
        }
    }
}

pub fn here(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn on_network(lan: Option<Ipv4Addr>, port: u16) -> Option<String> {
    lan.map(|lan| format!("http://{lan}:{port}/"))
}

pub fn on_tailnet(node: Option<&str>) -> Option<String> {
    node.map(|name| format!("https://{name}/"))
}

fn address(reaches: ReachSet, node: Option<&str>, lan: impl FnOnce() -> Option<Ipv4Addr>, port: u16) -> Option<String> {
    match node.filter(|_| reaches.tailscale) {
        Some(node) => on_tailnet(Some(node)),
        None if reaches.network => on_network(lan(), port),
        None => None,
    }
}

fn banner(reaches: ReachSet, lan: Option<Ipv4Addr>, port: u16) -> String {
    let mut said = Vec::new();
    if reaches.local {
        said.push(format!("{} on this machine", here(port)));
    }
    if reaches.network {
        said.push(match on_network(lan, port) {
            Some(network) => format!("{network} on your network"),
            None => "no network address a phone could reach".into(),
        });
    }
    if reaches.tailscale {
        said.push("on your tailnet once its node is ready".into());
    }
    format!("devsandbox web: {}", said.join(", "))
}

pub fn urls(reaches: &[WebReach], port: u16, node: Option<&str>, lan: impl FnOnce() -> Option<Ipv4Addr>) -> Vec<String> {
    let reaches = ReachSet::of(reaches);
    let local = reaches.local.then(|| here(port));
    let network = if reaches.network { on_network(lan(), port) } else { None };
    let tailnet = if reaches.tailscale { on_tailnet(node) } else { None };
    local.into_iter().chain(network).chain(tailnet).collect()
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

pub fn node_hostname(machine: &str) -> String {
    let label = machine.split('.').next().unwrap_or_default().to_ascii_lowercase();
    let kept: String = label.chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-').collect();
    let kept = kept.trim_matches('-');
    let kept = kept[..kept.len().min(63 - NODE_PREFIX.len())].trim_end_matches('-');
    format!("{NODE_PREFIX}{}", if kept.is_empty() { "unknown" } else { kept })
}

fn ready_name(latest: &Mutex<Option<Status>>) -> Option<String> {
    match &*latest.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(Status::Ready { dns_name, .. }) => Some(dns_name.to_ascii_lowercase()),
        _ => None,
    }
}

fn forward_status(from: impl Read, latest: &Mutex<Option<Status>>, out: &mut impl Write, err: &mut impl Write) {
    for line in BufReader::new(from).split(b'\n') {
        let Ok(line) = line else { return };
        let line = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
        match parse_status(&line) {
            Some(status) => {
                *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
            None => {
                let _ = writeln!(err, "devsbts: {line}");
            }
        }
    }
}

fn sidecar_ended(status: io::Result<ExitStatus>) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(status) => match (status.code(), status.signal()) {
            (Some(code), _) => format!("the Tailscale sidecar exited: exit {code}"),
            (None, Some(signal)) => format!("the Tailscale sidecar exited: signal {signal}"),
            (None, None) => "the Tailscale sidecar exited".into(),
        },
        Err(e) => format!("cannot wait for the Tailscale sidecar: {e}"),
    }
}

fn supervise(mut child: Child, latest: &Mutex<Option<Status>>, out: &mut impl Write, err: &mut impl Write) -> String {
    if let Some(stdout) = child.stdout.take() {
        forward_status(stdout, latest, out, err);
    }
    sidecar_ended(child.wait())
}

fn retry_busy<T>(mut attempt: impl FnMut() -> io::Result<T>, tries: u32, pause: Duration) -> io::Result<T> {
    let mut tried = 1;
    loop {
        match attempt() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tried < tries => {
                tried += 1;
                std::thread::sleep(pause);
            }
            done => return done,
        }
    }
}

fn lock_sidecar(dir: &Path, wait: Duration) -> Result<File> {
    let path = dir.join(SIDECAR_LOCK);
    let file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e).with_context(|| format!("cannot lock {}", path.display())),
        }
        if Instant::now() >= deadline {
            bail!("{} is still held by another serve-web after {}s: its Tailscale node is still running", path.display(), wait.as_secs());
        }
        std::thread::sleep(LOCK_POLL);
    }
}

fn sidecar_listener(dir: &Path, wait: Duration) -> Result<(UnixListener, PathBuf, File)> {
    if matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        endpoint::ensure_private_dir(dir)?;
    }
    let meta = std::fs::symlink_metadata(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
        bail!("{} isn't a private dir of this user's (owned by it, mode 0700): not listening for the Tailscale sidecar there", dir.display());
    }
    let lock = lock_sidecar(dir, wait)?;
    let path = dir.join(SIDECAR_SOCKET);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot remove stale {}", path.display())),
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("cannot bind {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("cannot chmod {}", path.display()))?;
    Ok((listener, path, lock))
}

fn admits(pid: u32) -> impl Fn(&endpoint::Stream) -> bool + Send + 'static {
    move |stream| endpoint::peer_is_own_user(stream) && endpoint::peer_pid(stream) == Some(pid)
}

fn verb_env(vars: impl Iterator<Item = (String, String)>) -> serde_json::Map<String, Value> {
    vars.filter(|(k, _)| !crate::daemon_config::AUTH_KEY_ENV.contains(&k.as_str())).map(|(k, v)| (k, Value::String(v))).collect()
}

fn sidecar_command(binary: &Path, state: &Path, hostname: &str, socket: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.arg("--dir").arg(state).arg("--hostname").arg(hostname).arg("--socket").arg(socket);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    cmd
}

struct Sidecar {
    _lock: File,
    _stdin: ChildStdin,
}

fn start_sidecar(handler: http::Handler, latest: Latest) -> Result<Sidecar> {
    let (listener, socket, lock) = sidecar_listener(&endpoint::socket_dir()?, LOCK_WAIT)?;
    let binary = crate::devsbts::binary()?;
    let state = crate::devsbts::state_dir()?;
    let hostname = node_hostname(&crate::serve::machines::link::hostname());
    let mut child = retry_busy(|| sidecar_command(&binary, &state, &hostname, &socket).spawn(), SPAWN_TRIES, SPAWN_PAUSE)
        .with_context(|| format!("cannot run the Tailscale sidecar {}", binary.display()))?;
    let stdin = child.stdin.take().context("the Tailscale sidecar has no stdin")?;
    let admit = admits(child.id());
    std::thread::Builder::new()
        .name("serve-web-tailnet".into())
        .spawn(move || http::serve_unix_with(listener, admit, handler, http::Limits::default()))
        .context("cannot serve the Tailscale sidecar's socket")?;
    std::thread::Builder::new()
        .name("serve-web-devsbts".into())
        .spawn(move || {
            let why = supervise(child, &latest, &mut io::stdout(), &mut io::stderr());
            eprintln!("{why}");
            std::process::exit(1);
        })
        .context("cannot watch the Tailscale sidecar")?;
    Ok(Sidecar { _lock: lock, _stdin: stdin })
}

fn serve_on_thread(name: &str, handler: http::Handler) -> Serve {
    let name = name.to_string();
    Box::new(move |listener, stop| {
        http::ready(&listener)?;
        let (handler, thread) = (handler.clone(), name.clone());
        std::thread::Builder::new().name(name.clone()).spawn(move || {
            if let Err(e) = http::serve_until(listener, handler, http::Limits::default(), stop) {
                eprintln!("{thread}: {e}");
            }
        })?;
        Ok(())
    })
}

fn bind(address: Ipv4Addr, port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((address, port))
}

pub fn run(reaches: &[WebReach], port: u16, exit_with_stdin: bool) -> Result<()> {
    let reaches = ReachSet::of(reaches);
    if reaches == ReachSet::default() {
        bail!("serve-web: no --reach: nowhere to listen");
    }
    if exit_with_stdin {
        std::thread::Builder::new()
            .name("serve-web-stdin".into())
            .spawn(|| exit_at_eof(std::io::stdin(), || std::process::exit(0)))
            .context("cannot watch stdin")?;
    }
    let local =
        if reaches.local { Some(bind(Ipv4Addr::LOCALHOST, port).with_context(|| format!("cannot listen on 127.0.0.1 port {port}"))?) } else { None };
    let port = match &local {
        Some(listener) => {
            http::ready(listener).with_context(|| format!("cannot listen on 127.0.0.1 port {port}"))?;
            listener.local_addr().context("cannot read the listening address")?.port()
        }
        None => port,
    };
    let lan = reaches.network.then(|| Arc::new(Mutex::new(LanListener::new(port, Box::new(bind)))));

    let latest: Latest = Arc::default();
    let socket: Arc<dyn Daemon> = Arc::new(Socket);
    let verifier = socket.clone();
    let devices = Devices::new(Arc::new(move |token: &str| verifier.verify(token).map_err(|e| e.to_string())));
    let env = verb_env(std::env::vars());
    let dashboard = Arc::new(Dashboard::new(socket.clone(), devices.clone(), env));
    let (node, bound) = (latest.clone(), lan.clone());
    let address = move || address(reaches, ready_name(&node).as_deref(), || bound.as_deref().and_then(|l| locked(l).address()), port);
    let mut app = App::new(socket, devices, dashboard.clone(), Arc::new(address), assets::ASSETS);
    if reaches.tailscale {
        let node = latest.clone();
        app = app.with_node(Arc::new(move || ready_name(&node)));
    }
    let handler = Arc::new(app).handler();

    if let Some(lan) = lan {
        let serve = serve_on_thread("serve-web-network", handler.clone());
        if let Err(Some(why)) = locked(&lan).follow(lan_now(), &serve) {
            bail!("{why}");
        }
        let shown = locked(&lan).address();
        println!("{}", banner(reaches, shown, port));
        std::thread::Builder::new()
            .name("serve-web-lan".into())
            .spawn(move || follow_lan(&lan, lan_now, &serve, network::LAN_TTL))
            .context("cannot follow the LAN address")?;
    } else {
        println!("{}", banner(reaches, None, port));
    }
    dashboard.start();
    if let Some(listener) = local {
        let handler = handler.clone();
        std::thread::Builder::new()
            .name("serve-web-local".into())
            .spawn(move || {
                if let Err(e) = http::serve(listener, handler) {
                    eprintln!("cannot serve 127.0.0.1 port {port}: {e}");
                    std::process::exit(1);
                }
            })
            .context("cannot serve 127.0.0.1")?;
    }
    let _sidecar = if !reaches.tailscale {
        None
    } else if crate::devsbts::available() {
        Some(start_sidecar(handler, latest)?)
    } else {
        eprintln!("the Tailscale sidecar isn't in this build: no tailnet node of its own");
        None
    };
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use WebReach::{Local, Network, Tailscale};
    use std::net::{SocketAddr, TcpStream};
    use std::os::fd::{FromRawFd, OwnedFd};

    const NODE: Option<&str> = Some("devsandbox-mac.tail1.ts.net");

    fn lan() -> Option<Ipv4Addr> {
        Some(Ipv4Addr::new(192, 168, 0, 237))
    }

    fn set(reaches: &[WebReach]) -> ReachSet {
        ReachSet::of(reaches)
    }

    fn never() -> Option<Ipv4Addr> {
        panic!("never reads the LAN address")
    }

    #[test]
    fn a_reach_given_twice_is_one() {
        assert_eq!(set(&[Network, Network, Local]), ReachSet { local: true, network: true, tailscale: false });
        assert_eq!(set(&[Tailscale]), ReachSet { local: false, network: false, tailscale: true });
        assert_eq!(set(&[]), ReachSet::default());
    }

    #[test]
    fn urls_list_local_then_network_then_the_ready_node() {
        let all = urls(&[Tailscale, Network, Local], 7690, NODE, lan);
        assert_eq!(all, ["http://127.0.0.1:7690/", "http://192.168.0.237:7690/", "https://devsandbox-mac.tail1.ts.net/"]);
        assert_eq!(urls(&[Local, Network], 7690, None, || None), ["http://127.0.0.1:7690/"]);
        assert_eq!(urls(&[Local], 7699, NODE, never), ["http://127.0.0.1:7699/"]);
        assert_eq!(urls(&[Tailscale], 7690, NODE, never), ["https://devsandbox-mac.tail1.ts.net/"]);
        assert!(urls(&[Tailscale], 7690, None, never).is_empty(), "not ready: no address");
        assert_eq!(urls(&[Network], 7690, None, lan), ["http://192.168.0.237:7690/"]);
    }

    #[test]
    fn the_address_a_phone_gets_is_the_ready_node_else_the_network_else_none() {
        let both = set(&[Network, Tailscale]);
        assert_eq!(address(both, NODE, never, 7690).as_deref(), Some("https://devsandbox-mac.tail1.ts.net/"));
        assert_eq!(address(both, None, lan, 7690).as_deref(), Some("http://192.168.0.237:7690/"), "not ready: the network");
        assert_eq!(address(both, None, || None, 7690), None);
        assert_eq!(address(set(&[Local, Network]), NODE, lan, 7690).as_deref(), Some("http://192.168.0.237:7690/"), "no tailscale: no node");
        assert_eq!(address(set(&[Local]), None, never, 7690), None);
        assert_eq!(address(set(&[Local, Tailscale]), None, never, 7690), None);
    }

    #[test]
    fn the_banner_names_each_reachs_address() {
        assert_eq!(banner(set(&[Local]), None, 7690), "devsandbox web: http://127.0.0.1:7690/ on this machine");
        assert_eq!(
            banner(set(&[Local, Network]), lan(), 7690),
            "devsandbox web: http://127.0.0.1:7690/ on this machine, http://192.168.0.237:7690/ on your network"
        );
        assert_eq!(banner(set(&[Network]), None, 7690), "devsandbox web: no network address a phone could reach");
        assert_eq!(banner(set(&[Tailscale]), None, 7690), "devsandbox web: on your tailnet once its node is ready");
        assert_eq!(
            banner(set(&[Local, Network, Tailscale]), lan(), 7690),
            "devsandbox web: http://127.0.0.1:7690/ on this machine, http://192.168.0.237:7690/ on your network, on your tailnet once its node is ready"
        );
    }

    #[test]
    fn tcp_listeners_are_127_0_0_1_for_local_the_lan_address_for_network_and_none_for_tailscale() {
        assert_eq!(set(&[Tailscale]).tcp_addresses(never), [] as [Ipv4Addr; 0]);
        assert_eq!(set(&[Local, Tailscale]).tcp_addresses(never), [Ipv4Addr::LOCALHOST]);
        assert_eq!(set(&[Network]).tcp_addresses(lan), [Ipv4Addr::new(192, 168, 0, 237)], "no 127.0.0.1, never 0.0.0.0");
        assert_eq!(set(&[Network, Local]).tcp_addresses(lan), [Ipv4Addr::LOCALHOST, Ipv4Addr::new(192, 168, 0, 237)]);
        assert_eq!(set(&[Network]).tcp_addresses(|| None), [] as [Ipv4Addr; 0]);
    }

    #[test]
    fn a_port_in_use_on_any_listener_gives_the_next_one_free_on_all() {
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let free = free_on(&[Ipv4Addr::LOCALHOST], port);
        assert!(free > port && free <= port.saturating_add(PORT_TRIES), "{port} -> {free}");
        assert_eq!(free_on(&[], port), port, "no TCP listener: any port");
        assert_eq!(free_port(&[Tailscale], port), port, "tailscale alone opens no TCP listener");
        if let Some(lan) = lan_now() {
            assert_ne!(free_on(&[lan, Ipv4Addr::LOCALHOST], port), port, "taken on 127.0.0.1 only");
            let on_lan = TcpListener::bind((lan, 0)).unwrap();
            let lan_port = on_lan.local_addr().unwrap().port();
            assert_ne!(free_on(&[Ipv4Addr::LOCALHOST, lan], lan_port), lan_port, "taken on the LAN address only");
        }
        drop(held);
        let released_and_not_taken_by_another_test = (0..20).any(|_| {
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
            free_on(&[Ipv4Addr::LOCALHOST], port) == port
        });
        assert!(released_and_not_taken_by_another_test, "free again: the port asked for");
    }

    fn get(addr: SocketAddr) -> io::Result<String> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n")?;
        let mut out = String::new();
        stream.read_to_string(&mut out)?;
        Ok(out)
    }

    fn refused_soon(addr: SocketAddr) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(addr).is_ok() {
            assert!(Instant::now() < deadline, "{addr} still answers");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ok() -> Serve {
        serve_on_thread("test-lan", Arc::new(|_, conn| {
            let _ = http::Response::text(200, "ok").send(conn);
        }))
    }

    #[test]
    fn the_network_listener_follows_the_lan_address_and_leaves_open_connections_alone() {
        let bound: Arc<Mutex<Vec<(Ipv4Addr, SocketAddr)>>> = Arc::default();
        let refuse: Arc<Mutex<Option<Ipv4Addr>>> = Arc::default();
        let (log, refusing) = (bound.clone(), refuse.clone());
        let bind: Bind = Box::new(move |lan, port| {
            assert_eq!(port, 7690);
            if *refusing.lock().unwrap() == Some(lan) {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            log.lock().unwrap().push((lan, listener.local_addr()?));
            Ok(listener)
        });
        let (serve, mut lan) = (ok(), LanListener::new(7690, bind));
        let (a, b, c) = (Ipv4Addr::new(192, 168, 0, 237), Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(10, 0, 0, 3));
        assert_eq!(lan.follow(Some(a), &serve), Ok(()));
        let on_a = bound.lock().unwrap()[0].1;
        assert!(get(on_a).unwrap().starts_with("HTTP/1.1 200 "));
        assert_eq!(lan.follow(Some(a), &serve), Ok(()));
        assert_eq!(bound.lock().unwrap().len(), 1, "the same address: bound once");

        let mut held = TcpStream::connect(on_a).unwrap();
        held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        held.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(lan.follow(Some(b), &serve), Ok(()));
        assert_eq!(lan.address(), Some(b));
        let on_b = bound.lock().unwrap()[1];
        assert_eq!(on_b.0, b);
        refused_soon(on_a);
        assert!(get(on_b.1).unwrap().starts_with("HTTP/1.1 200 "), "the new address answers");
        held.write_all(b"\r\n").unwrap();
        let mut out = String::new();
        held.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200 "), "a connection open before the move is answered: {out}");

        assert_eq!(lan.follow(None, &serve), Ok(()));
        assert_eq!(lan.address(), None, "no address: no network listener");
        refused_soon(on_b.1);

        *refuse.lock().unwrap() = Some(c);
        let failed = lan.follow(Some(c), &serve).unwrap_err().unwrap();
        assert!(failed.starts_with("cannot listen on 10.0.0.3 port 7690: "), "{failed}");
        assert_eq!(lan.follow(Some(c), &serve), Err(None), "the same failure is said once");
        assert_eq!(lan.address(), None);
        *refuse.lock().unwrap() = None;
        assert_eq!(lan.follow(Some(c), &serve), Ok(()), "tried again at the next read");
        assert_eq!(lan.address(), Some(c));
    }

    #[test]
    fn a_listener_that_cannot_be_served_is_not_advertised_and_is_tried_again() {
        let bind: Bind = Box::new(|_, _| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)));
        let failing: Serve = Box::new(|_, _| Err(io::Error::other("no thread")));
        let mut lan = LanListener::new(7690, bind);
        let address = Ipv4Addr::new(192, 168, 0, 237);
        assert_eq!(lan.follow(Some(address), &failing), Err(Some("cannot listen on 192.168.0.237 port 7690: no thread".into())));
        assert_eq!(lan.address(), None, "no URL nobody serves");
        assert_eq!(address_of(&lan), None);
        assert_eq!(lan.follow(Some(address), &failing), Err(None), "said once, tried again");
        assert_eq!(lan.follow(Some(address), &ok()), Ok(()));
        assert_eq!(lan.address(), Some(address));
        assert_eq!(address_of(&lan).as_deref(), Some("http://192.168.0.237:7690/"));
    }

    fn address_of(lan: &LanListener) -> Option<String> {
        address(set(&[Local, Network]), None, || lan.address(), 7690)
    }

    fn loopback_port_kept_from_listeners() -> (OwnedFd, u16) {
        let mut at: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        at.sin_family = libc::AF_INET as libc::sa_family_t;
        at.sin_addr.s_addr = u32::from(Ipv4Addr::LOCALHOST).to_be();
        let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let held = unsafe { OwnedFd::from_raw_fd(fd) };
        assert_eq!(unsafe { libc::bind(fd, (&raw const at).cast(), len) }, 0, "{}", io::Error::last_os_error());
        assert_eq!(unsafe { libc::getsockname(fd, (&raw mut at).cast(), &mut len) }, 0, "{}", io::Error::last_os_error());
        (held, u16::from_be(at.sin_port))
    }

    #[test]
    fn the_network_listener_alone_leaves_127_0_0_1_unanswered() {
        let Some(address) = lan_now() else { return };
        let serve = ok();
        let free_on_the_lan_too = (0..20).find_map(|_| {
            let (held, port) = loopback_port_kept_from_listeners();
            let mut lan = LanListener::new(port, Box::new(bind));
            lan.follow(Some(address), &serve).is_ok().then_some((held, port, lan))
        });
        let (_held, port, _lan) = free_on_the_lan_too.expect("a port free on the LAN address while 127.0.0.1's is held");
        assert_eq!(bind(address, 0).unwrap().local_addr().unwrap().ip(), address, "bound to that address alone");
        assert!(get(SocketAddr::from((address, port))).unwrap().starts_with("HTTP/1.1 200 "));
        assert_eq!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(|e| e.kind()).err(), Some(io::ErrorKind::ConnectionRefused));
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
    fn the_node_is_named_devsandbox_and_the_machines_first_label_as_a_dns_label() {
        assert_eq!(node_hostname("Sams-MacBook-Pro.local"), "devsandbox-sams-macbook-pro");
        assert_eq!(node_hostname("build_box 2"), "devsandbox-buildbox2");
        assert_eq!(node_hostname("-édge-.lan"), "devsandbox-dge");
        for empty in ["", ".local", "---", "ÉÉ"] {
            assert_eq!(node_hostname(empty), "devsandbox-unknown", "{empty:?}");
        }
        let long = node_hostname(&"a".repeat(100));
        assert_eq!(long.len(), 63);
        let cut_at_a_dash = node_hostname(&format!("{}-b", "a".repeat(51)));
        assert_eq!(cut_at_a_dash, format!("devsandbox-{}", "a".repeat(51)), "no trailing dash after the cut");
    }

    fn status_lines(input: &str) -> (Option<Status>, String, String) {
        let latest = Mutex::new(None);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        forward_status(input.as_bytes(), &latest, &mut out, &mut err);
        (latest.into_inner().unwrap(), String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    #[test]
    fn status_lines_pass_on_unchanged_the_last_kept_and_anything_else_goes_to_stderr() {
        let (latest, out, err) =
            status_lines("connecting\nneeds-login https://login.tailscale.com/a/x\r\nsome log\nready devsandbox-mac.tail1.ts.net 100.101.0.7\n");
        assert_eq!(out, "connecting\nneeds-login https://login.tailscale.com/a/x\nready devsandbox-mac.tail1.ts.net 100.101.0.7\n");
        assert_eq!(err, "devsbts: some log\n");
        assert_eq!(
            latest,
            Some(Status::Ready { dns_name: "devsandbox-mac.tail1.ts.net".into(), address: Ipv4Addr::new(100, 101, 0, 7) })
        );
        let (latest, out, err) = status_lines("ready devsandbox-mac.tail1.ts.net 100.101.0.7\ncerts-off\nready\n");
        assert_eq!((latest, out.lines().count(), err.as_str()), (Some(Status::CertsOff), 2, "devsbts: ready\n"));
    }

    #[test]
    fn only_a_ready_status_names_the_node() {
        let latest = Mutex::new(None);
        assert_eq!(ready_name(&latest), None);
        *latest.lock().unwrap() = Some(Status::Connecting);
        assert_eq!(ready_name(&latest), None);
        *latest.lock().unwrap() = Some(Status::Ready { dns_name: "devsandbox-mac.tail1.ts.net".into(), address: Ipv4Addr::new(100, 64, 0, 1) });
        assert_eq!(ready_name(&latest).as_deref(), Some("devsandbox-mac.tail1.ts.net"));
    }

    #[test]
    fn a_ready_name_in_capitals_admits_the_host_and_the_lowercase_origin_a_browser_sends() {
        use super::super::security::{node_host, node_origin};
        let latest = Mutex::new(Some(Status::Ready { dns_name: "DevSandbox-Mac.Tail1.ts.net".into(), address: Ipv4Addr::new(100, 64, 0, 1) }));
        let node = ready_name(&latest);
        assert_eq!(node.as_deref(), Some("devsandbox-mac.tail1.ts.net"));
        assert!(node_host(Some("devsandbox-mac.tail1.ts.net"), node.as_deref()));
        assert!(node_origin(Some("https://devsandbox-mac.tail1.ts.net"), node.as_deref()));
    }

    fn fake_sidecar(script: &str) -> Child {
        Command::new("sh").arg("-c").arg(script).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn the_sidecars_status_is_passed_on_until_it_exits_and_its_exit_says_how() {
        let child = fake_sidecar("echo connecting; echo 'tsnet: hello'; echo 'ready devsandbox-mac.tail1.ts.net 100.64.0.1'; exit 3");
        let latest = Mutex::new(None);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(supervise(child, &latest, &mut out, &mut err), "the Tailscale sidecar exited: exit 3");
        assert_eq!(String::from_utf8(out).unwrap(), "connecting\nready devsandbox-mac.tail1.ts.net 100.64.0.1\n");
        assert_eq!(String::from_utf8(err).unwrap(), "devsbts: tsnet: hello\n");
        assert_eq!(ready_name(&latest).as_deref(), Some("devsandbox-mac.tail1.ts.net"));
        let killed = fake_sidecar("echo connecting; kill -9 $$");
        assert_eq!(supervise(killed, &Mutex::new(None), &mut Vec::new(), &mut Vec::new()), "the Tailscale sidecar exited: signal 9");
    }

    #[test]
    fn the_sidecar_ends_at_the_end_of_the_stdin_its_parent_holds() {
        let mut child = fake_sidecar("echo connecting; cat >/dev/null; exit 0");
        let stdin = child.stdin.take().unwrap();
        let watcher = std::thread::spawn(move || supervise(child, &Mutex::new(None), &mut Vec::new(), &mut Vec::new()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!watcher.is_finished(), "running while its stdin is held");
        drop(stdin);
        assert_eq!(watcher.join().unwrap(), "the Tailscale sidecar exited: exit 0");
    }

    #[test]
    fn a_busy_executable_is_tried_again_and_any_other_error_or_the_last_try_is_final() {
        let busy: fn() -> io::Error = || io::Error::from_raw_os_error(libc::ETXTBSY);
        let tried = |fail_first: u32, error: fn() -> io::Error| {
            let mut tries = 0;
            let got = retry_busy(
                || {
                    tries += 1;
                    if tries <= fail_first { Err(error()) } else { Ok(()) }
                },
                4,
                Duration::ZERO,
            );
            (got.map_err(|e| e.raw_os_error()), tries)
        };
        assert_eq!(tried(2, busy), (Ok(()), 3));
        assert_eq!(tried(9, busy), (Err(Some(libc::ETXTBSY)), 4));
        assert_eq!(tried(9, || io::Error::from_raw_os_error(libc::ENOENT)), (Err(Some(libc::ENOENT)), 1));
    }

    #[test]
    fn the_auth_key_reaches_the_sidecar_but_never_the_verbs_the_dashboard_runs() {
        let vars = [("PATH", "/bin"), ("TS_AUTHKEY", "tskey-a"), ("TS_AUTH_KEY", "tskey-b"), ("TS_AUTHKEY_X", "x")];
        let env = verb_env(vars.into_iter().map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(env.keys().collect::<Vec<_>>(), ["PATH", "TS_AUTHKEY_X"]);
        let cmd = sidecar_command(Path::new("/bin/devsbts"), Path::new("/d/tsnet"), "devsandbox-mac", Path::new("/s/web-tailnet.sock"));
        assert_eq!(cmd.get_envs().count(), 0, "the sidecar inherits serve-web's environment, the auth key included");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["--dir", "/d/tsnet", "--hostname", "devsandbox-mac", "--socket", "/s/web-tailnet.sock"]);
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("sock/web-tailnet.sock"));
            let _ = std::fs::remove_file(self.0.join("sock/web-tailnet.lock"));
            let _ = std::fs::remove_dir(self.0.join("sock"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("dsv-sw-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn the_sidecars_socket_is_0600_in_a_private_dir_replacing_a_stale_one() {
        let scratch = scratch("sock");
        let dir = scratch.0.join("sock");
        let (listener, path, lock) = sidecar_listener(&dir, Duration::ZERO).unwrap();
        assert_eq!(path, dir.join(SIDECAR_SOCKET));
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700, "created private");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(dir.join(SIDECAR_LOCK)).unwrap().mode() & 0o777, 0o600);
        let held = sidecar_listener(&dir, Duration::ZERO).unwrap_err().to_string();
        assert!(held.contains("still held by another serve-web"), "{held}");
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok(), "the holder's socket left alone");
        lock.unlock().unwrap();
        drop((listener, lock));
        let (_listener, again, _lock) = sidecar_listener(&dir, Duration::ZERO).unwrap();
        assert!(std::os::unix::net::UnixStream::connect(&again).is_ok(), "the stale socket replaced");
    }

    #[test]
    fn a_socket_dir_others_can_enter_is_refused() {
        let scratch = scratch("open");
        let dir = scratch.0.join("sock");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = sidecar_listener(&dir, Duration::ZERO).unwrap_err().to_string();
        assert!(refused.contains("isn't a private dir"), "{refused}");
        assert!(!dir.join(SIDECAR_SOCKET).exists());
        assert!(!dir.join(SIDECAR_LOCK).exists(), "nothing written there");
    }

    #[test]
    fn a_second_serve_web_waits_for_the_lock_and_gets_it_once_released_else_gives_up() {
        let scratch = scratch("lock");
        let dir = scratch.0.join("sock");
        std::fs::create_dir(&dir).unwrap();
        let first = lock_sidecar(&dir, Duration::ZERO).unwrap();
        let started = Instant::now();
        let refused = lock_sidecar(&dir, Duration::from_millis(200)).unwrap_err().to_string();
        assert!(started.elapsed() >= Duration::from_millis(200), "{:?}", started.elapsed());
        assert!(refused.contains("web-tailnet.lock is still held by another serve-web"), "{refused}");
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || lock_sidecar(&dir, Duration::from_secs(10)).map(drop).map_err(|e| e.to_string()))
        };
        std::thread::sleep(Duration::from_millis(150));
        assert!(!waiter.is_finished(), "waits while the first holds it");
        drop(first);
        assert_eq!(waiter.join().unwrap(), Ok(()));
    }

    #[test]
    fn only_the_sidecars_pid_as_this_user_is_admitted() {
        let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(admits(std::process::id())(&ours));
        assert!(!admits(std::process::id() + 1)(&ours));
        assert!(!admits(1)(&ours));
    }
}
