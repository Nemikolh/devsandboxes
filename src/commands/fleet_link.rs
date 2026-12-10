//! `devsandbox fleet-link --peer <dialer>` (hidden): the dialed end of a link
//! `machine add` made on `<dialer>` ([`fleet_link_peer`], [`run_peer`];
//! docs/architecture/daemon/fleet.md, *Peer links*). Every stream the dialer
//! opens is handed to this host's daemon as a connection whose first line is
//! `link.attach {peer, channel, key, introduced_by}` ([`attach_stream`]), so
//! this host's trust table for the dialer applies to each. Right after the
//! `Hello`s both ends prove their member keys; this host's identity is read
//! once, at the start (no key or log, no link). The dialer is then announced
//! to the daemon as an inbound neighbor on a connection held for the link's
//! life ([`Announce`]); a `links.cycle` on it ends the link so the dialer
//! redials. This end follows the fleet's pinned build (`update::decide`): it
//! takes it from the authority or a peer, pushes it ([`push_build`]), or
//! links anyway saying why it is behind. While the pinned binary is on its
//! way nothing but it is served.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::devsbd::mux;
use crate::devsbd::proto::{caps, channel};
use crate::serve::client::{self, Conn};
use crate::serve::endpoint;
use crate::serve::fleet::follow::{Incoming, PUSH_WAIT};
use crate::serve::fleet::lent::Channel;
use crate::serve::fleet::transfer::Receivers;
use crate::serve::fleet::update::Decision;
use crate::serve::fleet::follow::Follow;
use crate::serve::fleet::identity::PublicKey;
use crate::serve::fleet::membership::{Pin, Stored};
use crate::serve::fleet::{self, agent, link, update};
use crate::serve::machines::check_name;

pub(crate) fn own_binary() -> io::Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    return Ok("/proc/self/exe".into());
    #[cfg(not(target_os = "linux"))]
    std::env::current_exe()
}

pub fn push_build(
    pin: Option<&Pin>,
    ours: &str,
    theirs: &str,
    authority: Authority,
    socket: PathBuf,
    builds: &Path,
) -> Option<std::thread::JoinHandle<Result<()>>> {
    let source = update::pushes(pin, ours, theirs, authority)?;
    let builds = builds.to_path_buf();
    let pushed = std::thread::Builder::new().name("fleet-push".into()).spawn(move || {
        let pushed = source.path(&builds).context("cannot locate the fleet's build").and_then(|b| update::push(&socket, &b));
        if let Err(e) = &pushed {
            eprintln!("fleet-link: cannot send the fleet's build to the peer: {e:#}");
        }
        pushed
    });
    pushed.ok()
}

pub const REANNOUNCE: Duration = Duration::from_millis(100);
const REANNOUNCE_MAX: Duration = Duration::from_secs(5);

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

pub struct PeerOptions {
    pub dir: PathBuf,
    pub hello: &'static str,
    pub daemon: Arc<dyn Fn() -> Result<Conn> + Send + Sync>,
    pub follow: Follow,
    pub reannounce: Duration,
    pub push_wait: Duration,
    pub member: PathBuf,
}

