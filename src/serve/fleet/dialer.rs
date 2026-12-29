//! The dialer's half of a peer link (docs/architecture/daemon/fleet.md,
//! *Peer links*; docs/architecture/daemon/machines.md, *ssh*): how this
//! host's daemon carries the link to one of its ssh machines
//! ([`Dialer::hold`], the `machines::service::Hold` of every ssh entry).
//! [`Open`] runs on the link's read thread, so it must return fast.
//!
//! Every stream the machine opens is served by this daemon under this
//! host's trust table for it, with its fleet root `fleet/<entry>/`. [`dial`]
//! reaches a machine only through its `fleet-<entry>.sock`, never a route
//! socket: that connection is the machine's link state, which this host's
//! link report says as a direct link.
//!
//! No identity, no dial: the machine must prove the key its entry's name
//! has in the membership log or a held introduction, and one naming another
//! control plane is refused. Versions follow the fleet's pinned build
//! before anything is served, and following ends the ssh first: nothing is
//! served while the binary changes. The link's socket is bound newest
//! binder wins, so after a version handoff the next daemon's links take it
//! over.

use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};

use super::follow::{self, Incoming, PUSH_WAIT};
use super::membership::Stored;
use super::proof::{self, Identity, Proven};
use super::lent::Channel;
use super::transfer::Receivers;
use super::transport::Transport;
use super::update::{self, Decision};
use super::follow::Follow;
use super::{LINK, link};
use crate::commands::fleet_link;
use crate::devsbd::mux::Conn;
use crate::devsbd::proto::channel;
use crate::serve::endpoint;
use crate::serve::machines::service::Held;
use crate::serve::machines::ssh::{Dial, Duplex, RouteDial};
use crate::serve::machines::{Entry, check_name};

pub type Open = Arc<dyn Fn(&Proven, Channel) -> Option<Conn> + Send + Sync>;

pub fn link_args(member: &str) -> Result<Vec<String>> {
    check_name(member)?;
    Ok(["fleet-link", "--peer", member].map(String::from).to_vec())
}

pub fn dial(socket_dir: PathBuf) -> Dial {
    Arc::new(move |entry: &Entry| {
        let path = endpoint::fleet_socket(&socket_dir, &entry.name);
        let stream =
            link::connect(&path, channel::API).map_err(|e| anyhow::anyhow!("its link isn't up ({}: {e})", path.display()))?;
        Ok(Duplex::socket(stream))
    })
}

pub fn routed(socket_dir: PathBuf) -> RouteDial {
    Arc::new(move |name: &str| {
        let stream = super::route::connect(&socket_dir, name, channel::API).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Duplex::socket(stream))
    })
}

pub struct Dialer {
    pub transport: Transport,
    pub dir: PathBuf,
    pub member: Arc<dyn Fn() -> Result<String> + Send + Sync>,
    pub open: Open,
    pub hello: Arc<dyn Fn() -> &'static str + Send + Sync>,
    pub follow: Follow,
    pub handshake: Duration,
    pub log: fn(&str),
    pub identity: Arc<dyn Fn() -> Result<Identity> + Send + Sync>,
    pub adopt: Arc<dyn Fn(&Stored) -> Result<(), String> + Send + Sync>,
    pub linked: Arc<dyn Fn(&str, &str) + Send + Sync>,
}

impl Dialer {
    pub fn hold(&self, entry: &Entry, held: &Held) -> String {
        let Some(target) = entry.target() else {
            return format!("{} has no ssh target", entry.name);
        };
        let args = match (self.member)().and_then(|m| link_args(&m)) {
            Ok(args) => args,
            Err(e) => return format!("cannot name this host for the link: {e:#}"),
        };
        let identity = match (self.identity)() {
            Ok(identity) => identity,
            Err(e) => return format!("{e:#}"),
        };
        let mut duplex = match self.transport.dial(target, entry.command(), &args) {
            Ok(duplex) => duplex,
            Err(e) => return format!("{e:#}"),
        };
        let clones = (duplex.stream.try_clone(), duplex.stream.try_clone(), duplex.stream.try_clone());
        let (Ok(reader), Ok(writer), Ok(killer)) = clones else {
            return "cannot clone the link's socket".into();
        };
        if !held.hold(duplex.stream.try_clone().ok()) {
            return "stopping".into();
        }
        let _ = duplex.stream.set_read_timeout(Some(self.handshake));
        let end = self.answer(entry, identity, &duplex, reader, writer, killer, held);
        let why = match end {
            Ended::Link(end) => end_why(end, &duplex),
            Ended::Follow(follow, lock) => {
                duplex.peer.close();
                if held.stopped() {
                    return "stopping".into();
                }
                let why = self.follow(&entry.name, follow, &duplex, held);
                drop(lock);
                why
            }
        };
        duplex.peer.close();
        why
    }

    #[allow(clippy::too_many_arguments, reason = "one answered dial: the entry, identity, duplex, its three streams and the hold")]
    fn answer(
        &self,
        entry: &Entry,
        identity: Identity,
        duplex: &Duplex,
        reader: endpoint::Stream,
        writer: endpoint::Stream,
        killer: endpoint::Stream,
        held: &Held,
    ) -> Ended {
        let name = entry.name.as_str();
        let dir = &self.dir;
        let socket = endpoint::fleet_socket(dir, name);
        let receiving = AtomicBool::new(false);
        let incoming = Arc::new(Incoming::default());
        let binary = Arc::new(incoming.receiver(Receivers::new(self.log)));
        let proven: OnceLock<Proven> = OnceLock::new();
        let served = |ch: Channel| {
            let (receiving, proven) = (&receiving, &proven);
            move || if receiving.load(Ordering::Relaxed) { None } else { (self.open)(proven.get()?, ch) }
        };
        let transfers = {
            let (attach, receiving, binary) = (served(Channel::Transfer), &receiving, &binary);
            move || if receiving.load(Ordering::Relaxed) { binary.accept() } else { attach() }
        };
        let serves = link::Serves::default()
            .with(channel::API, served(Channel::Api))
            .with(channel::PTY, served(Channel::Pty))
            .with(channel::TUNNEL, served(Channel::Tunnel))
            .with(channel::AGENT, served(Channel::Agent))
            .with(channel::ROUTE, served(Channel::Route))
            .with(channel::ENDPOINT, served(Channel::Endpoint))
            .with(channel::CRED, served(Channel::Cred))
            .with(channel::TRANSFER, transfers);
        let ours = (self.hello)();
        let spec = link::Spec { hello: ours, ..LINK };
        let wanted: Mutex<Option<(String, [u8; 32])>> = Mutex::new(None);
        let update_lock: Mutex<Option<std::fs::File>> = Mutex::new(None);
        let mut end_link = duplex.stream.try_clone().ok().map(follow::shutting);
        let (stored, own_keys) = (identity.stored.clone(), identity.public_keys());
        let auth = proof::Auth { identity, expect: name.to_string(), log: self.log };
        let endpoint = link::Endpoint { socket: Some(&socket), serves, outlet: None, auth: Some(auth) };
        let end = link::answerer_with(
            &spec,
            reader,
            writer,
            endpoint,
            |peer| {
                let _ = duplex.stream.set_read_timeout(None);
                let Some(p) = &peer.proven else {
                    return Err(format!("{name} proved no member key"));
                };
                let _ = proven.set(Proven { newer: None, ..p.clone() });
                if let Some(newer) = peer.proven.as_ref().and_then(|p| p.newer.as_ref()) {
                    (self.adopt)(newer).map_err(|e| format!("cannot take {name}'s newer membership entries: {e}"))?;
                    (self.log)(&format!("machine {name}: took its newer membership log ({})", newer.log.head()));
                    if let Some(why) = proof::control_plane_moved(ours, newer) {
                        return Err(why);
                    }
                }
                update::same_fleet(name, ours, &peer.hash)?;
                let log = p.newer.as_ref().unwrap_or(&stored);
                let authority = fleet_link::Authority::of(log, &own_keys, &p.key);
                let pin = fleet_link::pinned(log);
                let decision = update::decide(ours, (self.follow.dev_builds)(), authority, pin.as_ref(), &peer.hash);
                let behind = update::Behind {
                    here: decision.behind().map(str::to_string),
                    peer: update::peer_behind(pin.as_ref(), ours, &peer.hash, authority),
                };
                let (decision, lock, busy) = update::under_lock(decision, dir);
                if let Some(why) = busy {
                    (self.log)(&format!("machine {name}: {why}"));
                }
                *update_lock.lock().unwrap() = lock;
                match (decision, &pin) {
                    (Decision::Same, _) => {}
                    (Decision::Behind(why), _) => (self.log)(&format!("machine {name}: behind: {why}")),
                    (Decision::Download { semver, sums_sha256 }, _) => {
                        let why = format!("the fleet's build is devsandbox {semver}: updating this one");
                        *wanted.lock().unwrap() = Some((semver, sums_sha256));
                        return Err(why);
                    }
                    (Decision::Receive, Some(pin)) => {
                        let scratch = update::scratch_dir(&std::env::temp_dir()).map_err(|e| format!("cannot take the fleet's build: {e:#}"))?;
                        receiving.store(true, Ordering::Relaxed);
                        let seq = incoming.expect(pin.clone(), scratch, end_link.take());
                        incoming.watch(seq, PUSH_WAIT);
                        let why = format!("the fleet's build is {pin}: receiving it from {name}");
                        (self.log)(&format!("machine {name}: {why}"));
                        held.note(why);
                        return Ok(());
                    }
                    (Decision::Receive, None) => unreachable!("`decide` receives only a pin"),
                }
                fleet_link::push_build(pin.as_ref(), ours, &peer.hash, authority, socket.clone(), &self.follow.builds);
                held.behind(behind);
                held.up();
                (self.linked)(name, &peer.hash);
                Ok(())
            },
            move || {
                let _ = killer.shutdown(Shutdown::Both);
            },
        );
        let lock = update_lock.into_inner().unwrap();
        if let Some(want) = incoming.take() {
            return Ended::Follow(Following::Dev(want, end), lock);
        }
        match wanted.into_inner().unwrap() {
            Some((semver, sums_sha256)) => Ended::Follow(Following::Published { semver, sums_sha256 }, lock),
            None => Ended::Link(end),
        }
    }

    fn follow(&self, name: &str, following: Following, duplex: &Duplex, held: &Held) -> String {
        let steps = self.follow.steps.as_ref();
        let why = match following {
            Following::Dev(want, end) => {
                let label = want.pin.to_string();
                let why = match &want.received {
                    Some(binary) => {
                        held.note(format!("updating to {label}"));
                        match update::install_received(steps, binary, &want.pin) {
                            Ok(()) => format!("updated to {label}: handing off"),
                            Err(e) => format!("update to {label} failed: {e:#}"),
                        }
                    }
                    None => {
                        let why = want.why.clone().unwrap_or_else(|| format!("{} before the fleet's build arrived", end_why(end, duplex)));
                        format!("update to {label} failed: {why}")
                    }
                };
                let _ = std::fs::remove_dir_all(&want.dir);
                why
            }
            Following::Published { semver, sums_sha256 } => {
                (self.log)(&format!("machine {name}: the fleet's build is devsandbox {semver}: updating this one"));
                held.note(format!("updating to {semver}"));
                let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
                match update::update(steps, &semver, &sums_sha256, os, arch, &std::env::temp_dir()) {
                    Ok(()) => format!("updated to {semver}: handing off"),
                    Err(e) => format!("update to {semver} failed: {e:#}"),
                }
            }
        };
        (self.log)(&format!("machine {name}: {why}"));
        why
    }
}

enum Ended {
    Link(link::End),
    Follow(Following, Option<std::fs::File>),
}

enum Following {
    Dev(follow::Want, link::End),
    Published { semver: String, sums_sha256: [u8; 32] },
}

fn end_why(end: link::End, duplex: &Duplex) -> String {
    let why = match end {
        link::End::Handshake(why) | link::End::Refused(why) => why,
        link::End::Dead => "no frame from the machine: link dead".into(),
        link::End::Closed => "link closed".into(),
    };
    let tail = duplex.peer.stderr_tail(Duration::from_millis(500));
    if tail.is_empty() { why } else { format!("{why} (ssh: {tail})") }
}

