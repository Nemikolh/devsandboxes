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
//! required with it and refused without, and also runs the Tailscale
//! sidecar, its node's connections admitted on a unix socket from its pid
//! alone and its status lines passed on after the banner; the sidecar's
//! exit is serve-web's. [`urls`] lists the addresses for `web.status`.
//!
//! Under `--exit-with-stdin` (the daemon's child) it exits when its stdin
//! ends: the daemon holds the other end, so its death, `SIGKILL` included,
//! takes the server, and the sidecar holding its stdin, with it.

use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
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
use crate::serve::tailscale::{self, Tailscale};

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
    let state = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))?.join("tsnet");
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
    let latest: Latest = Arc::default();
    if reach == WebReach::Tailscale {
        let tailscale = Tailscale::new(tailscale::system_cli(), tailscale::WHOIS_TIMEOUT);
        let node = latest.clone();
        app = app.with_whois(Arc::new(move |ip| tailscale.whois(ip))).with_node(Arc::new(move || ready_name(&node)));
    }
    let handler = Arc::new(app).handler();
    let _sidecar = match reach {
        WebReach::Tailscale if crate::devsbts::available() => Some(start_sidecar(handler.clone(), latest)?),
        WebReach::Tailscale => {
            eprintln!("the Tailscale sidecar isn't in this build: no tailnet node of its own");
            None
        }
        _ => None,
    };
    http::serve(listener, handler);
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