pub fn fleet_link_peer(peer: &str) -> Result<()> {
    check_name(peer)?;
    let dir = endpoint::socket_dir()?;
    endpoint::ensure_private_dir(&dir)?;
    let member = fleet::member::path()?;
    let this = fleet::member::load(&member)?.unwrap_or_default();
    let own = this.name_or(&crate::serve::machines::link::hostname()).ok();
    let daemon_dir = dir.clone();
    let opts = PeerOptions {
        dir: dir.clone(),
        hello: update::hello_for(&this.control_plane(), own.as_deref(), this.takes_dev_builds()),
        daemon: Arc::new(move || client::connect(&daemon_dir, "fleet-link").context("cannot reach this host's devsandbox serve")),
        follow: Follow {
            steps: Arc::new(update::Release { socket_dir: dir }),
            dev_builds: {
                let member = member.clone();
                Arc::new(move || fleet::member::load(&member).ok().flatten().is_some_and(|m| m.takes_dev_builds()))
            },
            builds: update::builds_dir(member.parent().unwrap_or(Path::new("."))),
        },
        reannounce: REANNOUNCE,
        push_wait: PUSH_WAIT,
        member: member.clone(),
    };
    run_peer(io::stdin(), io::stdout(), peer, opts)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Authority {
    pub ours: bool,
    pub theirs: bool,
}

impl Authority {
    pub fn of(log: &Stored, ours: &[PublicKey], theirs: &PublicKey) -> Authority {
        let Some(m) = log.log.membership() else {
            return Authority::default();
        };
        Authority { ours: ours.iter().any(|k| m.is_authority(k)), theirs: m.is_authority(theirs) }
    }
}

pub fn pinned(log: &Stored) -> Option<Pin> {
    log.log.membership()?.build.as_ref().map(|(_, pin)| pin.clone())
}

pub fn run_peer(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static, peer: &str, opts: PeerOptions) -> Result<()> {
    check_name(peer)?;
    let identity = fleet::proof::Identity::load(&opts.member, &crate::serve::machines::link::hostname())?;
    let (stored, own_keys) = (identity.stored.clone(), identity.public_keys());
    let dir = opts.dir.clone();
    let socket = endpoint::fleet_socket(&dir, peer);
    let serving_only_the_build = Arc::new(AtomicBool::new(false));
    let incoming = Arc::new(Incoming::default());
    let binary = Arc::new(incoming.receiver(Receivers::new(|m| eprintln!("{m}"))));
    let proven: Arc<OnceLock<fleet::proof::Proven>> = Arc::default();
    let attached = |ch: Channel| {
        let (dir, proven, serving_only_the_build) = (dir.clone(), Arc::clone(&proven), Arc::clone(&serving_only_the_build));
        move || if serving_only_the_build.load(Ordering::Relaxed) { None } else { attach_stream(&dir, ch, proven.get()?) }
    };
    let transfers = {
        let (attach, serving_only_the_build) = (attached(Channel::Transfer), Arc::clone(&serving_only_the_build));
        move || if serving_only_the_build.load(Ordering::Relaxed) { binary.accept() } else { attach() }
    };
    let serves = link::Serves::default()
        .with(channel::API, attached(Channel::Api))
        .with(channel::PTY, attached(Channel::Pty))
        .with(channel::TUNNEL, attached(Channel::Tunnel))
        .with(channel::AGENT, attached(Channel::Agent))
        .with(channel::ROUTE, attached(Channel::Route))
        .with(channel::ENDPOINT, attached(Channel::Endpoint))
        .with(channel::CRED, attached(Channel::Cred))
        .with(channel::TRANSFER, transfers);
    let outlet = Arc::new(link::Outlet::default());
    let over = Arc::new(AtomicBool::new(false));
    let spec = link::Spec { hello: opts.hello, ..fleet::LINK };
    let refused: Arc<Mutex<Option<String>>> = Arc::default();
    let mut wanted: Option<(String, [u8; 32])> = None;
    let mut update_lock = None;
    let mut held = None;
    let mut agent_thread = None;
    let auth = fleet::proof::Auth { identity, expect: peer.to_string(), log: |m| eprintln!("fleet-link: {m}") };
    let endpoint = link::Endpoint { socket: Some(&socket), serves, outlet: Some(&outlet), auth: Some(auth) };
    let end = link::opener_with(&spec, reader, writer, endpoint, |theirs| {
        let Some(p) = &theirs.proven else {
            bail!("{peer} proved no member key");
        };
        let _ = proven.set(fleet::proof::Proven { newer: None, ..p.clone() });
        if let Some(newer) = theirs.proven.as_ref().and_then(|p| p.newer.as_ref()) {
            adopt(&mut (opts.daemon)()?, newer).with_context(|| format!("cannot take {peer}'s newer membership entries"))?;
            eprintln!("fleet-link: took {peer}'s newer membership log ({})", newer.log.head());
            if let Some(why) = fleet::proof::control_plane_moved(spec.hello, newer) {
                bail!("{why}");
            }
        }
        update::same_fleet(peer, spec.hello, &theirs.hash).map_err(|why| anyhow!("{why}"))?;
        let log = p.newer.as_ref().unwrap_or(&stored);
        let authority = Authority::of(log, &own_keys, &p.key);
        let pin = pinned(log);
        let decision = update::decide(spec.hello, (opts.follow.dev_builds)(), authority, pin.as_ref(), &theirs.hash);
        let behind = update::Behind {
            here: decision.behind().map(str::to_string),
            peer: update::peer_behind(pin.as_ref(), spec.hello, &theirs.hash, authority),
        };
        let (decision, lock, busy) = update::under_lock(decision, &dir);
        if let Some(why) = busy {
            eprintln!("fleet-link: {why}");
        }
        update_lock = lock;
        match (decision, &pin) {
            (Decision::Same, _) => {}
            (Decision::Behind(why), _) => eprintln!("fleet-link: behind: {why}"),
            (Decision::Download { semver, sums_sha256 }, _) => {
                wanted = Some((semver.clone(), sums_sha256));
                bail!("the fleet's build is devsandbox {semver}: updating this one first");
            }
            (Decision::Receive, Some(pin)) => {
                let scratch = update::scratch_dir(&std::env::temp_dir()).context("cannot take the fleet's build")?;
                serving_only_the_build.store(true, Ordering::Relaxed);
                let hang_up = Arc::clone(&outlet);
                let seq = incoming.expect(pin.clone(), scratch, Some(Box::new(move || hang_up.hang_up())));
                incoming.watch(seq, opts.push_wait);
                eprintln!("fleet-link: the fleet's build is {pin}: receiving it from {peer}");
                return Ok(());
            }
            (Decision::Receive, None) => unreachable!("`decide` receives only a pin"),
        }
        let params = inbound_params(peer, &theirs.hash, &behind);
        let mut conn = (opts.daemon)()?;
        if let Err(why) = announce(&mut conn, &params)? {
            bail!("refused: {why}");
        }
        let on_end = {
            let (refused, outlet, peer) = (Arc::clone(&refused), Arc::clone(&outlet), peer.to_string());
            move |end: AnnounceEnd| {
                let why = match end {
                    AnnounceEnd::Refused(why) => format!("refused: {why}"),
                    AnnounceEnd::Cycled(Some(why)) => why,
                    AnnounceEnd::Cycled(None) => format!("this host's control plane changed: the link ends so {peer} redials it"),
                };
                eprintln!("fleet-link: {why}");
                *refused.lock().unwrap() = Some(why);
                outlet.hang_up();
            }
        };
        held = Some(Announce::hold(conn, params, Arc::clone(&opts.daemon), opts.reannounce, on_end));
        if theirs.caps & caps::AGENT != 0 {
            let (path, outlet, over) = (endpoint::link_agent_socket(&dir, peer), Arc::clone(&outlet), Arc::clone(&over));
            agent_thread = std::thread::Builder::new()
                .name("fleet-link-agent".into())
                .spawn(move || {
                    if let Err(e) = agent::serve(&path, &*outlet, &over, agent::PROBE) {
                        eprintln!("fleet-link: {e:#}");
                    }
                })
                .ok();
        }
        push_build(pin.as_ref(), spec.hello, &theirs.hash, authority, socket.clone(), &opts.follow.builds);
        Ok(())
    });
    over.store(true, Ordering::Relaxed);
    drop(held);
    if let Some(t) = agent_thread {
        let _ = t.join();
    }
    let steps = opts.follow.steps.as_ref();
    if let Some(want) = incoming.take() {
        let label = want.pin.to_string();
        let installed = match &want.received {
            Some(binary) => update::install_received(steps, binary, &want.pin),
            None => Err(anyhow!("{}", want.why.as_deref().unwrap_or("the link ended before the fleet's build arrived"))),
        };
        let _ = std::fs::remove_dir_all(&want.dir);
        installed.with_context(|| format!("update to {label} failed"))?;
        bail!("updated to devsandbox {label}, handing off: the link ends so {peer} redials it");
    }
    if let Some((version, sums_sha256)) = wanted {
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        update::update(steps, &version, &sums_sha256, os, arch, &std::env::temp_dir()).with_context(|| format!("update to {version} failed"))?;
        bail!("updated to devsandbox {version}, handing off: the link ends so {peer} redials it");
    }
    drop(update_lock);
    if let Some(why) = refused.lock().unwrap().take() {
        bail!("{why}");
    }
    end
}

fn inbound_params(peer: &str, theirs: &str, behind: &update::Behind) -> Value {
    json!({
        "peer": peer,
        "version": theirs,
        "control_plane": update::is_control_plane(theirs),
        "behind_here": behind.here,
        "behind": behind.peer,
    })
}

fn adopt(conn: &mut Conn, newer: &fleet::membership::Stored) -> Result<()> {
    let r = conn.call("membership.adopt", serde_json::to_value(newer.to_wire())?)?;
    match r.error {
        Some(e) => bail!("{}", e.message),
        None => Ok(()),
    }
}

pub const LINKS_CYCLE: &str = "links.cycle";

#[derive(Debug, PartialEq, Eq)]
pub enum AnnounceEnd {
    Refused(String),
    Cycled(Option<String>),
}

fn announce(conn: &mut Conn, params: &Value) -> Result<Result<(), String>> {
    let r = conn.call("links.inbound", params.clone())?;
    Ok(match r.error {
        Some(e) => Err(e.message),
        None => Ok(()),
    })
}

pub struct Announce {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Announce {
    fn hold(
        conn: Conn,
        params: Value,
        daemon: Arc<dyn Fn() -> Result<Conn> + Send + Sync>,
        first_wait: Duration,
        on_end: impl FnOnce(AnnounceEnd) + Send + 'static,
    ) -> Announce {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("fleet-link-announce".into())
            .spawn(move || {
                let mut conn = conn;
                loop {
                    while !stopping.load(Ordering::Relaxed) {
                        match conn.next_notification(Duration::from_millis(100)) {
                            Ok(Some(n)) if n.method == LINKS_CYCLE => {
                                let why = n.params.get("why").and_then(Value::as_str).map(str::to_string);
                                return on_end(AnnounceEnd::Cycled(why));
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    let mut wait = first_wait;
                    conn = loop {
                        if !sleep_unless(&stopping, wait) {
                            return;
                        }
                        wait = (wait * 2).min(REANNOUNCE_MAX);
                        match daemon().and_then(|mut c| Ok((announce(&mut c, &params)?, c))) {
                            Ok((Ok(()), c)) => break c,
                            Ok((Err(why), _)) => return on_end(AnnounceEnd::Refused(why)),
                            Err(e) => eprintln!("fleet-link: cannot announce the link again yet: {e:#}"),
                        }
                    };
                }
            })
            .ok();
        Announce { stop, thread }
    }
}

impl Drop for Announce {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn sleep_unless(stop: &AtomicBool, d: Duration) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(20)));
    }
    !stop.load(Ordering::Relaxed)
}

pub fn attach_stream(dir: &Path, channel: Channel, peer: &fleet::proof::Proven) -> Option<mux::Conn> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().ok()?;
    let params = attach_params(peer, channel);
    let dir = dir.to_path_buf();
    let spawned = std::thread::Builder::new().name("fleet-link-attach".into()).spawn(move || {
        let daemon = match attach(&dir, params) {
            Ok(daemon) => daemon,
            Err(e) => return eprintln!("fleet-link: cannot hand a {} stream to this host's devsandbox: {e:#}", channel.as_str()),
        };
        link::splice(ours, daemon.into());
    });
    spawned.ok()?;
    Some(theirs.into())
}

pub fn attach_params(peer: &fleet::proof::Proven, channel: Channel) -> Value {
    json!({ "peer": peer.name, "channel": channel.as_str(), "key": peer.key, "introduced_by": peer.introduced_by })
}

fn attach(dir: &Path, params: Value) -> Result<endpoint::Stream> {
    let mut stream = endpoint::connect(dir).context("cannot connect")?;
    stream.set_read_timeout(Some(ATTACH_TIMEOUT)).context("cannot set a read timeout")?;
    let line = json!({ "id": 0, "method": "link.attach", "params": params });
    stream.write_all(format!("{line}\n").as_bytes()).context("cannot send link.attach")?;
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = match stream.read(&mut byte) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            n => n.context("no link.attach answer")?,
        };
        match n {
            0 => bail!("the daemon closed the connection before answering link.attach"),
            _ if byte[0] == b'\n' => break,
            _ if answer.len() as u64 >= crate::serve::proto::MAX_LINE => bail!("link.attach's answer is too long"),
            _ => answer.push(byte[0]),
        }
    }
    let answer: Value = serde_json::from_slice(&answer).context("bad link.attach answer")?;
    if let Some(e) = answer.get("error").filter(|e| !e.is_null()) {
        bail!("link.attach refused: {}", e.get("message").and_then(Value::as_str).unwrap_or("?"));
    }
    stream.set_read_timeout(None).context("cannot clear the read timeout")?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::*;
    use crate::serve::daemon::tests::{opts, scratch, spawn_daemon};
    use crate::serve::daemon::Exit;
    use crate::serve::fleet::membership_api::test_support;
    use crate::serve::fleet::proof::{Auth, Identity};
    use crate::serve::machines::{self, Entry, ssh};
    use crate::serve::proto::{HelloResult, Version};

    fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stream_at(dir: &Path) -> endpoint::Stream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut stream) = endpoint::connect(dir) {
                match client::hello(&mut stream, &Version { semver: "0.0.0".into(), build: 0 }, "test").unwrap() {
                    client::Hello::Ready(_) => return stream,
                    other => panic!("{other:?}"),
                }
            }
            assert!(Instant::now() < deadline, "daemon never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn conn_at(dir: &Path) -> Conn {
        let reply = HelloResult { version: "0.0.0".into(), build: 0, protocol: 1, handoff: false };
        Conn::new(stream_at(dir), reply).unwrap()
    }

    fn peer_daemon(base: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf, crate::serve::daemon::Options) {
        let (dir, data, own) = (base.join(name), base.join(format!("{name}-data")), base.join(format!("{name}-own")));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        let own = std::fs::canonicalize(own).unwrap();
        let state = data.join("state.toml");
        std::fs::write(
            &state,
            format!(
                "[instance.w]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-w\"\nfolder = \"/w\"\n\
                 workspace = \"/w\"\ncreated_unix = 1\nconfig_dir = {:?}\n",
                own.to_str().unwrap()
            ),
        )
        .unwrap();
        let mut o = opts(1, 60_000);
        o.state = Some(state);
        o.member = Some(data.join("member.toml"));
        o.machines = Some(data.join("machines.toml"));
        o.home = Some(base.join(format!("{name}-home")));
        (dir, std::fs::canonicalize(&data).unwrap(), own, o)
    }

    fn tagged(tag: &'static [u8]) -> impl Fn() -> Option<crate::devsbd::mux::Conn> + Send + Sync + 'static {
        move || {
            let (mut ours, theirs) = UnixStream::pair().ok()?;
            std::thread::spawn(move || {
                let _ = ours.write_all(tag);
            });
            Some(theirs.into())
        }
    }

    fn fleet(k_member: &Path, l_member: &Path) -> (crate::serve::fleet::membership::Stored, Identity) {
        for m in [k_member, l_member] {
            std::fs::create_dir_all(m.parent().unwrap()).unwrap();
        }
        let stored = test_support::fleet_of("K", &[("K", k_member), ("L", l_member)]);
        (stored, Identity::load(l_member, "L").unwrap())
    }

    fn ids(base: &Path) -> (PathBuf, Identity) {
        let k = base.join("k-id/member.toml");
        let (_, l) = fleet(&k, &base.join("l-id/member.toml"));
        (k, l)
    }

    fn fake_dialer(io: UnixStream, hello: &'static str, identity: Identity, daemon: PathBuf, outlet: Arc<link::Outlet>) -> std::thread::JoinHandle<link::End> {
        let (r, w) = (io.try_clone().unwrap(), io);
        std::thread::spawn(move || {
            let proven: Arc<OnceLock<fleet::proof::Proven>> = Arc::default();
            let k = Arc::clone(&proven);
            let serves = link::Serves::default()
                .with(channel::API, move || attach_stream(&daemon, Channel::Api, k.get()?))
                .with(channel::PTY, tagged(b"dialer pty"));
            let spec = link::Spec { hello, ..fleet::LINK };
            let auth = Auth { identity, expect: "K".into(), log: |_| {} };
            let endpoint = link::Endpoint { serves, outlet: Some(&outlet), auth: Some(auth), ..link::Endpoint::default() };
            let ready = |peer: &link::Ready| {
                let _ = proven.set(peer.proven.clone().ok_or_else(|| "K proved no key".to_string())?);
                Ok(())
            };
            link::answerer_with(&spec, r, w, endpoint, ready, || {})
        })
    }

    fn peer_link(io: UnixStream, dir: PathBuf, member: PathBuf, steps: Arc<dyn update::Steps>) -> std::thread::JoinHandle<Result<()>> {
        peer_link_saying(io, dir, member, steps, update::hello_of(false, None, true))
    }

    fn peer_link_saying(
        io: UnixStream,
        dir: PathBuf,
        member: PathBuf,
        steps: Arc<dyn update::Steps>,
        hello: &'static str,
    ) -> std::thread::JoinHandle<Result<()>> {
        let (r, w) = (io.try_clone().unwrap(), io);
        let daemon_dir = dir.clone();
        let opts = PeerOptions {
            dir,
            hello,
            daemon: Arc::new(move || Ok(conn_at(&daemon_dir))),
            follow: Follow { steps, dev_builds: Arc::new(|| true), builds: update::builds_dir(member.parent().unwrap()) },
            reannounce: Duration::from_millis(20),
            push_wait: Duration::from_secs(5),
            member,
        };
        std::thread::spawn(move || run_peer(r, w, "L", opts))
    }

    #[test]
    fn an_attach_carries_the_proven_key_and_introducer() {
        use crate::serve::fleet::identity::{Signer, SigningKey};
        use crate::serve::fleet::lent;
        let key = SigningKey::from_seed([3; 32]).public_key();
        let proven = fleet::proof::Proven { name: "pi".into(), key, introduced_by: Some("lap".into()), newer: None };
        let got = lent::attach_params(&attach_params(&proven, Channel::Pty)).unwrap();
        assert_eq!(got, lent::Attach { name: "pi".into(), channel: Channel::Pty, key, introduced_by: Some("lap".into()) });
        let member = fleet::proof::Proven { introduced_by: None, ..proven };
        assert_eq!(lent::attach_params(&attach_params(&member, Channel::Api)).unwrap().introduced_by, None);
    }

    fn machine_rows(dir: &Path) -> Vec<Value> {
        let rows = conn_at(dir).call("machines.list", Value::Null).unwrap().result.unwrap();
        rows.as_array().unwrap().clone()
    }

    fn inbound_row(dir: &Path) -> Option<Value> {
        machine_rows(dir).into_iter().find(|r| r["kind"] == "inbound")
    }

    #[test]
    fn a_peer_link_announces_its_dialer_and_hands_its_streams_to_the_daemon() {
        let base = scratch("peer-e2e");
        let (k_dir, k_data, k_own, k_opts) = peer_daemon(&base, "k");
        let (l_dir, l_data, l_own, l_opts) = peer_daemon(&base, "l");
        let k_member = k_opts.member.clone().unwrap();
        let (_, l_id) = fleet(&k_member, l_opts.member.as_ref().unwrap());
        let daemons = [spawn_daemon(&k_dir, k_opts), spawn_daemon(&l_dir, l_opts)];
        drop((conn_at(&k_dir), conn_at(&l_dir)));

        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let outlet = Arc::new(link::Outlet::default());
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, l_dir.clone(), Arc::clone(&outlet));
        let k_end = peer_link(k_io.try_clone().unwrap(), k_dir.clone(), k_member, Arc::new(update::tests::Fake::default()));
        let l_fleet = l_data.join("fleet/K");
        let want = json!([l_own, l_fleet]);
        wait_for(|| inbound_row(&k_dir).is_some_and(|r| r["roots"] == want && r["state"] == "connected"), "L listed with its roots");
        let row = inbound_row(&k_dir).unwrap();
        assert_eq!((&row["name"], &row["target"], &row["state"]), (&json!("L"), &Value::Null, &json!("connected")));
        assert_eq!(row["version"], "0.6.0");
        let socket = endpoint::fleet_socket(&k_dir, "L");
        assert!(socket.exists(), "{}", socket.display());
        assert!(!endpoint::link_agent_socket(&k_dir, "L").exists(), "the dialer serves no AGENT");

        let mut k = conn_at(&k_dir);
        let key = crate::serve::fleet::identity::Signer::public_key(&crate::serve::fleet::identity::SigningKey::from_seed([9; 32]));
        let add = json!({"control_plane": false, "target": "me@l", "name": "L", "key": key});
        let e = k.call("machines.add", add).unwrap().error.unwrap();
        assert!(e.code == "denied" && e.message.contains("inbound neighbor"), "{e:?}");

        wait_for(|| outlet.is_up(), "the dialer's outlet is up");
        let crate::devsbd::mux::Conn::Unix(stream) = outlet.open(channel::API).unwrap() else { panic!("a socket pair") };
        let duplex = ssh::Duplex::socket(stream.into());
        let mut api = crate::serve::machines::link::handshake("K", duplex, Duration::from_secs(5), crate::serve::machines::link::Over::Link).unwrap();
        let cfg = k_data.join("fleet/L/cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let code = |c: &mut Conn, m: &str, p: Value| c.call(m, p).unwrap().error.map(|e| e.code);
        assert_eq!(code(&mut api.conn, "instances.list", json!({"dir": cfg})), None, "under L's fleet root");
        assert_eq!(code(&mut api.conn, "instances.list", json!({"dir": k_own})), None, "K's own root");
        assert_eq!(code(&mut api.conn, "instances.list", json!({"dir": base})), Some("denied".into()));
        assert_eq!(code(&mut api.conn, "member.get", json!({})), Some("denied".into()));
        assert_eq!(code(&mut api.conn, "links.inbound", json!({"peer": "x", "version": "v"})), Some("denied".into()));
        drop(api);

        let mut got = Vec::new();
        link::connect(&socket, channel::PTY).unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(got, b"dialer pty");

        k_io.shutdown(Shutdown::Both).unwrap();
        k_end.join().unwrap().unwrap();
        assert!(!endpoint::fleet_socket(&k_dir, "L").exists());
        wait_for(|| inbound_row(&k_dir).is_none(), "L no longer listed");
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        drop(k);
        for (dir, daemon) in [&k_dir, &l_dir].into_iter().zip(daemons) {
            assert!(conn_at(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_dialer_named_like_a_registry_entry_is_refused() {
        let base = scratch("peer-clash");
        let (k_dir, k_data, _, k_opts) = peer_daemon(&base, "k");
        machines::update(&k_data.join("machines.toml"), |e| e.push(Entry::ssh("L", "me@l"))).unwrap();
        let k_member = k_opts.member.clone().unwrap();
        let (_, l_id) = fleet(&k_member, &base.join("l-id/member.toml"));
        let daemon = spawn_daemon(&k_dir, k_opts);
        drop(conn_at(&k_dir));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, base.join("nowhere"), Arc::default());
        let err = peer_link(k_io, k_dir.clone(), k_member, Arc::new(update::tests::Fake::default())).join().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("refused: `L` is already a machine here (me@l)"), "{err:#}");
        assert!(!endpoint::fleet_socket(&k_dir, "L").exists());
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        let rows = machine_rows(&k_dir);
        assert_eq!((rows.len(), &rows[0]["kind"]), (1, &json!("ssh")));
        assert!(conn_at(&k_dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_neighbor_is_announced_again_to_the_next_daemon() {
        let base = scratch("peer-again");
        let (k_dir, _, _, k_opts) = peer_daemon(&base, "k");
        let (l_dir, _, _, l_opts) = peer_daemon(&base, "l");
        let again = crate::serve::daemon::Options { machines: k_opts.machines.clone(), state: k_opts.state.clone(), member: k_opts.member.clone(), ..opts(2, 60_000) };
        let k_member = k_opts.member.clone().unwrap();
        let (_, l_id) = fleet(&k_member, l_opts.member.as_ref().unwrap());
        let first = spawn_daemon(&k_dir, k_opts);
        let l_daemon = spawn_daemon(&l_dir, l_opts);
        drop((conn_at(&k_dir), conn_at(&l_dir)));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, l_dir.clone(), Arc::default());
        let k_end = peer_link(k_io.try_clone().unwrap(), k_dir.clone(), k_member, Arc::new(update::tests::Fake::default()));
        wait_for(|| inbound_row(&k_dir).is_some(), "L listed");
        assert!(conn_at(&k_dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(first.join().unwrap().unwrap(), Exit::Shutdown);
        let second = spawn_daemon(&k_dir, again);
        wait_for(|| endpoint::connect(&k_dir).is_ok() && inbound_row(&k_dir).is_some(), "L announced again");
        assert!(endpoint::fleet_socket(&k_dir, "L").exists(), "the link stayed up");
        k_io.shutdown(Shutdown::Both).unwrap();
        k_end.join().unwrap().unwrap();
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        for (dir, daemon) in [(&k_dir, second), (&l_dir, l_daemon)] {
            assert!(conn_at(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_control_plane_change_on_the_dialed_host_ends_the_link() {
        use crate::serve::fleet::membership::Op;
        let base = scratch("peer-cycle");
        let (k_dir, _, _, k_opts) = peer_daemon(&base, "k");
        let k_member = k_opts.member.clone().unwrap();
        let (l_dir, _, _, l_opts) = peer_daemon(&base, "l");
        let (mut k_fleet, l_id) = fleet(&k_member, l_opts.member.as_ref().unwrap());
        k_fleet.log.append(Op::ControlPlane { name: "L".into() }, "K", &test_support::key_of(&k_member)).unwrap();
        let daemons = [spawn_daemon(&k_dir, k_opts), spawn_daemon(&l_dir, l_opts)];
        drop((conn_at(&k_dir), conn_at(&l_dir)));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, l_dir.clone(), Arc::default());
        let k_end = peer_link(k_io.try_clone().unwrap(), k_dir.clone(), k_member, Arc::new(update::tests::Fake::default()));
        wait_for(|| inbound_row(&k_dir).is_some(), "L listed");
        let adopt = serde_json::to_value(k_fleet.to_wire()).unwrap();
        assert!(conn_at(&k_dir).call("membership.adopt", adopt).unwrap().error.is_none());
        let err = k_end.join().unwrap().unwrap_err();
        assert_eq!(format!("{err:#}"), "this host's control plane changed: the link ends so L redials it");
        k_io.shutdown(Shutdown::Both).unwrap();
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        wait_for(|| inbound_row(&k_dir).is_none(), "L no longer listed");
        for (dir, daemon) in [&k_dir, &l_dir].into_iter().zip(daemons) {
            assert!(conn_at(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_dialed_end_behind_takes_the_dialers_entries() {
        use crate::serve::fleet::member::{self, ControlPlane};
        use crate::serve::fleet::membership::Op;
        let base = scratch("peer-behind");
        let (k_dir, _, _, k_opts) = peer_daemon(&base, "k");
        let k_member = k_opts.member.clone().unwrap();
        let (mut ahead, mut l_id) = fleet(&k_member, &base.join("l-id/member.toml"));
        ahead.log.append(Op::ControlPlane { name: "L".into() }, "K", &test_support::key_of(&k_member)).unwrap();
        l_id.stored = ahead.clone();
        let daemon = spawn_daemon(&k_dir, k_opts);
        drop(conn_at(&k_dir));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, base.join("nowhere"), Arc::default());
        let err = peer_link(k_io, k_dir.clone(), k_member.clone(), Arc::new(update::tests::Fake::default())).join().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("the fleet's control plane is now `L`"), "{err:#}");
        assert_eq!(test_support::read(&k_member).unwrap(), ahead, "K took L's entries");
        assert_eq!(member::load(&k_member).unwrap().unwrap().control_plane(), ControlPlane::Other("L".into()));
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        assert!(inbound_row(&k_dir).is_none(), "nothing announced");
        assert!(conn_at(&k_dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_dialer_proving_another_key_is_refused() {
        let base = scratch("peer-wrong-key");
        std::fs::create_dir_all(&base).unwrap();
        let (k_member, mut l_id) = ids(&base);
        l_id.key = crate::serve::fleet::identity::SigningKey::from_seed([7; 32]);
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(false, None, false), l_id, base.join("nowhere"), Arc::default());
        let err = peer_link(k_io, base.clone(), k_member, Arc::new(update::tests::Fake::default())).join().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("`L` proved key"), "{err:#}");
        assert!(matches!(dialer.join().unwrap(), link::End::Refused(why) if why.contains("`K` refused the link")));
        assert!(!endpoint::fleet_socket(&base, "L").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_dialer_in_another_fleet_is_refused() {
        let base = scratch("peer-two-fleets");
        std::fs::create_dir_all(&base).unwrap();
        let (k_member, l_id) = ids(&base);
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, update::hello_of(true, Some("lap"), false), l_id, base.join("nowhere"), Arc::default());
        let k_end = peer_link_saying(k_io.try_clone().unwrap(), base.clone(), k_member, Arc::new(update::tests::Fake::default()), update::hello_of(false, Some("box"), false));
        let err = k_end.join().unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("`L` is in `lap`'s fleet, this host in `box`'s"), "{err:#}");
        k_io.shutdown(Shutdown::Both).unwrap();
        let _ = dialer.join().unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_authority_is_whoever_the_newest_log_names() {
        use crate::serve::fleet::identity::{Signer, SigningKey};
        let (a, c, m) = (SigningKey::from_seed([1; 32]), SigningKey::from_seed([2; 32]), SigningKey::from_seed([3; 32]));
        let (a_pub, c_pub, m_pub) = (a.public_key(), c.public_key(), m.public_key());
        let log = test_support::fleet("A", &a, "C", &[("C", c_pub), ("M", m_pub)]);
        assert_eq!(Authority::of(&log, &[a_pub], &c_pub), Authority { ours: true, theirs: false }, "the authority dials the control plane");
        assert_eq!(Authority::of(&log, &[c_pub], &a_pub), Authority { ours: false, theirs: true }, "the control plane dialed by the authority");
        assert_eq!(Authority::of(&log, &[m_pub], &c_pub), Authority::default(), "an ordinary member");
        assert!(Authority::of(&log, &[m_pub, a_pub], &c_pub).ours, "a pending rotation's next key");
        assert_eq!(Authority::of(&Stored::default(), &[a_pub], &c_pub), Authority::default(), "no fleet's log");
    }

    fn update_lock_is_let_go_despite_a_forked_child_holding_its_fd(base: &Path) -> bool {
        (0..100).any(|_| update::lock_update(base).unwrap().is_some() || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            false
        })
    }

    fn pinned_fleet(members: &[(&str, &Path)], pin: Pin) -> Stored {
        use crate::serve::fleet::membership::Op;
        for (_, m) in members {
            std::fs::create_dir_all(m.parent().unwrap()).unwrap();
        }
        let mut stored = test_support::fleet_of("L", members);
        let (authority, toml) = members[0];
        stored.log.append(Op::Build { version: 1, pin }, authority, &test_support::key_of(toml)).unwrap();
        for (_, m) in members {
            test_support::write(m, &stored);
        }
        stored
    }

    fn saying(build: &str, sha: &str) -> &'static str {
        Box::leak(format!("{build} {} control_plane L {sha} nodev", update::PLATFORM).into_boxed_str())
    }

    #[test]
    fn a_member_follows_a_published_pin() {
        let base = scratch("peer-follow");
        std::fs::create_dir_all(&base).unwrap();
        let (k_member, l_member) = (base.join("k-id/member.toml"), base.join("l-id/member.toml"));
        let pin = Pin::Published { semver: "9.9.9".into(), sums_sha256: update::tests::sums_sha256("9.9.9") };
        pinned_fleet(&[("L", &l_member), ("K", &k_member)], pin);
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, saying("9.9.9 abc published", "-"), Identity::load(&l_member, "L").unwrap(), base.join("nowhere"), Arc::default());
        let fake = Arc::new(update::tests::Fake::building(&format!("9.9.9 abc published {}", update::PLATFORM)));
        let err = peer_link(k_io, base.clone(), k_member, fake.clone()).join().unwrap().unwrap_err();
        assert!(format!("{err:#}").starts_with("updated to devsandbox 9.9.9, handing off"), "{err:#}");
        assert!(fake.calls().first().is_some_and(|c| c.starts_with("fetch https://") && c.contains("v9.9.9")), "{:?}", fake.calls());
        assert_eq!(fake.calls().last().map(String::as_str), Some("handoff "));
        assert!(!endpoint::fleet_socket(&base, "L").exists());
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        assert!(update_lock_is_let_go_despite_a_forked_child_holding_its_fd(&base), "the update lock is let go");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn take_a_pushed_dev_build(tag: &str, l_authority: bool, l_sha: &str, sent: &'static [u8]) -> (String, Vec<String>) {
        use crate::serve::fleet::transfer::{self, Header};
        let base = scratch(tag);
        std::fs::create_dir_all(&base).unwrap();
        let (k_member, l_member, a_member) = (base.join("k-id/member.toml"), base.join("l-id/member.toml"), base.join("a-id/member.toml"));
        let semver = env!("CARGO_PKG_VERSION");
        let sha256 = <sha2::Sha256 as sha2::Digest>::digest(b"new build").into();
        let pin = Pin::Dev { semver: semver.into(), git: "zzz".into(), platform: update::PLATFORM.into(), sha256 };
        if l_authority {
            pinned_fleet(&[("L", &l_member), ("K", &k_member)], pin);
        } else {
            pinned_fleet(&[("A", &a_member), ("L", &l_member), ("K", &k_member)], pin);
        }
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let outlet = Arc::new(link::Outlet::default());
        let hello = saying(&format!("{semver} zzz dev"), l_sha);
        let dialer = fake_dialer(dialer_io, hello, Identity::load(&l_member, "L").unwrap(), base.join("nowhere"), Arc::clone(&outlet));
        let fake = Arc::new(update::tests::Fake::building(&format!("{semver} zzz dev {}", update::PLATFORM)));
        let k_end = peer_link(k_io.try_clone().unwrap(), base.clone(), k_member, fake.clone());
        wait_for(|| outlet.is_up(), "the link is up");
        let api = outlet.open(channel::API).unwrap();
        let crate::devsbd::mux::Conn::Unix(mut api) = api else { panic!("a socket pair") };
        api.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut got = Vec::new();
        api.read_to_end(&mut got).unwrap();
        assert!(got.is_empty(), "refused");
        let (size, sha256) = transfer::digest(sent).unwrap();
        let header = Header { kind: update::BINARY_KIND.into(), name: "devsandbox".into(), size, sha256, to: None, repo: None, refs: None };
        transfer::send(outlet.open(channel::TRANSFER).unwrap(), &header, sent).unwrap();
        let err = format!("{:#}", k_end.join().unwrap().unwrap_err());
        k_io.shutdown(Shutdown::Both).unwrap();
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        let _ = std::fs::remove_dir_all(&base);
        (err, fake.calls())
    }

    #[test]
    fn a_member_takes_the_pinned_dev_build_from_the_authority() {
        let (err, calls) = take_a_pushed_dev_build("peer-dev", true, "-", b"new build");
        assert!(err.starts_with("updated to devsandbox dev "), "{err}");
        assert_eq!(calls, ["build received", "install /dest/devsandbox", "build dest", "handoff "]);
    }

    #[test]
    fn a_member_takes_the_pinned_dev_build_from_a_peer_that_has_it() {
        let has = update::sha_word(&<sha2::Sha256 as sha2::Digest>::digest(b"new build").into());
        let (err, calls) = take_a_pushed_dev_build("peer-dev-has", false, &has, b"new build");
        assert!(err.starts_with("updated to devsandbox dev "), "{err}");
        assert_eq!(calls.len(), 4, "{calls:?}");
    }

    #[test]
    fn a_pushed_binary_that_isnt_the_pin_is_never_run() {
        let (err, calls) = take_a_pushed_dev_build("peer-dev-evil", true, "-", b"other build");
        assert!(err.contains("update to dev ") && err.contains("failed: the received binary's sha256 is "), "{err}");
        assert!(calls.is_empty(), "never run: {calls:?}");
    }

    #[test]
    fn a_member_doesnt_receive_from_a_peer_without_the_pin() {
        let base = scratch("peer-dev-lacks");
        let (k_dir, _, _, k_opts) = peer_daemon(&base, "k");
        let k_member = k_opts.member.clone().unwrap();
        let (l_member, a_member) = (base.join("l-id/member.toml"), base.join("a-id/member.toml"));
        let pin = Pin::Dev { semver: "9.9.9".into(), git: "zzz".into(), platform: update::PLATFORM.into(), sha256: [7; 32] };
        pinned_fleet(&[("A", &a_member), ("L", &l_member), ("K", &k_member)], pin);
        let daemon = spawn_daemon(&k_dir, k_opts);
        drop(conn_at(&k_dir));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, saying("9.9.8 yyy dev", "1111111111111111"), Identity::load(&l_member, "L").unwrap(), base.join("nowhere"), Arc::default());
        let fake = Arc::new(update::tests::Fake::default());
        let k_end = peer_link(k_io.try_clone().unwrap(), k_dir.clone(), k_member, fake.clone());
        wait_for(|| inbound_row(&k_dir).is_some(), "L listed: the link is served");
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        k_io.shutdown(Shutdown::Both).unwrap();
        k_end.join().unwrap().unwrap();
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        assert!(conn_at(&k_dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_link_where_both_ends_are_behind_is_up_and_says_so() {
        let base = scratch("peer-behind-pin");
        let (k_dir, _, _, k_opts) = peer_daemon(&base, "k");
        let (l_dir, _, _, l_opts) = peer_daemon(&base, "l");
        let (k_member, l_member) = (k_opts.member.clone().unwrap(), l_opts.member.clone().unwrap());
        let a_member = base.join("a-id/member.toml");
        let pin = Pin::Dev { semver: "9.9.9".into(), git: "zzz".into(), platform: "other/os".into(), sha256: [7; 32] };
        pinned_fleet(&[("A", &a_member), ("L", &l_member), ("K", &k_member)], pin.clone());
        let daemons = [spawn_daemon(&k_dir, k_opts), spawn_daemon(&l_dir, l_opts)];
        drop((conn_at(&k_dir), conn_at(&l_dir)));
        let (dialer_io, k_io) = UnixStream::pair().unwrap();
        let dialer = fake_dialer(dialer_io, saying("9.9.8 yyy dev", "1111111111111111"), Identity::load(&l_member, "L").unwrap(), l_dir.clone(), Arc::default());
        let fake = Arc::new(update::tests::Fake::default());
        let k_end = peer_link(k_io.try_clone().unwrap(), k_dir.clone(), k_member, fake.clone());
        wait_for(|| inbound_row(&k_dir).is_some_and(|r| r["state"] == "connected"), "L connected");
        let row = inbound_row(&k_dir).unwrap();
        let why = format!("dev build: can't run on {} (the fleet's build is {pin})", update::PLATFORM);
        assert_eq!((&row["behind"], &row["behind_here"]), (&json!(why), &json!(why)), "{row}");
        crate::serve::dts::assert_matches("MachineRow", &row);
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        k_io.shutdown(Shutdown::Both).unwrap();
        k_end.join().unwrap().unwrap();
        assert!(matches!(dialer.join().unwrap(), link::End::Closed));
        for (dir, daemon) in [&k_dir, &l_dir].into_iter().zip(daemons) {
            assert!(conn_at(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_announce_says_who_is_behind() {
        let behind = update::Behind { here: Some("mine".into()), peer: None };
        let p = inbound_params("L", "0.9.0 a dev linux/x86_64 control_plane L - nodev", &behind);
        assert_eq!(p, json!({"peer": "L", "version": "0.9.0 a dev linux/x86_64 control_plane L - nodev", "control_plane": true, "behind_here": "mine", "behind": null}));
    }
}