pub fn member_name(member: &std::path::Path, hostname: &str) -> Result<String> {
    super::member::load(member)?.unwrap_or_default().name_or(hostname).context("no member name")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;
    use crate::commands::fleet_link::{PeerOptions, run_peer};
    use crate::serve::client::{self, Conn};
    use crate::serve::daemon::tests::{fake_join, opts, scratch, spawn_daemon};
    use crate::serve::fleet::membership_api::test_support;
    use crate::serve::fleet::route;
    use crate::serve::daemon::{Exit, Options};
    use crate::serve::machines::ssh;
    use crate::serve::proto::Version;
    use crate::serve::snapshots::Join;

    const PEER_AGENT_PROBE: Duration = Duration::from_millis(200);

    pub(crate) fn connect(dir: &Path) -> Conn {
        let v = Version { semver: "0.6.0".into(), build: 1 };
        client::connect_with(dir, "test", &v, client::START_TIMEOUT, &|_, _| Ok(())).unwrap()
    }

    pub(crate) fn wait_for(what: &str, within: Duration, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + within;
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[derive(Default)]
    pub(crate) struct Dialed {
        pub ends: Mutex<Vec<UnixStream>>,
        pub peers: Mutex<Vec<String>>,
        pub count: AtomicUsize,
        dialing: Mutex<()>,
    }

    impl Dialed {
        fn no_dial(&self) -> std::sync::MutexGuard<'_, ()> {
            self.dialing.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub(crate) fn cut(&self) {
            for end in self.ends.lock().unwrap().drain(..) {
                let _ = end.shutdown(Shutdown::Both);
            }
        }
    }

    pub(crate) fn peer_transport(k_dir: &Path, k_member: &Path) -> (Transport, Arc<Dialed>) {
        let dialed = Arc::new(Dialed::default());
        let (k_dir, seen, k_member) = (k_dir.to_path_buf(), Arc::clone(&dialed), k_member.to_path_buf());
        let transport = Transport::new(move |_, args| {
            let ["fleet-link", "--peer", peer] = args.iter().map(String::as_str).collect::<Vec<_>>()[..] else {
                anyhow::bail!("not a peer link: {args:?}");
            };
            let _dialing = seen.no_dial();
            seen.count.fetch_add(1, Ordering::SeqCst);
            seen.peers.lock().unwrap().push(peer.to_string());
            let (ours, theirs) = UnixStream::pair()?;
            let (mut err_w, err_r) = UnixStream::pair()?;
            seen.ends.lock().unwrap().push(theirs.try_clone()?);
            let exited = theirs.try_clone()?;
            let (r, w) = (theirs.try_clone()?, theirs);
            let (daemon_dir, peer) = (k_dir.clone(), peer.to_string());
            let opts = PeerOptions {
                dir: k_dir.clone(),
                hello: update::hello_of(false, None, false),
                daemon: Arc::new(move || Ok(connect(&daemon_dir))),
                follow: Follow {
                    steps: Arc::new(update::tests::Fake::default()),
                    dev_builds: Arc::new(|| false),
                    builds: update::builds_dir(k_member.parent().unwrap()),
                },
                reannounce: Duration::from_millis(20),
                push_wait: Duration::from_secs(5),
                agent_probe: PEER_AGENT_PROBE,
                member: k_member.clone(),
            };
            std::thread::spawn(move || {
                if let Err(e) = run_peer(r, w, &peer, opts) {
                    let _ = writeln!(err_w, "Error: {e:#}");
                }
                drop(err_w);
                let _ = exited.shutdown(Shutdown::Both);
            });
            ssh::test_support::with_stderr(ours, err_r)
        });
        (transport, dialed)
    }

    fn k_join() -> Join {
        Arc::new(|dir, view| {
            let mut list = fake_join()(dir, view);
            let mut row = crate::serve::snapshots::tests::row("web-1", true, None);
            row.root = Some(dir.display().to_string());
            list.snapshot.instances.push(row);
            list
        })
    }

    pub(crate) struct Pair {
        pub(crate) base: PathBuf,
        pub(crate) k_dir: PathBuf,
        pub(crate) l_dir: PathBuf,
        k_own: PathBuf,
        l_registry: PathBuf,
        pub(crate) dialed: Arc<Dialed>,
        daemons: Vec<std::thread::JoinHandle<Result<Exit>>>,
    }

    pub(crate) fn daemon_opts(base: &Path, name: &str) -> (Options, PathBuf) {
        let data = base.join(format!("{name}-data"));
        std::fs::create_dir_all(&data).unwrap();
        let mut o = opts(1, 60_000);
        o.member = Some(data.join("member.toml"));
        o.machines = Some(data.join("machines.toml"));
        o.home = Some(base.join(format!("{name}-home")));
        o.state = Some(data.join("state.toml"));
        (o, data)
    }

    impl Pair {
        fn new(tag: &str, k_entries: Vec<Entry>, l: impl FnOnce(&mut Options)) -> Pair {
            Pair::with(tag, k_entries, |_| {}, l)
        }

        fn with(tag: &str, k_entries: Vec<Entry>, k: impl FnOnce(&mut Options), l: impl FnOnce(&mut Options)) -> Pair {
            Pair::build(tag, k_entries, k, l, |k_member, l_member| {
                test_support::fleet_of("box", &[("lap", l_member), ("box", k_member)]);
            })
        }

        pub(crate) fn build(
            tag: &str,
            k_entries: Vec<Entry>,
            k: impl FnOnce(&mut Options),
            l: impl FnOnce(&mut Options),
            fleet: impl FnOnce(&Path, &Path),
        ) -> Pair {
            let base = scratch(tag);
            let (k_dir, l_dir) = (base.join("k"), base.join("l"));
            let k_own = base.join("k-own");
            std::fs::create_dir_all(&k_own).unwrap();
            let k_own = std::fs::canonicalize(k_own).unwrap();
            let (mut k_opts, k_data) = daemon_opts(&base, "k");
            std::fs::write(
                k_data.join("state.toml"),
                format!(
                    "[instance.web-1]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-web-1\"\nfolder = \"/w\"\n\
                     workspace = \"/w\"\ncreated_unix = 1\nconfig_dir = {:?}\n",
                    k_own.to_str().unwrap()
                ),
            )
            .unwrap();
            crate::serve::machines::update(&k_data.join("machines.toml"), |e| e.extend(k_entries)).unwrap();
            k_opts.join = Some(k_join());
            k(&mut k_opts);
            let (mut l_opts, l_data) = daemon_opts(&base, "l");
            std::fs::write(l_data.join("member.toml"), "name = \"lap\"\n").unwrap();
            let l_registry = l_data.join("machines.toml");
            crate::serve::machines::update(&l_registry, |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
            let k_member = k_opts.member.clone().unwrap();
            let (transport, dialed) = peer_transport(&k_dir, &k_member);
            l_opts.link_transport = Some(transport);
            l(&mut l_opts);
            fleet(&k_member, l_opts.member.as_ref().unwrap());
            let k = spawn_daemon(&k_dir, k_opts);
            drop(connect(&k_dir));
            let l = spawn_daemon(&l_dir, l_opts);
            drop(connect(&l_dir));
            Pair { base, k_dir, l_dir, k_own, l_registry, dialed, daemons: vec![k, l] }
        }

        fn box_row(&self) -> Value {
            let rows = connect(&self.l_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            rows.as_array().unwrap().iter().find(|r| r["name"] == "box").cloned().unwrap()
        }

        pub(crate) fn wait_box(&self, what: &str, cond: impl Fn(&Value) -> bool) -> Value {
            let mut row_matched_before_a_link_retry_clears_it = None;
            wait_for(what, Duration::from_secs(10), || {
                let row = self.box_row();
                let hit = cond(&row);
                row_matched_before_a_link_retry_clears_it = hit.then_some(row);
                hit
            });
            row_matched_before_a_link_retry_clears_it.unwrap()
        }

        pub(crate) fn redial_from_both_ends_down(&self) {
            let no_dial = self.dialed.no_dial();
            self.dialed.cut();
            wait_for("box down on L", Duration::from_secs(10), || !connected(&self.box_row()));
            wait_for("lap down on K", Duration::from_secs(10), || !lap_on_k(self).is_some_and(|r| connected(&r)));
            drop(no_dial);
            self.wait_box("box connected on a new link", connected);
            wait_for("lap connected on K on a new link", Duration::from_secs(10), || lap_on_k(self).is_some_and(|r| connected(&r)));
        }

        pub(crate) fn finish(self) {
            for (dir, daemon) in [&self.l_dir, &self.k_dir].into_iter().zip(self.daemons.into_iter().rev()) {
                assert!(connect(dir).call("shutdown", json!({})).unwrap().error.is_none());
                assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
            }
            self.dialed.cut();
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    pub(crate) fn connected(r: &Value) -> bool {
        r["state"] == "connected"
    }

    pub(crate) fn without_placement(out: &str) -> (String, String) {
        let at = out.find("--placement=").unwrap_or_else(|| panic!("the worker got no --placement: {out}"));
        let id = &out[at + "--placement=".len()..][..14];
        assert!(crate::serve::fleet::placements::valid_id(id), "{out}");
        (out.replacen(&format!("--placement={id} "), "", 1), id.to_string())
    }

    #[test]
    fn an_ssh_machine_is_held_over_its_peer_link() {
        let pair = Pair::new("dial-held", Vec::new(), |_| {});
        let row = pair.wait_box("box connected", connected);
        assert_eq!((&row["version"], &row["error"]), (&json!("0.6.0"), &Value::Null));
        assert_eq!(*pair.dialed.peers.lock().unwrap(), ["lap"]);
        let socket = endpoint::fleet_socket(&pair.l_dir, "box");
        assert!(socket.exists(), "{}", socket.display());
        let mut k = connect(&pair.k_dir);
        let inbound = || {
            let rows = connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            rows.as_array().unwrap().iter().find(|r| r["kind"] == "inbound").cloned()
        };
        wait_for("lap inbound on K", Duration::from_secs(5), || inbound().is_some_and(|r| r["name"] == "lap"));

        let mut l = connect(&pair.l_dir);
        let r = l.call("instances.list", json!({"dir": pair.k_own, "machine": "box"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let r = l.call("instances.list", json!({"dir": pair.base, "machine": "box"})).unwrap();
        assert_eq!(r.error.unwrap().code, "denied", "outside what K's trust table lets lap reach");
        let l_root = pair.base.join("l-root");
        std::fs::create_dir_all(&l_root).unwrap();
        l.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        l.call("instances.watch", json!({"dir": l_root, "machines": true})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let n = l.next_notification(left).unwrap().expect("no snapshot with box's rows");
            if n.method == "instances.snapshot" && n.params["instances"].as_array().is_some_and(|a| !a.is_empty()) {
                assert_eq!((&n.params["instances"][0]["name"], &n.params["instances"][0]["machine"]), (&json!("web-1"), &json!("box")));
                break;
            }
        }
        let r = connect(&pair.l_dir).call("machines.hold", json!({"name": "box"})).unwrap();
        assert_eq!(r.error.unwrap().code, "unknown-method");

        pair.dialed.cut();
        pair.wait_box("box redialed", |r| connected(r) && pair.dialed.count.load(Ordering::SeqCst) == 2);
        drop((k.call("machines.list", Value::Null), l));
        pair.finish();
    }

    fn sh(t: &crate::serve::fleet::pty::Target) -> Vec<String> {
        let crate::serve::fleet::pty::Target::Instance { argv, .. } = t else { panic!("not an instance exec") };
        vec!["sh".into(), "-c".into(), argv[0].clone()]
    }

    #[test]
    fn cli_re_runs_on_an_ssh_machine_go_over_its_link() {
        use clap::Parser;

        use crate::serve::fleet::pty_client;
        use crate::serve::machines::cli::{self, calls};
        let pair = Pair::with(
            "dial-cli",
            Vec::new(),
            |k| {
                k.helper = Some(crate::serve::helper::HelperClient::new(crate::serve::helper::tests::Fake::default(), |_| {}));
                k.pty_exec = Some(sh);
            },
            |_| {},
        );
        pair.wait_box("box connected", connected);
        std::fs::write(pair.k_own.join(crate::config::CONFIG_FILE), "[sandbox.web]\nimage = \"node\"\n").unwrap();
        let mut l = connect(&pair.l_dir);
        let mut call = |m: &str, p: Value| l.call(m, p);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = calls::per_root(&mut call, &calls::Use::Ls { json: false }, "box", &[pair.k_own.clone()], crate::style::Style::plain(), &mut out, &mut err).unwrap();
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(err).unwrap(), format!("{}\n", cli::banner("box", &pair.k_own)));
        let line = crate::commands::ls::Line { name: "web".into(), source: "image node".into(), folder: None, services: None, extends: None };
        assert_eq!(String::from_utf8(out).unwrap(), crate::commands::ls::table(crate::style::Style::plain(), &[line]));
        let mut out = Vec::new();
        calls::named(&mut call, &calls::Use::Done(true), "box", "web-1", &pair.k_own, false, crate::style::Style::plain(), &mut out, &mut Vec::new()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{}\n", crate::commands::done::status_line("web-1", true, false)));
        let k_state = std::fs::read_to_string(pair.base.join("k-data/state.toml")).unwrap();
        assert!(k_state.contains("done"), "{k_state}");
        let e = calls::per_root(&mut call, &calls::Use::Ls { json: false }, "box", &[pair.base.clone()], crate::style::Style::plain(), &mut Vec::new(), &mut Vec::new());
        let e = e.unwrap_err().to_string();
        assert!(e.starts_with("machine `box`: ") && e.contains("isn't one of this member's roots"), "K's trust refuses what isn't its own: {e}");

        let typed = crate::Cli::try_parse_from(["devsandbox", "exec", "box/web-1", "--", "echo out; echo err >&2; exit 3"]).unwrap();
        let mode = cli::pipe_mode(typed.command.as_ref().unwrap(), false).unwrap().unwrap();
        let request = pty_client::Request { root: pair.k_own.clone(), instance: "web-1".into(), mode };
        let stream = link::connect(&endpoint::fleet_socket(&pair.l_dir, "box"), channel::PTY).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let term = pty_client::Terminal { input: None, output: &mut out, errors: &mut err, size: &|| None };
        let end = pty_client::attach(stream, &pty_client::header(&request), term);
        assert_eq!((pty_client::exit_of(&end, false).0, out, err), (3, b"out\n".to_vec(), b"err\n".to_vec()));

        use crate::commands::tunnel::{self, Request, Via};
        let bridge = |root: &Path| {
            let request = Request { root: root.to_path_buf(), instance: Some("web-1".into()), service: None, port: 3000 };
            let via = Via::Fleet { dir: pair.l_dir.clone(), request };
            let open = tunnel::remote_opener("box".into(), Box::new(move || Ok(via.clone())));
            open(&std::sync::atomic::AtomicBool::new(false)).err()
        };
        let e = bridge(&pair.k_own).unwrap();
        assert_eq!(e, "instance `web-1` is not running (devsandbox start web-1)", "K's own answer: found, not running");
        let e = bridge(&pair.base).unwrap();
        assert!(e.contains("isn't one of this member's roots"), "K's trust refuses what isn't its own: {e}");
        drop(l);
        pair.finish();
    }

    fn on_this_host(t: &crate::serve::fleet::pty::Target) -> Vec<String> {
        use crate::serve::fleet::pty::{OnHost, Target};
        let script = match t {
            Target::OnHost { what: OnHost::Plain(argv) | OnHost::New { argv, .. }, .. } => argv[0].clone(),
            _ => panic!("not an exec on the host"),
        };
        vec!["sh".into(), "-c".into(), script]
    }

    #[test]
    fn a_machine_opens_terminals_on_the_host_over_its_link_while_its_grant_lasts() {
        use crate::serve::fleet::pty::{Mode, code};
        use crate::serve::fleet::pty_client::{self, End};
        let pair = Pair::with(
            "dial-host",
            Vec::new(),
            |k| {
                k.helper = Some(crate::serve::helper::HelperClient::new(crate::serve::helper::tests::Fake::default(), |_| {}));
                k.pty_exec = Some(on_this_host);
                crate::state::State::update_at(k.state.as_ref().unwrap(), |s| {
                    s.instances.get_mut("web-1").unwrap().container = crate::state::Container::OnHost;
                    Ok(())
                })
                .unwrap();
            },
            |_| {},
        );
        pair.wait_box("box connected", connected);
        let asked = |mode: Mode| {
            let request = pty_client::Request { root: pair.k_own.clone(), instance: "web-1".into(), mode };
            let stream = link::connect(&endpoint::fleet_socket(&pair.l_dir, "box"), channel::PTY).unwrap();
            (stream, pty_client::header(&request))
        };
        let run = |script: &str| {
            let (stream, header) = asked(Mode::Pipe { argv: vec![script.into()], interactive: false });
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let end = pty_client::attach(stream, &header, pty_client::Terminal { input: None, output: &mut out, errors: &mut err, size: &|| None });
            (end, String::from_utf8(out).unwrap())
        };
        let sessions = |method: &str| {
            let params = json!({"root": pair.k_own, "instance": "web-1", "id": "1700000000-ab12", "machine": "box"});
            connect(&pair.l_dir).call(method, params).unwrap().error.map(|e| (e.code, e.message))
        };
        let set = |client: &str, on: bool| {
            let mut conn = client::connect_with(&pair.k_dir, client, &Version { semver: "0.6.0".into(), build: 1 }, client::START_TIMEOUT, &|_, _| Ok(())).unwrap();
            conn.call("machines.set", json!({"name": "lap", "host_terminals": on})).unwrap().error.map(|e| e.code)
        };
        let command = "`devsandbox machine set lap --host-terminals on`";
        let refused = |end: End| match end {
            End::Error { code, message } if code == code::DENIED && message.contains(command) => true,
            other => panic!("{other:?}"),
        };

        assert!(refused(run("echo in").0));
        for method in ["sessions.list", "sessions.rm"] {
            let (code, message) = sessions(method).unwrap();
            assert!(code == "denied" && message.contains(command), "{method}: {message}");
        }
        for client in ["tui", "web", "api:x"] {
            assert_eq!(set(client, true).as_deref(), Some("denied"), "{client}");
        }
        assert!(refused(run("echo in").0));

        assert_eq!(set("cli", true), None);
        assert_eq!(run("echo in; exit 3"), (End::Exit(crate::devsbd::rpc::Exit::Code(3)), "in\n".into()));
        assert_eq!(sessions("sessions.list"), None);
        let (stream, header) = asked(Mode::Session { id: "1700000000-ab12".into(), create: Some(vec!["echo ready; exec sleep 60".into()]) });
        crate::devsbd::rpc::write_record(&mut &stream, &header).unwrap();
        let mut shown = Vec::new();
        while !String::from_utf8_lossy(&shown).contains("ready") {
            match crate::devsbd::rpc::read_record(&mut &stream).unwrap() {
                Some(crate::devsbd::rpc::Record::Stdout(b)) => shown.extend(b),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(set("cli", false), None);
        let ended = std::iter::from_fn(|| crate::devsbd::rpc::read_record(&mut &stream).ok().flatten()).last();
        assert!(matches!(ended, Some(crate::devsbd::rpc::Record::Error { code, .. }) if code == code::DENIED), "hung up");
        assert!(refused(run("echo in").0));
        assert!(sessions("sessions.list").is_some());
        pair.finish();
    }

    #[test]
    fn the_machines_agent_streams_follow_the_entrys_agent() {
        let base = scratch("dial-agent-sock");
        std::fs::create_dir_all(&base).unwrap();
        let agent_path = base.join("agent.sock");
        let listener = UnixListener::bind(&agent_path).unwrap();
        std::thread::spawn(move || {
            for mut c in listener.incoming().flatten() {
                let mut ping = [0u8; 4];
                if c.read_exact(&mut ping).is_ok() {
                    let _ = c.write_all(b"pong");
                }
            }
        });
        let pair = Pair::new("dial-agent", Vec::new(), |o| {
            let path = agent_path.clone();
            o.host_agent = Some(Arc::new(move || Some(path.clone())));
        });
        pair.wait_box("box connected", connected);
        let socket = endpoint::link_agent_socket(&pair.k_dir, "lap");
        std::thread::sleep(PEER_AGENT_PROBE + Duration::from_millis(500));
        assert!(!socket.exists(), "agent off: not served");

        let set = |on: bool| {
            let r = connect(&pair.l_dir).call("machines.set", json!({"name": "box", "agent": on})).unwrap();
            assert!(r.error.is_none(), "{r:?}");
        };
        set(true);
        wait_for("K binds the agent socket", Duration::from_secs(10), || socket.exists());
        let mut c = UnixStream::connect(&socket).unwrap();
        c.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pong");
        assert_eq!(endpoint::agent_sockets(&pair.k_dir), [socket.clone()], "no agent-route-lap.sock: lap dials K");
        set(false);
        wait_for("K unbinds it", Duration::from_secs(10), || !socket.exists());
        assert_eq!((pair.dialed.count.load(Ordering::SeqCst), connected(&pair.box_row())), (1, true), "the same link");
        assert!(pair.l_registry.exists());
        pair.finish();
        let _ = std::fs::remove_dir_all(&base);
    }

    fn verb(conn: &mut Conn, method: &str, params: Value) -> (crate::serve::proto::Response, String, String) {
        let (mut out, mut err) = (String::new(), String::new());
        let streamed = conn.call_streaming(method, params, Duration::from_millis(50), &mut |n| {
            if let Some(n) = n.filter(|n| n.method == "output") {
                let data = n.params["data"].as_str().unwrap_or_default();
                if n.params["stream"] == "stdout" { out.push_str(data) } else { err.push_str(data) }
            }
            true
        });
        let Ok(client::Streamed::Answer(r)) = streamed else { panic!("{method}: no answer") };
        (r, out, err)
    }

    pub(crate) fn named(rows: &Value, name: &str) -> Option<Value> {
        rows.as_array()?.iter().find(|r| r["name"] == name).cloned()
    }

    #[test]
    fn the_dialer_is_an_inbound_machine_on_the_dialed_host() {
        let (l_runner, l_verbs) = crate::serve::verbs::tests::script_runner("dial-inbound-l", r#"echo "lap $*""#);
        let pair = Pair::new("dial-inbound", Vec::new(), |l| {
            l.verbs = Some(l_runner);
            l.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), std::env::var("PATH").unwrap_or_default())]));
            l.join = Some(Arc::new(|dir, view| {
                let mut list = fake_join()(dir, view);
                let mut row = crate::serve::snapshots::tests::row("lap-1", true, None);
                row.root = Some(dir.display().to_string());
                list.snapshot.instances.push(row);
                list
            }));
        });
        pair.wait_box("box connected", connected);
        let fleet_root = std::fs::canonicalize(pair.base.join("l-data/fleet/box")).unwrap();
        let k_rows = || connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
        wait_for("lap connected on K, its roots listed", Duration::from_secs(10), || {
            named(&k_rows(), "lap").is_some_and(|r| connected(&r) && r["roots"].as_array().is_some_and(|a| !a.is_empty()))
        });
        let lap = named(&k_rows(), "lap").unwrap();
        assert_eq!((&lap["kind"], &lap["target"], &lap["version"], &lap["agent"]), (&json!("inbound"), &Value::Null, &json!("0.6.0"), &json!(false)));
        assert_eq!(lap["roots"], json!([fleet_root]), "L's own roots (none) and its fleet root for K");
        crate::serve::dts::assert_matches("MachineRow", &lap);
        let mut k = connect(&pair.k_dir);
        let info = k.call("machines.get", json!({"name": "lap"})).unwrap().result.unwrap();
        assert_eq!(
            info,
            json!({"name": "lap", "kind": "inbound", "target": null, "command": null, "roots": [fleet_root], "default_root": fleet_root, "listed": true, "agent": false, "host_terminals": false}),
            "its only root is its default"
        );
        let e = k.call("machines.unlink", json!({"name": "lap"})).unwrap().error.unwrap();
        assert!(e.code == "denied" && e.message.contains("links to this host from its end"), "{e:?}");
        let r = k.call("machines.set", json!({"name": "lap", "agent": true})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let k_member = pair.base.join("k-data/member.toml");
        let lap_key = crate::serve::fleet::identity::Signer::public_key(&test_support::key_of(&pair.base.join("l-data/member.toml")));
        let grants = crate::serve::fleet::member::load(&k_member).unwrap().unwrap().agent;
        assert_eq!(grants, [crate::serve::fleet::member::Grant { name: "lap".into(), key: lap_key }]);
        assert_eq!(k.call("machines.get", json!({"name": "lap"})).unwrap().result.unwrap()["agent"], true);
        wait_for("lap's row shows the grant", Duration::from_secs(10), || named(&k_rows(), "lap").is_some_and(|r| r["agent"] == true));
        let r = k.call("machines.set", json!({"name": "lap", "agent": false})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert!(crate::serve::fleet::member::load(&k_member).unwrap().unwrap().agent.is_empty(), "withdrawn");

        let r = k.call("instances.list", json!({"dir": fleet_root, "machine": "lap"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let r = k.call("instances.list", json!({"dir": pair.base, "machine": "lap"})).unwrap();
        assert_eq!(r.error.unwrap().code, "denied", "outside what L's trust table lets K reach");
        let stop = |root: &Path| json!({"root": root, "env": {}, "instance": "lap-1", "machine": "lap"});
        let (r, out, _) = verb(&mut k, "stop", stop(&fleet_root));
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(out, format!("lap --in-process -C {} stop --no-host -- lap-1\n", fleet_root.display()));
        let (r, ..) = verb(&mut k, "stop", stop(&pair.k_own));
        assert_eq!(r.error.unwrap().code, "denied", "L's trust: K's own root isn't K's to reach on L");

        k.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        k.call("instances.watch", json!({"dir": pair.k_own, "machines": true})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let n = k.next_notification(left).unwrap().expect("no snapshot with lap's rows");
            let rows = n.params["instances"].as_array().cloned().unwrap_or_default();
            if n.method == "instances.snapshot" && rows.iter().any(|r| r["machine"] == "lap") {
                let lap_row = rows.iter().find(|r| r["machine"] == "lap").unwrap();
                assert_eq!(lap_row["name"], "lap-1");
                assert_eq!(named(&n.params["machines"], "lap").unwrap()["kind"], "inbound");
                break;
            }
        }

        assert!(connect(&pair.l_dir).call("machines.unlink", json!({"name": "box"})).unwrap().error.is_none());
        wait_for("lap gone on K", Duration::from_secs(10), || named(&k_rows(), "lap").is_none());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let n = k.next_notification(left).unwrap().expect("no snapshot without lap");
            if n.method == "instances.snapshot" && named(&n.params["machines"], "lap").is_none() {
                assert!(!n.params["instances"].as_array().unwrap().iter().any(|r| r["machine"] == "lap"), "its rows went with it");
                break;
            }
        }
        let e = connect(&pair.k_dir).call("instances.list", json!({"dir": fleet_root, "machine": "lap"})).unwrap().error.unwrap();
        assert_eq!(e.code, "not-found");
        drop(k);
        pair.finish();
        let _ = std::fs::remove_dir_all(&l_verbs);
    }

    #[test]
    fn a_worker_pulls_a_package_blob_from_the_placing_member() {
        use crate::broker::packages::{Peer, store::url_key};
        let l_store = scratch("dial-packages-store");
        let url = "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz";
        crate::serve::fleet::packages::tests::keep(&l_store, url, b"the tarball");
        let store = l_store.clone();
        let pair = Pair::new("dial-packages", Vec::new(), move |l| l.packages = Some(store));
        pair.wait_box("box connected", connected);
        let lap = endpoint::fleet_socket(&pair.k_dir, "lap");
        wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());
        let peer = crate::serve::fleet::packages::Link { dir: pair.k_dir.clone(), member: "lap".into() };
        let dest = pair.base.join("pulled");
        assert_eq!(peer.pull(&url_key(url), 1 << 20, &dest).unwrap(), 11);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the tarball");
        let missing = pair.base.join("missing");
        let err = format!("{:#}", peer.pull(&url_key("https://registry.npmjs.org/x/-/x-1.0.0.tgz"), 1 << 20, &missing).unwrap_err());
        assert!(err.contains("no package"), "{err}");
        assert!(!missing.exists());
        pair.finish();
        let _ = std::fs::remove_dir_all(&l_store);
    }

    #[test]
    fn a_worker_asks_the_placing_member_over_cred_and_unknown_ops_are_refused() {
        use crate::serve::fleet::cred::tests::req;
        use crate::serve::fleet::cred::{self, Answer, LINE_LIMIT};
        let pair = Pair::new("dial-cred", Vec::new(), |_| {});
        pair.wait_box("box connected", connected);
        let lap = endpoint::fleet_socket(&pair.k_dir, "lap");
        wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());
        let ask = |dir: &Path, member: &str, op: &str| cred::request(&cred::open(dir, member).unwrap(), &req(op)).unwrap();
        let wire = ask(&pair.k_dir, "lap", "wire");
        assert!(!wire.ok && wire.why.as_deref().is_some_and(|w| w.starts_with("bad wire request: missing field `claims`")), "{wire:?}");
        assert_eq!(ask(&pair.k_dir, "lap", "frob"), Answer::refused("unknown op"));
        for op in ["call", "lfs", "wait"] {
            let answer = ask(&pair.l_dir, "box", op);
            assert_eq!(answer, Answer::retryable(crate::serve::fleet::cred_call::NO_BROKER), "{op}: served on the dialer's end too, by a daemon without a broker");
        }

        let stream = cred::open(&pair.k_dir, "lap").unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        (&stream).write_all(format!("{}\n", "x".repeat(LINE_LIMIT)).as_bytes()).unwrap();
        let answer = Answer::parse(&cred::read_line(&mut &stream, "CRED answer").unwrap()).unwrap();
        assert_eq!(answer, Answer::refused(format!("no CRED request in the first {LINE_LIMIT} bytes")));
        drop(stream);
        let e = format!("{:#}", cred::open(&pair.k_dir, "nobody").unwrap_err());
        assert!(e.starts_with("cannot reach the member `nobody`: no link to `nobody` is up"), "{e}");
        pair.finish();
    }

    #[test]
    fn an_open_is_delivered_to_the_member_that_attached() {
        use crate::open::{ForwardTarget, OpenJob};
        let opened: Arc<Mutex<Vec<OpenJob>>> = Arc::default();
        let seen = Arc::clone(&opened);
        let pair = Pair::new("dial-open", Vec::new(), move |l| {
            l.open_here = Some(Arc::new(move |job| seen.lock().unwrap().push(job)));
        });
        pair.wait_box("box connected", connected);
        let lap = endpoint::fleet_socket(&pair.k_dir, "lap");
        wait_for("lap's link socket on K", Duration::from_secs(10), || lap.exists());
        let stream = link::connect(&lap, channel::API).unwrap();
        let duplex = crate::serve::machines::ssh::Duplex::socket(stream);
        let mut from_box =
            crate::serve::machines::link::handshake("lap", duplex, Duration::from_secs(10), crate::serve::machines::link::Over::Link)
                .unwrap()
                .conn;
        let url = "https://example.test/login";
        let params = |instance: &str, url: &str| json!({"instance": instance, "root": pair.k_own, "url": url, "profile": "work"});
        let mut deliver = |p: Value| from_box.call("open.deliver", p).unwrap();
        let code = |r: crate::serve::proto::Response| r.error.map(|e| e.code);

        let e = deliver(params("web-1", url)).error.unwrap();
        assert_eq!(e.code, "denied", "nothing attached yet");
        assert!(e.message.contains("hasn't attached to in the last 10 min"), "{}", e.message);
        let mut hold = connect(&pair.l_dir);
        let r = hold.call("instances.attach", json!({"instance": "web-1", "machine": "box"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");

        let r = deliver(params("web-1", url));
        assert_eq!(r.result, Some(json!({"ok": true})), "{r:?}");
        let target = ForwardTarget { machine: Some("box".into()), dir: pair.k_own.clone(), instance: "web-1".into() };
        let want = OpenJob { instance: "web-1".into(), url: url.into(), profile: Some("work".into()), target: Ok(target) };
        assert_eq!(*opened.lock().unwrap(), vec![want.clone()]);
        assert_eq!(code(deliver(params("web-2", url))), Some("denied".into()), "an instance L never attached to");
        assert_eq!(code(deliver(params("web-1", "ssh://box"))), Some("invalid".into()));
        let mut with_machine = params("web-1", url);
        with_machine["machine"] = json!("srv");
        assert_eq!(code(deliver(with_machine.clone())), Some("denied".into()), "worker: no `machine`");
        let local = connect(&pair.l_dir).call("open.deliver", params("web-1", url)).unwrap();
        assert_eq!(code(local), Some("denied".into()), "a local client");

        drop(hold);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(deliver(params("web-1", url)).result, Some(json!({"ok": true})));
        let r = connect(&pair.l_dir).call("member.set", json!({"trust": "full"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(deliver(params("web-1", url)).result, Some(json!({"ok": true})));
        assert_eq!(code(deliver(params("web-2", url))), Some("denied".into()), "full: still only what L attached to");
        assert_eq!(code(deliver(with_machine)), Some("invalid".into()), "full: strict params");
        assert_eq!(*opened.lock().unwrap(), vec![want; 3], "nothing refused reached the opener");
        drop(from_box);
        pair.finish();
    }

    #[test]
    fn a_run_is_placed_on_an_inbound_machine() {
        use crate::serve::capacity::Capacity;
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        const G: u64 = 1 << 30;

        let (l_runner, l_verbs) =
            crate::serve::verbs::tests::script_runner("dial-place-l", r#"echo "lap $*"; cat "$3/dockerfiles/web.Dockerfile" "$3/../web/F""#);
        let (k_runner, k_verbs) = crate::serve::verbs::tests::script_runner("dial-place-k", r#"echo "local $*""#);
        let path = std::env::var("PATH").unwrap_or_default();
        let src = scratch("dial-place-src");
        std::fs::create_dir_all(&src).unwrap();
        repo_with_branches(&src, "web");
        let cfg = src.join("cfg");
        std::fs::create_dir_all(cfg.join("dockerfiles")).unwrap();
        std::fs::write(cfg.join(crate::config::CONFIG_FILE), "[sandbox.web]\nfolder = \"../web\"\nimage = \"img\"\n").unwrap();
        std::fs::write(cfg.join("dockerfiles/web.Dockerfile"), "FROM x\n").unwrap();
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let pair = Pair::with(
            "dial-place",
            Vec::new(),
            |k| {
                let control_plane = crate::serve::fleet::member::Member { control_plane: "self".into(), ..Default::default() };
                crate::serve::fleet::member::write_for_test(k.member.as_ref().unwrap(), &control_plane);
                k.verbs = Some(k_runner);
            },
            |l| {
                l.verbs = Some(l_runner);
                l.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), path.clone())]));
                let roomy = Capacity {
                    cpus: Some(8),
                    mem_total: Some(32 * G),
                    mem_available: Some(28 * G),
                    disk_free: Some(400 * G),
                    disk_total: Some(500 * G),
                    ..Capacity::default()
                };
                l.local_capacity = Some(Arc::new(move || roomy.clone()));
            },
        );
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || {
            let rows = connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, "lap").is_some_and(|r| connected(&r))
        });
        let fleet_root = std::fs::canonicalize(pair.base.join("l-data/fleet/box")).unwrap();
        let mut k = connect(&pair.k_dir);
        let (r, out, err) = verb(&mut k, "run", json!({"root": cfg, "env": {"PATH": path}, "sandbox": "web", "branch": "feature", "place": true}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(r.result.as_ref().unwrap()["machine"], "lap", "{r:?}");
        let not_authority = "note: config `cfg` not signed: the fleet's authority is `lap`, not this host, and configs here aren't signed\n";
        assert!(err.strip_prefix(not_authority).is_some_and(|e| e.starts_with("placed on lap (")), "{err}");
        let roots: Vec<_> =
            std::fs::read_dir(fleet_root.join("roots")).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != ".in").collect();
        assert_eq!(roots.len(), 1, "{roots:?}");
        let remote = fleet_root.join("roots").join(&roots[0]).join("cfg");
        assert_eq!(without_placement(&out).0, format!("lap --in-process -C {} run --branch=feature --no-host -- web\nFROM x\nfeature\n", remote.display()));
        assert_eq!(git(&remote.join("../web"), &["symbolic-ref", "--short", "HEAD"]), "feature");
        drop(k);
        pair.finish();
        for dir in [src, l_verbs, k_verbs] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_placed_run_is_recorded_and_fetched_back() {
        use crate::serve::capacity::Capacity;
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        const G: u64 = 1 << 30;

        let (k_runner, k_verbs) = crate::serve::verbs::tests::script_runner("dial-fetch-k", r#"echo "local $*""#);
        let path = std::env::var("PATH").unwrap_or_default();
        let src = scratch("dial-fetch-src");
        std::fs::create_dir_all(&src).unwrap();
        let web = repo_with_branches(&src, "web");
        let cfg = src.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join(crate::config::CONFIG_FILE), "[sandbox.web]\nfolder = \"../web\"\nimage = \"img\"\n").unwrap();
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let mut l_verbs = PathBuf::new();
        let pair = Pair::with(
            "dial-fetch",
            Vec::new(),
            |k| {
                let control_plane = crate::serve::fleet::member::Member { control_plane: "self".into(), ..Default::default() };
                crate::serve::fleet::member::write_for_test(k.member.as_ref().unwrap(), &control_plane);
                k.verbs = Some(k_runner);
            },
            |l| {
                let state = l.state.clone().unwrap();
                let script = format!(
                    r#"case "$4" in rm) echo "lap $*"; exit 0;; esac; S='{}'; W=$(cd "$3/../web" && pwd -P); printf '[instance.web-2]\nsandbox = "web"\ninstance_id = "web-2"\ncontainer = "c"\nworkspace = "/w"\ncreated_unix = 0\nfolder = "%s"\nconfig_dir = "%s"\n' "$W" "$3" > "$S"; echo worker > "$W/README"; git -C "$W" -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q -am worker; echo wip > "$W/later""#,
                    state.display()
                );
                let (mut runner, dir) = crate::serve::verbs::tests::script_runner("dial-fetch-l", &script);
                runner.state = state;
                l_verbs = dir;
                l.verbs = Some(runner);
                l.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), path.clone())]));
                let roomy = Capacity {
                    cpus: Some(8),
                    mem_total: Some(32 * G),
                    mem_available: Some(28 * G),
                    disk_free: Some(400 * G),
                    disk_total: Some(500 * G),
                    ..Capacity::default()
                };
                l.local_capacity = Some(Arc::new(move || roomy.clone()));
            },
        );
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || {
            let rows = connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, "lap").is_some_and(|r| connected(&r))
        });
        let mut k = connect(&pair.k_dir);
        let (r, _, err) = verb(&mut k, "run", json!({"root": cfg, "env": {"PATH": path}, "sandbox": "web", "place": true}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!((&r.result.as_ref().unwrap()["machine"], &r.result.as_ref().unwrap()["instance"]), (&json!("lap"), &json!("web-2")), "{r:?}");
        let placed = crate::serve::fleet::placements::load(&pair.base.join("k-data/placements.json")).unwrap();
        assert_eq!(placed.len(), 1, "{placed:?}");
        let moved = placed[0].moved.clone().unwrap();
        assert_eq!((placed[0].machine.as_str(), placed[0].instance.as_str(), &moved.local), ("lap", "web-2", &web));

        let before = git(&web, &["status", "--porcelain=v1", "-uall"]) + &git(&web, &["for-each-ref", "refs/heads"]);
        let r = k.call_within("placements.fetch", json!({"machine": "lap", "instance": "web-2"}), Duration::from_secs(120)).unwrap().unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let got = r.result.unwrap();
        assert_eq!(got["folder"], json!(web));
        assert_eq!(git(&web, &["show", "refs/devsandbox/lap/web-2/heads/main:README"]), "worker");
        assert_eq!(git(&web, &["show", "refs/devsandbox/lap/web-2/wip:later"]), "wip");
        assert_eq!(git(&web, &["status", "--porcelain=v1", "-uall"]) + &git(&web, &["for-each-ref", "refs/heads"]), before, "the user's work untouched");
        let r = k.call_within("placements.fetch", json!({"instance": "web-2"}), Duration::from_secs(120)).unwrap().unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let r = k.call_within("placements.fetch", json!({"machine": "lap", "instance": "nope"}), Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(r.error.unwrap().code, "not-found");
        let r = k.call_within("instances.fetch", json!({"instance": "web-2"}), Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(r.error.unwrap().code, "denied");

        let worker = moved.remote.clone();
        let remote_root = worker.parent().unwrap().join("cfg");
        let placements_now = || crate::serve::fleet::placements::load(&pair.base.join("k-data/placements.json")).unwrap();
        let wip = |content: &str| std::fs::write(worker.join("later"), content).unwrap();
        let done = |k: &mut Conn| {
            let r = k.call_within("instances.done", json!({"machine": "lap", "instance": "web-2", "done": true}), Duration::from_secs(120));
            r.unwrap().unwrap()
        };
        wip("at done");
        let r = done(&mut k);
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(r.result.as_ref().unwrap().get("warning"), None, "{r:?}");
        assert_eq!(git(&web, &["show", "refs/devsandbox/lap/web-2/wip:later"]), "at done");
        let moved = src.join("web.moved");
        std::fs::rename(&web, &moved).unwrap();
        let r = done(&mut k);
        assert!(r.error.is_none(), "{r:?}");
        let warning = r.result.as_ref().unwrap()["warning"].as_str().unwrap_or_default().to_string();
        assert!(warning.starts_with("cannot fetch lap/web-2 back: "), "{r:?}");
        let rm = |force: bool| json!({"root": remote_root, "env": {"PATH": path}, "instance": "web-2", "force": force, "machine": "lap"});
        let (r, out, _) = verb(&mut k, "rm", rm(false));
        let e = r.error.unwrap();
        assert_eq!(e.code, "failed");
        assert!(e.message.starts_with("cannot fetch lap/web-2 back, so it isn't removed: ") && e.message.contains("rm --force"), "{e:?}");
        assert_eq!(out, "", "not forwarded");
        assert_eq!(placements_now().len(), 1);
        let (r, out, err) = verb(&mut k, "rm", rm(true));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(err, "not fetching lap/web-2 back (--force)\n");
        assert_eq!(out, format!("lap --in-process -C {} rm --force -- web-2\n", remote_root.display()));
        assert_eq!(placements_now(), vec![]);
        let (r, out, err) = verb(&mut k, "rm", rm(false));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!((out, err.as_str()), (format!("lap --in-process -C {} rm -- web-2\n", remote_root.display()), ""));
        std::fs::rename(&moved, &web).unwrap();
        crate::serve::fleet::placements::update(&pair.base.join("k-data/placements.json"), |all| all.push(placed[0].clone())).unwrap();
        wip("at rm");
        let (r, out, err) = verb(&mut k, "rm", rm(false));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert!(err.starts_with("fetched lap/web-2 into ") && err.contains("refs/devsandbox/lap/web-2/wip"), "{err}");
        assert_eq!(out, format!("lap --in-process -C {} rm -- web-2\n", remote_root.display()));
        assert_eq!(git(&web, &["show", "refs/devsandbox/lap/web-2/wip:later"]), "at rm");
        assert_eq!(placements_now(), vec![]);
        drop(k);
        pair.finish();
        for dir in [src, l_verbs, k_verbs] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_placer_records_the_placement_before_it_forwards_the_run() {
        use crate::serve::capacity::Capacity;
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        use crate::serve::fleet::placements;
        const G: u64 = 1 << 30;

        let (k_runner, k_verbs) = crate::serve::verbs::tests::script_runner("dial-placement-k", r#"echo "local $*""#);
        let path = std::env::var("PATH").unwrap_or_default();
        let src = scratch("dial-placement-src");
        std::fs::create_dir_all(&src).unwrap();
        let web = repo_with_branches(&src, "web");
        git(&web, &["remote", "add", "origin", "https://github.com/o/web"]);
        let cfg = src.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join(crate::config::CONFIG_FILE),
            "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nfolder = \"../web\"\nimage = \"img\"\nprofiles = [\"work\", \"personal\"]\n",
        )
        .unwrap();
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let mut l_verbs = PathBuf::new();
        let pair = Pair::with(
            "dial-placement",
            Vec::new(),
            |k| {
                let control_plane = crate::serve::fleet::member::Member { control_plane: "self".into(), ..Default::default() };
                crate::serve::fleet::member::write_for_test(k.member.as_ref().unwrap(), &control_plane);
                k.verbs = Some(k_runner);
            },
            |l| {
                let k_placements = l.state.as_ref().unwrap().parent().unwrap().parent().unwrap().join("k-data/placements.json");
                let script = format!(
                    r#"case "$4" in rm) echo "lap $*"; exit 0;; esac; echo "lap $*"; cat '{}'; N=$(printf '%s\n' "$@" | sed -n 's/^--name=//p'); [ "$N" = fail ] && exit 3; printf '[instance.%s]\nsandbox = "web"\ninstance_id = "%s"\ncontainer = "c"\nworkspace = "/w"\ncreated_unix = 0\nfolder = "/w"\n' "$N" "$N" > "$STATE"; [ "$N" = kept ] && exit 3; exit 0"#,
                    k_placements.display()
                );
                let (runner, dir) = crate::serve::verbs::tests::script_runner("dial-placement-l", &script);
                l_verbs = dir;
                l.verbs = Some(runner);
                l.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), path.clone())]));
                let roomy = Capacity {
                    cpus: Some(8),
                    mem_total: Some(32 * G),
                    mem_available: Some(28 * G),
                    disk_free: Some(400 * G),
                    disk_total: Some(500 * G),
                    ..Capacity::default()
                };
                l.local_capacity = Some(Arc::new(move || roomy.clone()));
            },
        );
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || {
            let rows = connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, "lap").is_some_and(|r| connected(&r))
        });
        let k_placements = pair.base.join("k-data/placements.json");
        let worker_saw = |out: &str| -> (String, Vec<placements::Entry>) {
            let (line, doc) = out.split_once('\n').unwrap();
            (line.to_string(), placements::parse(doc).unwrap_or_else(|e| panic!("{e:#}: {out}")))
        };
        let mut k = connect(&pair.k_dir);
        let run = |name: &str, profile: Option<&str>| {
            json!({"root": cfg, "env": {"PATH": path}, "sandbox": "web", "name": name, "profile": profile, "place": true})
        };

        let (r, out, err) = verb(&mut k, "run", run("web-2", Some("personal")));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!((&r.result.as_ref().unwrap()["machine"], &r.result.as_ref().unwrap()["instance"]), (&json!("lap"), &json!("web-2")), "{r:?}");
        let (line, id) = without_placement(&out);
        let (line, pending) = worker_saw(&line);
        assert!(line.starts_with("lap --in-process -C ") && line.ends_with(" run --name=web-2 --profile=personal --no-host -- web"), "{line}");
        assert_eq!(pending.len(), 1, "the entry, written before the worker ran: {pending:?}");
        let p = &pending[0];
        assert_eq!((p.id.as_str(), p.machine.as_str(), p.instance.as_str(), p.profile.as_deref()), (id.as_str(), "lap", "", Some("personal")));
        assert_eq!((p.sandbox.as_str(), &p.root, &p.moved.as_ref().unwrap().local), ("web", &cfg, &web));
        assert_eq!(p.github, ["o/web"]);
        let k_state = crate::state::State::load_at(&pair.base.join("k-data/state.toml")).unwrap();
        let record = &k_state.folder_remotes[&web.to_string_lossy().into_owned()];
        assert_eq!(p.remotes.get(&web.to_string_lossy().into_owned()), Some(record), "the placer's own record of its checkout");
        assert_eq!(record.remotes[0].urls, ["https://github.com/o/web"]);
        assert!(err.contains(&format!("recorded `{}`'s GitHub fence: o/web", web.display())) && err.contains("profile: personal\n"), "{err}");
        let settled = placements::load(&k_placements).unwrap();
        assert_eq!(settled, vec![placements::Entry { instance: "web-2".into(), ..p.clone() }], "the answer named it");

        let (r, out, err) = verb(&mut k, "run", run("fail", None));
        assert_eq!(r.error.as_ref().map(|e| e.code.as_str()), Some("failed"), "{r:?} {err}");
        let (line, failed_id) = without_placement(&out);
        let (line, seen) = worker_saw(&line);
        assert!(line.ends_with(" run --name=fail --profile=personal --no-host -- web"), "the placer's last --profile, its own choice: {line}");
        assert_eq!(seen.iter().map(|e| (e.id.as_str(), e.instance.as_str())).collect::<Vec<_>>(), [(id.as_str(), "web-2"), (failed_id.as_str(), "")]);
        assert_eq!(placements::load(&k_placements).unwrap(), settled, "a failed run's entry dropped");
        assert!(!err.contains("recorded `"), "recorded once: {err}");

        let (r, _, err) = verb(&mut k, "run", run("kept", None));
        let e = r.error.unwrap_or_else(|| panic!("{err}"));
        assert_eq!((e.code.as_str(), &e.data.as_ref().unwrap()["instance"]), ("failed", &json!("kept")));
        let now = placements::load(&k_placements).unwrap();
        assert_eq!(now.iter().map(|e| e.instance.as_str()).collect::<Vec<_>>(), ["web-2", "kept"], "a kept failed instance names its entry");

        let (r, out, _) = verb(&mut k, "run", run("bad", Some("other")));
        let e = r.error.unwrap();
        assert!(e.message.starts_with("cannot place on lap: sandbox `web` doesn't allow profile `other`"), "{e:?}");
        assert_eq!(out, "", "refused before anything moved or was forwarded");

        let remote_root = line.split(" -C ").nth(1).unwrap().split(" run ").next().unwrap().to_string();
        let on_lap = |extra: Value| {
            let mut p = json!({"root": remote_root, "env": {"PATH": path}, "sandbox": "web", "machine": "lap"});
            p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            p
        };
        let (r, out, _) = verb(&mut k, "run", on_lap(json!({"place": true})));
        let e = r.error.unwrap();
        assert_eq!(e.code, "denied", "lap takes no `place` from a link peer: {e:?}");
        assert!(e.message.contains("with `place`: a run is placed only by this member's own user"), "{e:?}");
        assert_eq!(out, "");
        for params in [on_lap(json!({"placement": id})), run("forged", None).as_object().map(|p| {
            let mut p = p.clone();
            p.remove("place");
            p.insert("placement".into(), json!(id));
            Value::Object(p)
        }).unwrap()] {
            let (r, out, _) = verb(&mut k, "run", params);
            let e = r.error.unwrap();
            assert_eq!(e.code, "denied", "{e:?}");
            assert!(e.message.starts_with("`placement` comes only with a run a placing member's daemon forwards"), "{e:?}");
            assert_eq!(out, "");
        }

        std::fs::write(&k_placements, "{\"version\": 1, \"placements\": []}\n").unwrap();
        let (r, out, _) = verb(&mut k, "run", run("v1", None));
        let e = r.error.unwrap();
        assert_eq!(e.code, "failed");
        assert!(e.message.starts_with("cannot place on lap: cannot write ") && e.message.contains("delete it to place runs again"), "{e:?}");
        assert_eq!(out, "", "nothing forwarded when the record can't be written");
        let rm = json!({"root": remote_root, "env": {"PATH": path}, "instance": "never-placed", "machine": "lap"});
        let (r, out, err) = verb(&mut k, "rm", rm);
        assert!(r.error.is_none(), "{r:?} {err}");
        assert!(err.starts_with(&format!("warning: {} is version 1, this devsandbox reads 2", k_placements.display())), "{err}");
        assert_eq!(out, format!("lap --in-process -C {remote_root} rm -- never-placed\n"));
        drop(k);
        pair.finish();
        for dir in [src, l_verbs, k_verbs] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_members_run_is_placed_by_the_control_plane() {
        use crate::serve::capacity::{Capacity, Caps};
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        use crate::serve::fleet::member::{Member, write_for_test};
        const G: u64 = 1 << 30;

        let (k_runner, k_verbs) =
            crate::serve::verbs::tests::script_runner("dial-cp-place-k", r#"echo "box $*"; cat "$3/dockerfiles/web.Dockerfile" "$3/../web/F""#);
        let (l_runner, l_verbs) = crate::serve::verbs::tests::script_runner("dial-cp-place-l", r#"echo "local $*""#);
        let path = std::env::var("PATH").unwrap_or_default();
        let src = scratch("dial-cp-place-src");
        std::fs::create_dir_all(&src).unwrap();
        repo_with_branches(&src, "web");
        let cfg = src.join("cfg");
        std::fs::create_dir_all(cfg.join("dockerfiles")).unwrap();
        std::fs::write(cfg.join(crate::config::CONFIG_FILE), "[sandbox.web]\nfolder = \"../web\"\nimage = \"img\"\n").unwrap();
        std::fs::write(cfg.join("dockerfiles/web.Dockerfile"), "FROM x\n").unwrap();
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let capacity = |avail: u64, running: usize, caps: Option<Caps>| Capacity {
            runtimes: Capacity::default().runtimes,
            cpus: Some(8),
            mem_total: Some(32 * G),
            mem_available: Some(avail * G),
            disk_free: Some(400 * G),
            disk_total: Some(500 * G),
            running,
            caps,
            gpu: None,
        };
        let roomy = capacity(28, 0, None);
        let busy = capacity(4, 3, Some(Caps { instances: Some(1), ..Caps::default() }));
        let pair = Pair::with(
            "dial-cp-place",
            Vec::new(),
            |k| {
                write_for_test(k.member.as_ref().unwrap(), &Member { name: "box".into(), control_plane: "self".into(), ..Default::default() });
                k.verbs = Some(k_runner);
                k.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), path.clone())]));
                k.local_capacity = Some(Arc::new(move || roomy.clone()));
            },
            |l| {
                write_for_test(l.member.as_ref().unwrap(), &Member { name: "lap".into(), control_plane: "box".into(), ..Default::default() });
                l.verbs = Some(l_runner);
                l.local_capacity = Some(Arc::new(move || busy.clone()));
            },
        );
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let fleet_root = std::fs::canonicalize(pair.base.join("k-data/fleet/lap")).unwrap();
        let mut l = connect(&pair.l_dir);
        let (r, out, err) = verb(&mut l, "run", json!({"root": cfg, "env": {"PATH": path}, "sandbox": "web", "branch": "feature"}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(r.result.as_ref().unwrap().get("machine"), None, "{r:?}");
        let signed = "note: signed config `cfg` v1\n";
        assert_eq!((out, err.as_str()), (format!("local --in-process -C {} run --branch=feature --no-host -- web\n", cfg.display()), signed));
        assert!(!fleet_root.join("roots").exists() || std::fs::read_dir(fleet_root.join("roots")).unwrap().flatten().all(|e| e.file_name() == ".in"));
        let (r, out, err) = verb(&mut l, "run", json!({"root": cfg, "env": {"PATH": path}, "sandbox": "web", "branch": "feature", "place": true}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(r.result.as_ref().unwrap()["machine"], "box", "{r:?}");
        assert!(err.starts_with("placed on box ("), "{err}");
        let roots: Vec<_> =
            std::fs::read_dir(fleet_root.join("roots")).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != ".in").collect();
        assert_eq!(roots.len(), 1, "{roots:?}");
        let remote = fleet_root.join("roots").join(&roots[0]).join("cfg");
        assert_eq!(without_placement(&out).0, format!("box --in-process -C {} run --branch=feature --no-host -- web\nFROM x\nfeature\n", remote.display()));
        assert_eq!(git(&remote.join("../web"), &["symbolic-ref", "--short", "HEAD"]), "feature");
        drop(l);
        pair.finish();
        for dir in [src, l_verbs, k_verbs] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_members_run_stays_here_when_its_control_plane_is_unreachable() {
        use crate::serve::fleet::member::{Member, write_for_test};
        let (l_runner, l_verbs) = crate::serve::verbs::tests::script_runner("dial-cp-down-l", r#"echo "local $*""#);
        let pair = Pair::with(
            "dial-cp-down",
            Vec::new(),
            |k| write_for_test(k.member.as_ref().unwrap(), &Member { name: "box".into(), control_plane: "self".into(), ..Default::default() }),
            |l| {
                write_for_test(l.member.as_ref().unwrap(), &Member { name: "lap".into(), control_plane: "box".into(), ..Default::default() });
                l.verbs = Some(l_runner);
                l.link_transport = Some(Transport::new(|_, _| anyhow::bail!("ssh: connect to host box port 22: Connection refused")));
            },
        );
        pair.wait_box("box unreachable", |r| r["state"] == "unreachable");
        let cfg = pair.base.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let (r, out, err) = verb(&mut connect(&pair.l_dir), "run", json!({"root": cfg, "env": {}, "sandbox": "web", "place": true}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(r.result.as_ref().unwrap().get("machine"), None, "{r:?}");
        assert!(err.starts_with("note: the control plane `box` is unreachable (") && err.contains("): running here\n"), "{err}");
        assert_eq!(out, format!("local --in-process -C {} run --no-host -- web\n", cfg.display()));
        pair.finish();
        let _ = std::fs::remove_dir_all(&l_verbs);
    }

    #[test]
    fn the_end_behind_takes_the_newer_entries_and_follows_their_control_plane() {
        use crate::serve::fleet::member::ControlPlane;
        use crate::serve::fleet::membership::Op;
        let newer = Arc::new(Mutex::new(None));
        let kept = Arc::clone(&newer);
        let pair = Pair::build("dial-behind", Vec::new(), |_| {}, |_| {}, move |k_member, l_member| {
            let mut ahead = test_support::fleet_of("box", &[("lap", l_member), ("box", k_member)]);
            ahead.log.append(Op::ControlPlane { name: "lap".into() }, "lap", &test_support::key_of(l_member)).unwrap();
            test_support::write(k_member, &ahead);
            *kept.lock().unwrap() = Some(ahead);
        });
        let ahead = newer.lock().unwrap().take().unwrap();
        pair.wait_box("box connected after a redial", |r| connected(r) && pair.dialed.count.load(Ordering::SeqCst) >= 2);
        let l_member = pair.base.join("l-data/member.toml");
        assert_eq!(test_support::read(&l_member).unwrap(), ahead, "L took K's entries");
        assert_eq!(crate::serve::fleet::member::load(&l_member).unwrap().unwrap().control_plane(), ControlPlane::This, "L's control plane follows its log");
        assert_eq!(connect(&pair.l_dir).call("member.get", json!({})).unwrap().result.unwrap()["control_plane"], "self");
        pair.finish();
    }

    #[test]
    fn a_machine_with_no_membership_log_is_refused() {
        let pair = Pair::build("dial-no-log", Vec::new(), |_| {}, |_| {}, |k_member, l_member| {
            test_support::fleet_of("box", &[("lap", l_member), ("box", k_member)]);
            std::fs::remove_file(crate::serve::fleet::membership::path(k_member)).unwrap();
        });
        let row = pair.wait_box("box refused", |r| {
            r["state"] == "unreachable" && r["error"].as_str().is_some_and(|e| e.contains("membership log"))
        });
        let e = row["error"].as_str().unwrap();
        assert!(e.contains("in no fleet's membership log") && e.contains("machine add"), "{e}");
        pair.finish();
    }

    #[test]
    fn a_clash_refused_there_is_the_machines_error() {
        let pair = Pair::new("dial-clash", vec![Entry::ssh("lap", "me@lap")], |_| {});
        let row = pair.wait_box("box refused", |r| {
            r["state"] == "unreachable" && r["error"].as_str().is_some_and(|e| e.contains("already a machine here"))
        });
        assert!(row["error"].as_str().unwrap().contains("refused: `lap` is already a machine here (me@lap)"), "{row}");
        pair.finish();
    }

    #[test]
    fn this_host_follows_a_published_pin() {
        let base = scratch("dial-follow");
        std::fs::create_dir_all(&base).unwrap();
        let registry = base.join("machines.toml");
        crate::serve::machines::update(&registry, |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
        let box_member = base.join("box-data/member.toml");
        std::fs::create_dir_all(box_member.parent().unwrap()).unwrap();
        let lap_member = base.join("member.toml");
        let mut stored = test_support::fleet_of("box", &[("box", &box_member), ("lap", &lap_member)]);
        let pin = crate::serve::fleet::membership::Pin::Published { semver: "9.9.9".into(), sums_sha256: update::tests::sums_sha256("9.9.9") };
        stored.log.append(crate::serve::fleet::membership::Op::Build { version: 1, pin }, "box", &test_support::key_of(&box_member)).unwrap();
        for m in [&box_member, &lap_member] {
            test_support::write(m, &stored);
        }
        let hello: &'static str = Box::leak(format!("9.9.9 abc published {} control_plane", update::PLATFORM).into_boxed_str());
        let transport = Transport::new(move |_, _| {
            let (ours, theirs) = UnixStream::pair()?;
            let (r, w) = (theirs.try_clone()?, theirs);
            let identity = Identity::load(&box_member, "box")?;
            std::thread::spawn(move || {
                let spec = link::Spec { hello, ..LINK };
                let auth = proof::Auth { identity, expect: "lap".into(), log: |_| {} };
                link::opener_with(&spec, r, w, link::Endpoint { auth: Some(auth), ..link::Endpoint::default() }, |_| Ok(()))
            });
            Ok(Duplex::socket(ours))
        });
        let fake = Arc::new(update::tests::Fake::building(&format!("9.9.9 abc published {}", update::PLATFORM)));
        let mut o = opts(1, 60_000);
        o.machines = Some(registry);
        o.member = Some(base.join("member.toml"));
        o.link_transport = Some(transport);
        o.update_steps = Some(fake.clone());
        let dir = base.join("l");
        let daemon = spawn_daemon(&dir, o);
        let row = || {
            let rows = connect(&dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            rows[0].clone()
        };
        wait_for("box says it updated", Duration::from_secs(10), || row()["error"] == "updated to 9.9.9: handing off");
        assert!(fake.calls().first().is_some_and(|c| c.starts_with("fetch https://") && c.contains("v9.9.9")), "{:?}", fake.calls());
        assert!(fake.calls().iter().any(|c| c == "handoff "), "{:?}", fake.calls());
        assert!(connect(&dir).call("shutdown", json!({})).unwrap().error.is_none());
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_behind_machine_is_up_and_both_ends_say_so() {
        let pin = crate::serve::fleet::membership::Pin::Dev { semver: "9.9.9".into(), git: "zzz".into(), platform: "other/os".into(), sha256: [7; 32] };
        let pinned = pin.clone();
        let pair = Pair::build("dial-behind-pin", Vec::new(), |_| {}, |_| {}, move |k_member, l_member| {
            let mut stored = test_support::fleet_of("box", &[("lap", l_member), ("box", k_member)]);
            stored.log.append(crate::serve::fleet::membership::Op::Build { version: 1, pin: pinned }, "lap", &test_support::key_of(l_member)).unwrap();
            for m in [k_member, l_member] {
                test_support::write(m, &stored);
            }
        });
        let why = format!("dev build: can't run on {} (the fleet's build is {pin})", update::PLATFORM);
        let row = pair.wait_box("box connected and behind", |r| connected(r) && !r["behind"].is_null());
        assert_eq!((&row["behind"], &row["behind_here"]), (&json!(why), &Value::Null), "{row}");
        crate::serve::dts::assert_matches("MachineRow", &row);
        let lap_on_k = || {
            let rows = connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            rows.as_array().unwrap().iter().find(|r| r["name"] == "lap").cloned()
        };
        wait_for("lap connected on box", Duration::from_secs(10), || lap_on_k().is_some_and(|r| connected(&r)));
        let lap = lap_on_k().unwrap();
        assert_eq!((&lap["behind"], &lap["behind_here"]), (&Value::Null, &json!(why)), "{lap}");
        let mut watch = connect(&pair.l_dir);
        let own = pair.base.join("l-own");
        std::fs::create_dir_all(&own).unwrap();
        watch.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        watch.call("instances.watch", json!({"dir": own, "machines": true})).unwrap();
        let seen = snapshot_where(&mut watch, "box behind", |p| named(&p["machines"], "box").is_some_and(|m| !m["behind"].is_null()));
        assert_eq!(named(&seen["machines"], "box").unwrap()["behind"], json!(why));
        drop(watch);
        pair.finish();
    }

    fn snapshot_where(conn: &mut Conn, what: &str, pick: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let n = conn.next_notification(left).unwrap().unwrap_or_else(|| panic!("no snapshot: {what}"));
            if n.method == "instances.snapshot" && pick(&n.params) {
                return n.params;
            }
        }
    }

    fn tagged(params: &Value, machine: &str) -> Vec<String> {
        let rows = params["instances"].as_array().cloned().unwrap_or_default();
        rows.iter().filter(|r| r["machine"] == machine).map(|r| r["name"].as_str().unwrap_or_default().to_string()).collect()
    }

    #[test]
    fn a_member_sees_the_fleet_through_its_control_plane() {
        let base_remotes = scratch("dial-via-files");
        std::fs::create_dir_all(&base_remotes).unwrap();
        let (k_remotes, l_remotes) = (base_remotes.join("k-remotes.json"), base_remotes.join("l-remotes.json"));
        let x_root = PathBuf::from("/x/root");
        let x_rows = json!({"dir": x_root, "instances": [{"name": "x-1", "root": x_root}], "sandboxes": [], "services": []});
        let x = crate::serve::snapshots::Machine {
            name: "x".into(),
            roots: vec![x_root.clone()],
            rows: [(x_root.clone(), Arc::new(x_rows))].into(),
            seen: Some(1_761_566_400),
            ..Default::default()
        };
        crate::serve::machines::saved::save(&k_remotes, &crate::serve::machines::saved::of(&[x], 0)).unwrap();
        let pair = Pair::with(
            "dial-via",
            vec![Entry::ssh("x", "me@x")],
            |k| {
                let control_plane = crate::serve::fleet::member::Member { name: "box".into(), control_plane: "self".into(), ..Default::default() };
                crate::serve::fleet::member::write_for_test(k.member.as_ref().unwrap(), &control_plane);
                k.remotes = Some(k_remotes.clone());
            },
            |l| {
                let member = crate::serve::fleet::member::Member { name: "lap".into(), control_plane: "box".into(), ..Default::default() };
                crate::serve::fleet::member::write_for_test(l.member.as_ref().unwrap(), &member);
                l.remotes = Some(l_remotes.clone());
                l.join = Some(Arc::new(|dir, view| {
                    let mut list = fake_join()(dir, view);
                    let mut row = crate::serve::snapshots::tests::row("lap-1", true, None);
                    row.root = Some(dir.display().to_string());
                    list.snapshot.instances.push(row);
                    list
                }));
            },
        );
        pair.wait_box("box connected", connected);

        let l_root = pair.base.join("l-root");
        std::fs::create_dir_all(&l_root).unwrap();
        let mut l = connect(&pair.l_dir);
        l.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        l.call("instances.watch", json!({"dir": l_root, "machines": true})).unwrap();
        let seen = snapshot_where(&mut l, "x's rows through box", |p| !tagged(p, "x").is_empty() && !tagged(p, "box").is_empty());
        assert_eq!(tagged(&seen, "x"), ["x-1"]);
        assert!(tagged(&seen, "box").iter().all(|n| n == "web-1"), "one per root of box that has answered: {seen}");
        let x = named(&seen["machines"], "x").unwrap();
        assert_eq!((&x["via"], &x["target"], &x["state"]), (&json!("box"), &Value::Null, &json!("unreachable")));
        assert_eq!(named(&seen["machines"], "box").unwrap()["via"], Value::Null);
        crate::serve::dts::assert_matches("SnapshotMachine", &x);

        let mut k = connect(&pair.k_dir);
        k.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        k.call("instances.watch", json!({"dir": pair.k_own, "machines": true})).unwrap();
        snapshot_where(&mut k, "lap's rows on K", |p| !tagged(p, "lap").is_empty());
        l.call("instances.watch", json!({"dir": l_root, "machines": true})).unwrap();
        let until = Instant::now() + Duration::from_millis(1500);
        let mut pushes = 0;
        while Instant::now() < until {
            let Some(n) = l.next_notification(Duration::from_millis(200)).unwrap() else { continue };
            if n.method == "instances.snapshot" {
                pushes += 1;
                assert!(tagged(&n.params, "lap").is_empty(), "lap's own rows came back: {}", n.params);
                assert!(named(&n.params["machines"], "lap").is_none(), "{}", n.params);
                assert_eq!(tagged(&n.params, "x"), ["x-1"]);
            }
        }
        assert!(pushes > 0, "no push after the re-watch");
        let api_to = |socket: &Path, name: &str| {
            let stream = link::connect(socket, channel::API).unwrap();
            let duplex = crate::serve::machines::ssh::Duplex::socket(stream);
            crate::serve::machines::link::handshake(name, duplex, Duration::from_secs(10), crate::serve::machines::link::Over::Link).unwrap()
        };
        let mut lap_on_k = api_to(&endpoint::fleet_socket(&pair.l_dir, "box"), "box");
        let rows = lap_on_k.conn.call("roots.list", json!({})).unwrap().result.unwrap();
        let k_fleet = rows.as_array().unwrap().iter().find(|r| r["fleet"] == true).unwrap()["root"].clone();
        lap_on_k.conn.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        let r = lap_on_k.conn.call("instances.watch", json!({"dir": k_fleet, "machines": true})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let pushed = snapshot_where(&mut lap_on_k.conn, "K's push to lap", |_| true);
        assert_eq!(tagged(&pushed, "x"), ["x-1"], "{pushed}");
        assert!(tagged(&pushed, "lap").is_empty() && named(&pushed["machines"], "lap").is_none(), "{pushed}");

        let rows = connect(&pair.l_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
        let row = named(&rows, "x").unwrap();
        assert_eq!((&row["kind"], &row["via"], &row["state"], &row["target"]), (&json!("routed"), &json!("box"), &json!("unreachable"), &Value::Null));
        assert_eq!(row["roots"], json!([]), "x's view has no sandboxes rows");
        crate::serve::dts::assert_matches("MachineRow", &row);
        assert_eq!(x["kind"], "routed");
        let info = connect(&pair.l_dir).call("machines.get", json!({"name": "x"})).unwrap().result.unwrap();
        assert_eq!(
            info,
            json!({"name": "x", "kind": "routed", "target": null, "command": null, "roots": [], "default_root": null, "listed": true, "agent": false, "host_terminals": false})
        );
        let e = connect(&pair.l_dir).call("machines.set", json!({"name": "x", "agent": true})).unwrap().error.unwrap();
        assert!(e.code == "failed" && e.message.contains("no key to grant agent by"), "{e:?}");
        let r = connect(&pair.l_dir).call("machines.set", json!({"name": "x", "agent": false})).unwrap();
        assert!(r.error.is_none(), "nothing to withdraw: {r:?}");
        let e = connect(&pair.l_dir).call("instances.list", json!({"dir": x_root, "machine": "x"})).unwrap().error.unwrap();
        assert!(e.code == "failed" && e.message.starts_with("x: unreachable: no link to `x` is up"), "{e:?}");
        let add = json!({"dir": x_root, "instance": "x-1", "spec": "3000", "machine": "x"});
        let e = connect(&pair.l_dir).call("forwards.add", add).unwrap().error.unwrap();
        assert_eq!(e.message, "this daemon runs no forwards", "served here, not refused");
        let (r, ..) = verb(&mut connect(&pair.l_dir), "stop", json!({"root": x_root, "env": {}, "instance": "x-1", "machine": "x"}));
        let e = r.error.unwrap();
        assert!(e.code == "failed" && e.message.starts_with("x: unreachable: no link to `x` is up"), "{e:?}");
        assert_eq!(connect(&pair.l_dir).call("machines.get", json!({"name": "nope"})).unwrap().error.unwrap().code, "not-found");

        let fleet_root = std::fs::canonicalize(pair.base.join("l-data/fleet/box")).unwrap();
        let mut k_on_l = api_to(&endpoint::fleet_socket(&pair.k_dir, "lap"), "lap");
        k_on_l.conn.call("subscribe", json!({"topics": ["instances"]})).unwrap();
        let e = k_on_l.conn.call("instances.watch", json!({"dir": fleet_root, "machines": true})).unwrap().error.unwrap();
        assert_eq!(e.code, "denied", "{e:?}");
        assert!(!l_remotes.exists(), "a member saves no remotes");
        drop((l, k, k_on_l, lap_on_k));
        pair.finish();
        let _ = std::fs::remove_dir_all(&base_remotes);
    }

    fn fleet_pair(tag: &str, k_control_plane: &str, l_control_plane: &str) -> Pair {
        use crate::serve::fleet::member::{Member, write_for_test};
        let control_plane = if l_control_plane == "self" { "lap" } else { "box" };
        let (k_control_plane, l_control_plane) = (k_control_plane.to_string(), l_control_plane.to_string());
        Pair::build(
            tag,
            vec![Entry::ssh("x", "me@x")],
            move |k| write_for_test(k.member.as_ref().unwrap(), &Member { name: "box".into(), control_plane: k_control_plane, ..Default::default() }),
            move |l| write_for_test(l.member.as_ref().unwrap(), &Member { name: "lap".into(), control_plane: l_control_plane, ..Default::default() }),
            |k_member, l_member| {
                test_support::fleet_of(control_plane, &[("lap", l_member), ("box", k_member)]);
            },
        )
    }

    pub(crate) fn member_and_registry(pair: &Pair, who: &str) -> (crate::serve::fleet::member::ControlPlane, Vec<String>) {
        let data = pair.base.join(format!("{who}-data"));
        let control_plane = crate::serve::fleet::member::load(&data.join("member.toml")).unwrap().unwrap().control_plane();
        let names = crate::serve::machines::load(&data.join("machines.toml")).unwrap().into_iter().map(|e| e.name).collect();
        (control_plane, names)
    }

    pub(crate) fn lap_on_k(pair: &Pair) -> Option<Value> {
        named(&connect(&pair.k_dir).call("machines.list", Value::Null).unwrap().result.unwrap(), "lap")
    }

    #[test]
    fn the_authoritys_rm_of_a_member_revokes_and_removes_it() {
        use crate::serve::fleet::member::ControlPlane;
        let pair = fleet_pair("dial-rm", "lap", "self");
        pair.wait_box("box connected", connected);
        let r = connect(&pair.l_dir).call("machines.rm", json!({"name": "box"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let answer = r.result.unwrap();
        let removed = json!({"name": "box", "control_plane": "lap", "leave": "told", "error": null, "forgot": [], "missed": []});
        assert_eq!(
            answer,
            json!({"type": "revoked", "name": "box", "change": "revoke `box`", "pushed": ["box"], "unpushed": [], "removed": removed, "error": null})
        );
        crate::serve::dts::assert_variant("MachineRmRevoked", &answer);
        assert_eq!(member_and_registry(&pair, "k"), (ControlPlane::None, vec![]), "K left: no control plane, no entries");
        assert!(test_support::read(&pair.base.join("k-data/member.toml")).is_none(), "K dropped its log");
        assert_eq!(member_and_registry(&pair, "l"), (ControlPlane::This, vec![]), "L unlinked it");
        let l_log = test_support::read(&pair.base.join("l-data/member.toml")).unwrap();
        assert!(l_log.log.revoked_name("box"), "L's log revokes box");
        wait_for("lap gone on K", Duration::from_secs(10), || lap_on_k(&pair).is_none());
        let r = connect(&pair.l_dir).call("machines.rm", json!({"name": "box"})).unwrap().result.unwrap();
        assert_eq!((&r["pushed"], &r["removed"]["leave"]), (&json!([]), &json!("unreachable")));
        assert_eq!(test_support::read(&pair.base.join("l-data/member.toml")).unwrap(), l_log, "signed once");
        pair.finish();
    }

    #[test]
    fn fleet_forget_from_a_non_control_plane_peer_is_refused() {
        use crate::serve::fleet::member::ControlPlane;
        let pair = fleet_pair("dial-forget", "self", "box");
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let api_to = |socket: &Path, name: &str| {
            let stream = link::connect(socket, channel::API).unwrap();
            let duplex = crate::serve::machines::ssh::Duplex::socket(stream);
            crate::serve::machines::link::handshake(name, duplex, Duration::from_secs(10), crate::serve::machines::link::Over::Link).unwrap()
        };
        let mut lap = api_to(&endpoint::fleet_socket(&pair.l_dir, "box"), "box");
        for (method, params) in [("fleet.forget", json!({"name": "x"})), ("fleet.leave", json!({}))] {
            let e = lap.conn.call(method, params.clone()).unwrap().error.unwrap();
            assert_eq!(e.code, "denied", "{method}: {e:?}");
            let e = connect(&pair.k_dir).call(method, params).unwrap().error.unwrap();
            assert_eq!(e.code, "denied", "{method} from a local client: {e:?}");
        }
        let e = lap.conn.call("fleet.rm", json!({"name": "box"})).unwrap().error.unwrap();
        assert_eq!(e.code, "denied");
        assert!(e.message.contains("`box`: its key isn't revoked in the control plane's membership log"), "{}", e.message);
        assert_eq!(member_and_registry(&pair, "k"), (ControlPlane::This, vec!["x".to_string()]), "nothing changed on K");
        let e = connect(&pair.l_dir).call("machines.rm", json!({"name": "box"})).unwrap().error.unwrap();
        assert_eq!(e.code, "denied");
        let mut k = api_to(&endpoint::fleet_socket(&pair.k_dir, "lap"), "lap");
        let e = k.conn.call("fleet.forget", json!({"name": "nobody"})).unwrap().error.unwrap();
        assert!(e.code == "denied" && e.message.contains("follows a revoke"), "{e:?}");
        drop((lap, k));
        pair.finish();
    }

    #[test]
    fn a_member_leaves_its_fleet() {
        use crate::serve::fleet::member::ControlPlane;
        let pair = fleet_pair("dial-leave", "self", "box");
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let r = connect(&pair.l_dir).call("machines.rm", json!({"name": "lap"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let mut answer = r.result.unwrap();
        crate::serve::dts::assert_variant("MachineRmLeft", &answer);
        let missed = answer["removed"]["missed"].take();
        assert_eq!(missed.as_array().map(|m| m.iter().map(|m| m["name"].clone()).collect::<Vec<_>>()), Some(vec![json!("x")]));
        assert_eq!(
            answer,
            json!({
                "type": "left", "name": "lap", "control_plane": "box", "error": null, "dropped": ["box"], "proposed": null,
                "removed": {"name": "lap", "control_plane": "box", "leave": "leaving", "error": null, "forgot": [], "missed": null},
            })
        );
        assert_eq!(member_and_registry(&pair, "l"), (ControlPlane::None, vec![]), "L left");
        assert_eq!(member_and_registry(&pair, "k"), (ControlPlane::This, vec!["x".to_string()]), "K stays the control plane");
        wait_for("lap gone on K", Duration::from_secs(10), || lap_on_k(&pair).is_none());
        assert_eq!(connect(&pair.l_dir).call("member.get", json!({})).unwrap().result.unwrap()["control_plane"], Value::Null);
        let e = connect(&pair.l_dir).call("machines.rm", json!({"name": "lap"})).unwrap().error.unwrap();
        assert_eq!(e.code, "failed");
        pair.finish();
    }

    struct Trio {
        base: PathBuf,
        a_dir: PathBuf,
        k_dir: PathBuf,
        b_dir: PathBuf,
        a_member: PathBuf,
        k_member: PathBuf,
        b_member: PathBuf,
        dialed: Vec<Arc<Dialed>>,
        daemons: Vec<std::thread::JoinHandle<Result<Exit>>>,
    }

    impl Trio {
        fn new(tag: &str, introduced: bool) -> Trio {
            Trio::build(tag, introduced, None, |_, _, _| {})
        }

        fn with_control_plane(tag: &str) -> Trio {
            Trio::build(tag, false, Some("box"), |_, _, _| {})
        }

        fn build(tag: &str, introduced: bool, control_plane: Option<&str>, set: impl FnOnce(&mut Options, &mut Options, &mut Options)) -> Trio {
            use crate::serve::fleet::member::{Member, write_for_test};
            use crate::serve::fleet::identity::Signer;
            use crate::serve::fleet::membership::Introduction;
            let base = scratch(tag);
            let (a_dir, k_dir, b_dir) = (base.join("a"), base.join("k"), base.join("b"));
            let (mut a_opts, _) = daemon_opts(&base, "a");
            let (mut k_opts, _) = daemon_opts(&base, "k");
            let (mut b_opts, b_data) = daemon_opts(&base, "b");
            let (_, m_data) = daemon_opts(&base, "m");
            let (a_member, k_member, b_member) = (a_opts.member.clone().unwrap(), k_opts.member.clone().unwrap(), b_opts.member.clone().unwrap());
            let m_member = m_data.join("member.toml");
            for peer in ["lap", "box"] {
                std::fs::create_dir_all(b_data.join("fleet").join(peer)).unwrap();
            }
            set(&mut a_opts, &mut k_opts, &mut b_opts);
            let members: [(&str, &Path); 4] = [("lap", &a_member), ("box", &k_member), ("b", &b_member), ("m", &m_member)];
            if introduced {
                for (name, toml) in members {
                    write_for_test(toml, &Member { name: name.into(), ..Default::default() });
                }
                let pk = |t: &Path| test_support::key_of(t).public_key();
                let mut s = test_support::fleet("b", &test_support::key_of(&b_member), "box", &[("box", pk(&k_member)), ("m", pk(&m_member))]);
                let genesis = s.log.membership().unwrap().genesis;
                s.introduce(Introduction::sign(&genesis, "lap", pk(&a_member), "box", &test_support::key_of(&k_member))).unwrap();
                for (_, toml) in members {
                    test_support::write(toml, &s);
                }
            } else {
                test_support::fleet_of(control_plane.unwrap_or("box"), &members);
            }
            if let Some(control_plane) = control_plane {
                for (name, toml) in members {
                    let mut m = crate::serve::fleet::member::load(toml).unwrap().unwrap();
                    m.control_plane = if name == control_plane { "self" } else { control_plane }.into();
                    write_for_test(toml, &m);
                }
            }
            crate::serve::machines::update(a_opts.machines.as_ref().unwrap(), |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
            crate::serve::machines::update(k_opts.machines.as_ref().unwrap(), |e| e.push(Entry::ssh("b", "me@b"))).unwrap();
            let (to_k, a_dialed) = peer_transport(&k_dir, &k_member);
            let (to_b, k_dialed) = peer_transport(&b_dir, &b_member);
            a_opts.link_transport = Some(to_k);
            k_opts.link_transport = Some(to_b);
            let mut daemons = Vec::new();
            for (dir, o) in [(&b_dir, b_opts), (&k_dir, k_opts), (&a_dir, a_opts)] {
                daemons.push(spawn_daemon(dir, o));
                drop(connect(dir));
            }
            let trio = Trio { base, a_dir, k_dir, b_dir, a_member, k_member, b_member, dialed: vec![a_dialed, k_dialed], daemons };
            for (dir, name) in [(&trio.a_dir, "box"), (&trio.k_dir, "b"), (&trio.k_dir, "lap"), (&trio.b_dir, "box")] {
                wait_for(&format!("{name} connected on {}", dir.display()), Duration::from_secs(10), || {
                    named(&connect(dir).call("machines.list", Value::Null).unwrap().result.unwrap(), name).is_some_and(|r| connected(&r))
                });
            }
            trio
        }

        fn fleet_root(&self, who: &str, peer: &str) -> PathBuf {
            let root = self.base.join(format!("{who}-data/fleet/{peer}"));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::canonicalize(root).unwrap()
        }

        fn finish(self) {
            for dir in [&self.a_dir, &self.k_dir, &self.b_dir] {
                assert!(connect(dir).call("shutdown", json!({})).unwrap().error.is_none());
            }
            for daemon in self.daemons {
                assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
            }
            for d in &self.dialed {
                d.cut();
            }
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn open_routed(dir: &Path, member_toml: &Path, header: &route::Header) -> Result<UnixStream> {
        let (sealed, keys) = route::open(dir, header, &test_support::key_of(member_toml), &test_support::read(member_toml).unwrap(), route::OPENING)?;
        let (plain, pumped) = UnixStream::pair()?;
        std::thread::spawn(move || crate::serve::fleet::session::pump(pumped, sealed, keys));
        Ok(plain)
    }

    fn routed_api(stream: UnixStream, dest: &str) -> crate::serve::machines::link::Link {
        use crate::serve::machines::link;
        link::handshake(dest, Duplex::socket(stream), Duration::from_secs(10), link::Over::Link).unwrap()
    }

    fn path(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_routed_api_stream_is_served_as_its_origins() {
        let trio = Trio::new("route-api", false);
        for (dir, member, origin, dest, data) in [
            (&trio.a_dir, &trio.a_member, "lap", "b", "b"),
            (&trio.b_dir, &trio.b_member, "b", "lap", "a"),
        ] {
            let header = route::Header::new(origin, Channel::Api, path(&["box", dest]));
            let mut api = routed_api(open_routed(dir, member, &header).unwrap(), dest);
            let own = trio.fleet_root(data, origin);
            let r = api.conn.call("instances.list", json!({"dir": own})).unwrap();
            assert!(r.error.is_none(), "{origin} → {dest}: {r:?}");
            let e = api.conn.call("instances.list", json!({"dir": trio.fleet_root(data, "box")})).unwrap().error.unwrap();
            assert_eq!(e.code, "denied", "{origin} → {dest}: the relay's fleet root isn't the origin's: {e:?}");
            let r = api.conn.call("roots.list", json!({})).unwrap().result.unwrap();
            let fleet = r.as_array().unwrap().iter().find(|r| r["fleet"] == true).unwrap()["root"].clone();
            assert_eq!(fleet, json!(own), "{origin} → {dest}");
        }
        trio.finish();
    }

    #[test]
    fn a_relay_cannot_open_a_stream_as_another_member() {
        let trio = Trio::new("route-forged", false);
        let k_key = test_support::key_of(&trio.k_member);
        let k_log = test_support::read(&trio.k_member).unwrap();
        for (p, want) in [
            (&["box", "b"][..], "is refused: `b`: `lap` proved key"),
            (&["b"][..], "is refused: `b`: the routed stream from `lap` to `b`: it came from `box`, not from `lap`"),
        ] {
            let header = route::Header::new("lap", Channel::Api, path(p));
            let stream = link::connect(&endpoint::fleet_socket(&trio.k_dir, "b"), channel::ROUTE).unwrap();
            let (mut r, mut w) = (&stream, &stream);
            route::write_header(&mut w, &header).unwrap();
            let e = format!("{:#}", route::origin_side(&mut r, &mut w, &header, &k_key, &k_log).err().expect("refused"));
            assert!(e.contains(want), "{p:?}: {e}");
        }
        trio.finish();
    }

    #[test]
    fn a_relay_refuses_a_hop_that_isnt_up_not_agent_streams() {
        let trio = Trio::new("route-refused", false);
        let header = route::Header::new("lap", Channel::Api, path(&["box", "m"]));
        let e = format!("{:#}", open_routed(&trio.a_dir, &trio.a_member, &header).unwrap_err());
        assert_eq!(e, "the routed stream with `m` is refused: `box`: the routed stream from `lap` to `m`: `m` has no link to this host");
        let agent = route::Header::new("lap", Channel::Agent, path(&["box", "b"]));
        let stream = open_routed(&trio.a_dir, &trio.a_member, &agent).unwrap();
        assert_eq!(status_byte(&stream), Some(crate::serve::fleet::agent::NOT_SERVING));
        trio.finish();
    }

    fn status_byte(stream: &UnixStream) -> Option<u8> {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b = [0u8; 1];
        (&mut &*stream).read_exact(&mut b).ok().map(|()| b[0])
    }

    fn ping_agent(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("agent.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for mut c in listener.incoming().flatten() {
                let mut ping = [0u8; 4];
                if c.read_exact(&mut ping).is_ok() {
                    let _ = c.write_all(b"pong");
                }
            }
        });
        path
    }

    fn ping(socket: &Path) -> [u8; 4] {
        let mut c = UnixStream::connect(socket).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        c.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).unwrap();
        got
    }

    fn grants_in_graph(dir: &Path, member: &str, grantees: &[&str]) -> bool {
        let g = connect(dir).call("graph.get", json!({})).unwrap().result.unwrap();
        g["reports"].as_array().unwrap().iter().any(|r| r["report"]["member"] == member && r["report"]["agent"] == json!(grantees))
    }

    fn links_in_graph(dir: &Path, member: &str, peers: &[&str]) -> bool {
        let g = connect(dir).call("graph.get", json!({})).unwrap().result.unwrap();
        g["reports"].as_array().unwrap().iter().filter(|r| r["report"]["member"] == member).any(|r| {
            let links = r["report"]["links"].as_array().cloned().unwrap_or_default();
            peers.iter().all(|p| links.iter().any(|l| l["peer"] == *p && l["state"] == "connected"))
        })
    }

    #[test]
    fn a_routed_member_reaches_the_agent_of_a_member_granting_it() {
        let base = scratch("route-agent-fake");
        let agent = ping_agent(&base);
        let trio = Trio::build("route-agent", false, Some("box"), |a, _, _| {
            a.host_agent = Some(Arc::new(move || Some(agent.clone())));
        });
        let socket = endpoint::route_agent_socket(&trio.b_dir, "lap");
        let set = |on: bool| {
            let r = connect(&trio.a_dir).call("machines.set", json!({"name": "b", "agent": on})).unwrap();
            assert!(r.error.is_none(), "{r:?}");
        };
        set(true);
        wait_for("B binds agent-route-lap.sock", Duration::from_secs(15), || socket.exists());
        assert_eq!(&ping(&socket), b"pong", "lap's agent, through K");
        assert_eq!(endpoint::agent_sockets(&trio.b_dir), [socket.clone()]);
        assert!(!endpoint::route_agent_socket(&trio.k_dir, "lap").exists() && !endpoint::link_agent_socket(&trio.k_dir, "lap").exists());
        set(false);
        wait_for("B unbinds it", Duration::from_secs(15), || !socket.exists());
        trio.finish();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_relays_agent_grant_does_not_reach_past_it() {
        let base = scratch("route-agent-relay-fake");
        let agent = ping_agent(&base);
        let trio = Trio::build("route-agent-relay", false, Some("box"), |a, _, _| {
            a.host_agent = Some(Arc::new(move || Some(agent.clone())));
        });
        let r = connect(&trio.a_dir).call("machines.set", json!({"name": "box", "agent": true})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let k_agent = endpoint::link_agent_socket(&trio.k_dir, "lap");
        wait_for("K binds agent-link-lap.sock", Duration::from_secs(15), || k_agent.exists());
        assert_eq!(&ping(&k_agent), b"pong");
        wait_for("B holds lap's report granting box", Duration::from_secs(15), || grants_in_graph(&trio.b_dir, "lap", &["box"]));
        let header = route::Header::new("b", Channel::Agent, path(&["box", "lap"]));
        let stream = open_routed(&trio.b_dir, &trio.b_member, &header).unwrap();
        assert_eq!(status_byte(&stream), Some(crate::serve::fleet::agent::NOT_SERVING));
        assert!(!endpoint::route_agent_socket(&trio.b_dir, "lap").exists(), "lap's report doesn't list b");
        assert!(!endpoint::route_agent_socket(&trio.k_dir, "lap").exists(), "covered by K's agent-link");
        trio.finish();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_dialer_reaches_the_agent_of_the_machine_it_dialed_when_granted() {
        let base = scratch("dial-agent-inbound-fake");
        let agent = ping_agent(&base);
        let pair = Pair::with(
            "dial-agent-inbound",
            Vec::new(),
            |k| k.host_agent = Some(Arc::new(move || Some(agent.clone()))),
            |_| {},
        );
        pair.wait_box("box connected", connected);
        let r = connect(&pair.k_dir).call("machines.set", json!({"name": "lap", "agent": true})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let socket = endpoint::route_agent_socket(&pair.l_dir, "box");
        wait_for("L binds agent-route-box.sock", Duration::from_secs(15), || socket.exists());
        assert!(!endpoint::route_socket(&pair.l_dir, "box").exists(), "box is linked: no route");
        assert_eq!(&ping(&socket), b"pong", "K's agent, over L's link");
        assert!(endpoint::agent_sockets(&pair.k_dir).is_empty(), "K binds none: lap grants it nothing");
        let r = connect(&pair.k_dir).call("machines.set", json!({"name": "lap", "agent": false})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        wait_for("L unbinds it", Duration::from_secs(15), || !socket.exists());
        pair.finish();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_member_without_a_link_is_reached_through_its_route_socket() {
        use crate::serve::fleet::cred::{self, tests::req};
        use crate::serve::fleet::graph::{LinkReport, Report, sign_report};
        use crate::serve::fleet::reports::{Reports, Signed};
        use crate::serve::machines::link::{Over, handshake};
        use crate::serve::snapshots::LinkState;
        let trio = Trio::with_control_plane("route-socket");
        let m_member = trio.base.join("m-data/member.toml");
        let genesis = test_support::read(&trio.a_member).unwrap().log.membership().unwrap().genesis;
        let links = ["lap", "box", "b"].map(|p| LinkReport { peer: p.into(), dials: false, state: LinkState::Connected, since_ms: 1 }).to_vec();
        let report = Report { member: "m".into(), trust: Default::default(), always_on: true, links, agent: vec![] };
        let later = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64 + 3_600_000;
        let (statement, report) = sign_report(&test_support::key_of(&m_member), &genesis, &report, 0, later);
        let mut k = routed_api(link::connect(&endpoint::fleet_socket(&trio.b_dir, "box"), channel::API).unwrap(), "box");
        let params = serde_json::to_value(Reports { reports: vec![Signed { statement, report }] }).unwrap();
        let r = k.conn.call("fleet.graph", params).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let (to_b, to_m) = (endpoint::route_socket(&trio.a_dir, "b"), endpoint::route_socket(&trio.a_dir, "m"));
        wait_for("A's route sockets for b and m", Duration::from_secs(15), || to_b.exists() && to_m.exists());
        wait_for("A holds box's report linking lap and b", Duration::from_secs(15), || {
            links_in_graph(&trio.a_dir, "box", &["lap", "b"])
        });
        assert!(!endpoint::route_socket(&trio.a_dir, "box").exists(), "box is linked: its fleet socket serves");

        let mut api = routed_api(route::connect(&trio.a_dir, "b", channel::API).unwrap(), "b");
        let r = api.conn.call("instances.list", json!({"dir": trio.fleet_root("b", "lap")})).unwrap();
        assert!(r.error.is_none(), "served as lap's at b: {r:?}");

        let stream = route::connect(&trio.a_dir, "m", channel::API).unwrap();
        let e = match handshake("m", Duplex::socket(stream), Duration::from_secs(20), Over::Link) {
            Ok(_) => panic!("no path to `m` opens"),
            Err(e) => e.to_string(),
        };
        for want in [
            "no path to `m` opened: via m: no link to `m` is up here",
            "via box → m: the routed stream with `m` is refused: `box`: the routed stream from `lap` to `m`: `m` has no link to this host",
            "via box → b → m: the routed stream with `m` is refused: `b`:",
            "(failed)",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }

        let ask = |member: &str| cred::request(&cred::open(&trio.a_dir, member).unwrap(), &req("wire")).unwrap();
        let wire = ask("b");
        assert!(wire.why.as_deref().is_some_and(|w| w.starts_with("bad wire request")), "a routed CRED stream reaches b's wire handler: {wire:?}");
        let refused = ask("m");
        assert!(!refused.ok && refused.why.as_deref().is_some_and(|w| w.starts_with("no path to `m` opened")), "{refused:?}");
        drop((k, api));
        trio.finish();
    }

    #[test]
    fn a_routed_machine_takes_quick_calls_and_verbs() {
        let (b_runner, b_verbs) = crate::serve::verbs::tests::script_runner("route-machine-b", r#"echo "b $*""#);
        let trio = Trio::build("route-machine", false, Some("box"), |_, _, b| {
            b.verbs = Some(b_runner);
            b.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), std::env::var("PATH").unwrap_or_default())]));
            let state = b.state.clone().unwrap();
            let root = std::fs::canonicalize(state.parent().unwrap().join("fleet/lap")).unwrap();
            let toml = format!(
                "[instance.b-1]\ninstance_id = \"id-b\"\nsandbox = \"web\"\ncontainer = \"devsandbox-b-1\"\nfolder = \"/w\"\n\
                 workspace = \"/w\"\ncreated_unix = 1\nconfig_dir = {:?}\n",
                root.to_str().unwrap()
            );
            std::fs::write(state, toml).unwrap();
        });
        let rows = || connect(&trio.a_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
        wait_for("b routed and connected on A", Duration::from_secs(15), || named(&rows(), "b").is_some_and(|r| connected(&r)));
        let b = named(&rows(), "b").unwrap();
        assert_eq!((&b["kind"], &b["via"], &b["target"], &b["agent"]), (&json!("routed"), &json!("box"), &Value::Null, &json!(false)));
        crate::serve::dts::assert_matches("MachineRow", &b);
        let mut a = connect(&trio.a_dir);
        let info = a.call("machines.get", json!({"name": "b"})).unwrap().result.unwrap();
        assert_eq!((&info["kind"], &info["target"]), (&json!("routed"), &Value::Null));

        let own = trio.fleet_root("b", "lap");
        let r = a.call("instances.list", json!({"dir": own, "machine": "b"})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let e = a.call("instances.list", json!({"dir": trio.fleet_root("b", "box"), "machine": "b"})).unwrap().error.unwrap();
        assert_eq!(e.code, "denied", "B's trust for lap, not for the relay: {e:?}");
        let (r, out, _) = verb(&mut a, "stop", json!({"root": own, "env": {}, "instance": "b-1", "machine": "b"}));
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(out, format!("b --in-process -C {} stop --no-host -- b-1\n", own.display()));
        let r = a.call("instances.resolve", json!({"name": "b-1", "machines": true})).unwrap().result.unwrap();
        assert_eq!(r["matches"], json!(["b/b-1"]), "{r}");

        let r = a.call("machines.set", json!({"name": "b", "agent": true})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let grants = crate::serve::fleet::member::load(&trio.a_member).unwrap().unwrap().agent;
        let b_key = crate::serve::fleet::identity::Signer::public_key(&test_support::key_of(&trio.b_member));
        assert_eq!(grants, [crate::serve::fleet::member::Grant { name: "b".into(), key: b_key }]);
        assert_eq!(named(&rows(), "b").unwrap()["agent"], true);
        assert_eq!(a.call("machines.get", json!({"name": "b"})).unwrap().result.unwrap()["agent"], true);
        drop(a);
        trio.finish();
        let _ = std::fs::remove_dir_all(&b_verbs);
    }

    #[test]
    fn an_introduced_origin_is_served_capped() {
        let trio = Trio::new("route-capped", true);
        let header = route::Header::new("lap", Channel::Api, path(&["box", "b"]));
        let mut api = routed_api(open_routed(&trio.a_dir, &trio.a_member, &header).unwrap(), "b");
        let r = api.conn.call("instances.list", json!({"dir": trio.fleet_root("b", "lap")})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let e = api.conn.call("fleet.propose", json!({"op": {"kind": "revoke", "name": "m"}})).unwrap().error.unwrap();
        assert!(e.code == "denied" && e.message.contains("capped"), "{e:?}");
        trio.finish();
    }

    fn call(dir: &Path, method: &str, params: Value) -> std::result::Result<Value, (String, String)> {
        let r = connect(dir).call(method, params).unwrap();
        match r.error {
            Some(e) => Err((e.code, e.message)),
            None => Ok(r.result.unwrap_or(Value::Null)),
        }
    }

    fn routed_up(dir: &Path, name: &str) -> bool {
        named(&call(dir, "machines.list", Value::Null).unwrap(), name).is_some_and(|r| r["kind"] == "routed" && connected(&r))
    }

    #[test]
    fn a_proposal_reaches_the_authority_over_a_route() {
        let trio = Trio::with_control_plane("route-propose");
        wait_for("lap routed and connected on B", Duration::from_secs(15), || routed_up(&trio.b_dir, "lap"));
        let r = call(&trio.b_dir, "machines.rm", json!({"name": "m"})).unwrap();
        assert_eq!(r, json!({"type": "proposed", "name": "m", "authority": "lap", "id": 1, "error": null}));
        assert_eq!(call(&trio.b_dir, "machines.rm", json!({"name": "m"})).unwrap()["id"], 1, "pending: the same id");
        let pending = call(&trio.a_dir, "membership.pending", json!({})).unwrap();
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!((&pending[0]["from"], &pending[0]["op"]), (&json!("b"), &json!({"kind": "revoke", "name": "m"})));
        assert_eq!(call(&trio.k_dir, "membership.pending", json!({})).unwrap(), json!([]), "nothing queued on the relay");
        trio.finish();
    }

    #[test]
    fn a_removal_forgets_on_a_routed_member() {
        let trio = Trio::build("route-forget", false, Some("b"), |_, _, _| {});
        wait_for("b routed and connected on A, lap on B", Duration::from_secs(15), || {
            routed_up(&trio.a_dir, "b") && routed_up(&trio.b_dir, "lap")
        });
        let mut r = call(&trio.a_dir, "machines.rm", json!({"name": "m"})).unwrap();
        assert_eq!((&r["type"], &r["pushed"]), (&json!("revoked"), &json!(["box"])), "{r}");
        wait_for("b holds the revoke", Duration::from_secs(10), || test_support::read(&trio.b_member).unwrap().log.revoked_name("m"));
        let fleet_rm_raced_the_revoke_k_forwards_off_thread = r["removed"].is_null();
        if fleet_rm_raced_the_revoke_k_forwards_off_thread {
            r = call(&trio.a_dir, "machines.rm", json!({"name": "m"})).unwrap();
        }
        let removed = &r["removed"];
        assert_eq!((&removed["control_plane"], &removed["leave"], &removed["forgot"]), (&json!("b"), &json!("unreachable"), &json!(["box", "lap"])), "{r}");
        assert_eq!(removed["missed"], json!([]), "{r}");
        trio.finish();
    }

    #[test]
    fn a_report_change_on_the_control_plane_reaches_a_member_it_has_no_link_to() {
        let trio = Trio::build("graph-flood", false, Some("b"), |_, _, b| {
            crate::serve::machines::update(b.machines.as_ref().unwrap(), |e| e.push(Entry::ssh("m", "me@m"))).unwrap();
            b.link_transport = Some(Transport::new(|_, _| anyhow::bail!("ssh: connect to host m port 22: Connection refused")));
        });
        let b_report = || {
            let g = call(&trio.a_dir, "graph.get", json!({})).unwrap();
            g["reports"].as_array().unwrap().iter().find(|r| r["report"]["member"] == "b").cloned()
        };
        let peers = |r: &Value| -> Vec<String> { r["report"]["links"].as_array().unwrap().iter().map(|l| l["peer"].as_str().unwrap().to_string()).collect() };
        wait_for("b's report, linked to box and listing m, on A", Duration::from_secs(20), || {
            b_report().is_some_and(|r| {
                let p = peers(&r);
                p.contains(&"m".to_string()) && r["report"]["links"].as_array().unwrap().iter().any(|l| l["peer"] == "box" && l["state"] == "connected")
            })
        });
        let before = b_report().unwrap()["statement"]["version"].as_u64().unwrap();
        assert_eq!(call(&trio.b_dir, "machines.unlink", json!({"name": "m"})).unwrap(), json!({"ok": true}));
        wait_for("b's newer report, without m, on A", Duration::from_secs(20), || {
            b_report().is_some_and(|r| r["statement"]["version"].as_u64().unwrap() > before && !peers(&r).contains(&"m".to_string()))
        });
        trio.finish();
    }

    #[test]
    fn a_members_run_is_placed_on_a_routed_machine() {
        use crate::serve::capacity::{Capacity, Caps};
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        const G: u64 = 1 << 30;
        let (b_runner, b_verbs) =
            crate::serve::verbs::tests::script_runner("route-place-b", r#"echo "b $*"; cat "$3/dockerfiles/web.Dockerfile" "$3/../web/F""#);
        let (a_runner, a_verbs) = crate::serve::verbs::tests::script_runner("route-place-a", r#"echo "local $*""#);
        let path = std::env::var("PATH").unwrap_or_default();
        let src = scratch("route-place-src");
        std::fs::create_dir_all(&src).unwrap();
        repo_with_branches(&src, "web");
        let cfg = src.join("cfg");
        std::fs::create_dir_all(cfg.join("dockerfiles")).unwrap();
        std::fs::write(cfg.join(crate::config::CONFIG_FILE), "[sandbox.web]\nfolder = \"../web\"\nimage = \"img\"\n").unwrap();
        std::fs::write(cfg.join("dockerfiles/web.Dockerfile"), "FROM x\n").unwrap();
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let capacity = |avail: u64, running: usize, caps: Option<Caps>| Capacity {
            runtimes: Capacity::default().runtimes,
            cpus: Some(8),
            mem_total: Some(32 * G),
            mem_available: Some(avail * G),
            disk_free: Some(400 * G),
            disk_total: Some(500 * G),
            running,
            caps,
            gpu: None,
        };
        let busy = capacity(4, 3, Some(Caps { instances: Some(1), ..Caps::default() }));
        let roomy = capacity(28, 0, None);
        let trio = Trio::build("route-place", false, Some("box"), |a, k, b| {
            a.verbs = Some(a_runner);
            let (busy_a, busy_k) = (busy.clone(), busy.clone());
            a.local_capacity = Some(Arc::new(move || busy_a.clone()));
            k.local_capacity = Some(Arc::new(move || busy_k.clone()));
            b.verbs = Some(b_runner);
            b.peer_env = Some(std::collections::BTreeMap::from([("PATH".into(), path.clone())]));
            b.local_capacity = Some(Arc::new(move || roomy.clone()));
        });
        wait_for("b routed and connected on A", Duration::from_secs(15), || routed_up(&trio.a_dir, "b"));
        let fleet_root = trio.fleet_root("b", "lap");
        let control_plane_root = trio.fleet_root("k", "lap");
        let mut a = connect(&trio.a_dir);
        let (r, out, err) = verb(&mut a, "run", json!({"root": cfg, "env": {"PATH": std::env::var("PATH").unwrap_or_default()}, "sandbox": "web", "branch": "feature", "place": true}));
        assert!(r.error.is_none(), "{r:?} {err}");
        assert_eq!(r.result.as_ref().unwrap()["machine"], "b", "{r:?} {err}");
        assert!(err.strip_prefix("note: signed config `cfg` v1\n").is_some_and(|e| e.starts_with("placed on b (")), "{err}");
        let roots: Vec<_> =
            std::fs::read_dir(fleet_root.join("roots")).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != ".in").collect();
        assert_eq!(roots.len(), 1, "{roots:?}");
        let remote = fleet_root.join("roots").join(&roots[0]).join("cfg");
        assert_eq!(without_placement(&out).0, format!("b --in-process -C {} run --branch=feature --no-host -- web\nFROM x\nfeature\n", remote.display()));
        assert_eq!(git(&remote.join("../web"), &["symbolic-ref", "--short", "HEAD"]), "feature");
        assert!(!err.contains("has no copy"), "{err}");
        let caches: Vec<_> = std::fs::read_dir(control_plane_root.join("repos")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "git")).collect();
        assert_eq!(caches.len(), 1, "{caches:?}");
        assert_eq!(git(&caches[0], &["rev-parse", "refs/heads/feature"]), git(&src.join("web"), &["rev-parse", "feature"]));
        assert!(!control_plane_root.join("roots").exists(), "no root on the control plane");
        drop(a);
        trio.finish();
        for dir in [src, a_verbs, b_verbs] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
