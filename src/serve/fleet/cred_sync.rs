//! The daemon's `serve-cred-sync` thread (docs/architecture/daemon/fleet.md,
//! *CRED*), a pass every [`Io::every`] and on a poke (the link graph
//! moving), never on the host poll's thread, as a request may wait
//! `cred::WAIT` and a re-sent wiring's answer `wiring::ANSWER_WAIT`. The
//! stop is checked between placements and instances, and cuts the stream in
//! flight ([`Ctl::open`]); the drop waits [`JOIN_WAIT`] for the thread, then
//! leaves it.
//!
//! As a placer it sends `state` (`cred_state`) to each settled placement
//! whose state's digest isn't the one it last had taken, tracked per
//! placement ([`Tracked`]): its state is recomputed (its config loaded)
//! only when its own inputs moved ([`Inputs`]: `credentials.toml`, its
//! config files, its entry), so a config that doesn't resolve is logged
//! once per change. A worker that refused it, or a state over
//! `cred_state::BYTES_LIMIT`, waits for the next change; one it can't reach
//! gets the same state again after a backoff ([`backoff`], from [`Io::every`]
//! doubling to [`MAX_BACKOFF`]), at once on a poke.
//!
//! As a worker it sends `wire` again for each instance its placer didn't
//! answer (`Instance::resend`), saves the answer on the instance's record as
//! `run` does (`wiring::apply`) and writes a granted claim's filled files
//! into its container if it runs ([`Io::write`]); the next start's helper
//! writes them otherwise. A placer it can't reach keeps the resend for the
//! next pass; an answer, a refusal or an unapproved version ends it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use super::cred;
use super::cred_state::{self, StateRequest, TooLarge};
use super::placements::{self, Entry};
use super::wiring::{self, NotServed, WireAnswer, WireRequest};
use crate::credentials::home::{self, Home};
use crate::credentials::instance::File;
use crate::devsbd::brokerfile::{SKIPPED_EXIT, WRITE_VERB};
use crate::serve::endpoint::Stream;
use crate::state::{Instance, State};

pub const EVERY: Duration = Duration::from_secs(5);

pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

pub const JOIN_WAIT: Duration = Duration::from_secs(3);

pub type Written = Vec<(String, Result<(), String>)>;

pub type Write = fn(&str, &[(String, File)]) -> Result<Written, String>;

pub struct Io {
    pub dir: PathBuf,
    pub data: PathBuf,
    pub state: PathBuf,
    pub every: Duration,
    pub write: Write,
    pub log: fn(&str),
}

#[derive(Default)]
struct Signal {
    dirty: bool,
    stop: bool,
}

#[derive(Default)]
struct Inner {
    signal: Mutex<Signal>,
    cv: Condvar,
    flight: Mutex<Option<Stream>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Signal> {
        self.signal.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn flight(&self) -> MutexGuard<'_, Option<Stream>> {
        self.flight.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Clone)]
pub struct Poke(Arc<Inner>);

impl Poke {
    pub fn poke(&self) {
        self.0.lock().dirty = true;
        self.0.cv.notify_all();
    }
}

pub struct CredSync {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
    log: fn(&str),
}

impl CredSync {
    pub fn spawn(io: Io) -> CredSync {
        let inner = Arc::new(Inner::default());
        let i = Arc::clone(&inner);
        let log = io.log;
        let thread = std::thread::Builder::new().name("serve-cred-sync".into()).spawn(move || run(&i, &io));
        let thread = thread.map_err(|e| log(&format!("cannot start the CRED sync thread: {e}"))).ok();
        CredSync { inner, thread, log }
    }

    pub fn poke(&self) -> Poke {
        Poke(Arc::clone(&self.inner))
    }
}

impl Drop for CredSync {
    fn drop(&mut self) {
        self.inner.lock().stop = true;
        self.inner.cv.notify_all();
        if let Some(stream) = self.inner.flight().take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let Some(thread) = self.thread.take() else { return };
        let deadline = Instant::now() + JOIN_WAIT;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        match thread.is_finished() {
            true => drop(thread.join()),
            false => (self.log)(&format!("fleet: the CRED sync pass still runs {}s after the stop; leaving it to finish", JOIN_WAIT.as_secs())),
        }
    }
}

struct Ctl<'a> {
    inner: &'a Inner,
    dir: &'a Path,
}

impl Ctl<'_> {
    fn stopping(&self) -> bool {
        self.inner.lock().stop
    }

    fn open(&self, member: &str) -> anyhow::Result<Stream> {
        let stream = cred::open(self.dir, member)?;
        *self.inner.flight() = Some(stream.try_clone()?);
        if self.stopping() {
            let _ = stream.shutdown(Shutdown::Both);
            anyhow::bail!("the daemon is stopping");
        }
        Ok(stream)
    }

    fn landed(&self) {
        self.inner.flight().take();
    }
}

#[derive(Default)]
struct Memo {
    placed: BTreeMap<String, Tracked>,
    unreached: BTreeSet<String>,
}

fn run(inner: &Inner, io: &Io) {
    let ctl = Ctl { inner, dir: &io.dir };
    let mut memo = Memo::default();
    let mut poked = false;
    loop {
        push(io, &ctl, &mut memo, poked, Instant::now());
        resend(io, &ctl, &mut memo);
        let mut signal = inner.lock();
        if !signal.stop && !signal.dirty {
            signal = inner.cv.wait_timeout(signal, io.every).unwrap_or_else(|e| e.into_inner()).0;
        }
        if signal.stop {
            return;
        }
        poked = std::mem::take(&mut signal.dirty);
    }
}

type Stamp = Option<(SystemTime, u64)>;

#[derive(Debug, Clone, PartialEq)]
pub struct Inputs {
    home: Stamp,
    config: Vec<(PathBuf, Stamp)>,
    entry: Entry,
}

pub fn inputs(home: Stamp, entry: &Entry) -> Inputs {
    let config = crate::config::candidates(&entry.root).map(|p| {
        let stamp = crate::inbox::store::stamp_at(&p);
        (p, stamp)
    });
    Inputs { home, config: config.collect(), entry: entry.clone() }
}

#[derive(Debug)]
pub struct Tracked {
    inputs: Inputs,
    owed: Option<Owed>,
}

#[derive(Debug)]
struct Owed {
    state: StateRequest,
    digest: String,
    due: Instant,
    backoff: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Skip,
    Recompute,
    Retry,
}

pub fn step(tracked: Option<&Tracked>, inputs: &Inputs, now: Instant, poked: bool) -> Step {
    match tracked {
        Some(t) if t.inputs == *inputs => match &t.owed {
            Some(owed) if poked || now >= owed.due => Step::Retry,
            _ => Step::Skip,
        },
        _ => Step::Recompute,
    }
}

pub fn backoff(last: Option<Duration>, every: Duration) -> Duration {
    last.map_or(every, |b| (b * 2).min(MAX_BACKOFF)).max(every)
}

fn push(io: &Io, ctl: &Ctl, memo: &mut Memo, poked: bool, now: Instant) {
    let path = placements::path_next_to(&io.state);
    let Ok(entries) = placements::load(&path) else { return };
    let settled: Vec<&Entry> = cred_state::settled_with_claims(&entries).collect();
    memo.placed.retain(|id, _| settled.iter().any(|e| e.id == *id));
    let home_path = home::path(&io.data);
    let home_stamp = crate::inbox::store::stamp_at(&home_path);
    let mut home: Option<Result<Home, String>> = None;
    for entry in settled {
        if ctl.stopping() {
            return;
        }
        let inputs = inputs(home_stamp, entry);
        let tracked = memo.placed.remove(&entry.id);
        let (state, digest, last) = match step(tracked.as_ref(), &inputs, now, poked) {
            Step::Skip => {
                memo.placed.insert(entry.id.clone(), tracked.expect("skipped only when tracked"));
                continue;
            }
            Step::Retry => {
                let owed = tracked.and_then(|t| t.owed).expect("retried only when owed");
                (owed.state, owed.digest, Some(owed.backoff))
            }
            Step::Recompute => {
                let home = home.get_or_insert_with(|| home::load(&home_path).map_err(|e| format!("{e:#}")));
                let current = home.as_ref().map_err(String::clone).and_then(|h| cred_state::current(h, entry).map_err(|e| format!("{e:#}")));
                let state = match current {
                    Ok(state) => state,
                    Err(why) => {
                        (io.log)(&format!("fleet: no claims' state for {}/{}: {why}", entry.machine, entry.instance));
                        memo.placed.insert(entry.id.clone(), Tracked { inputs, owed: None });
                        continue;
                    }
                };
                let digest = cred_state::digest(&state);
                if entry.sent.as_deref() == Some(digest.as_str()) {
                    memo.placed.insert(entry.id.clone(), Tracked { inputs, owed: None });
                    continue;
                }
                (state, digest, None)
            }
        };
        let tracked = send_state(io, ctl, &path, entry, inputs, state, digest, last, now);
        memo.placed.insert(entry.id.clone(), tracked);
    }
}

#[allow(clippy::too_many_arguments, reason = "one send's entry, its inputs, its state and its last backoff")]
fn send_state(
    io: &Io,
    ctl: &Ctl,
    path: &Path,
    entry: &Entry,
    mut inputs: Inputs,
    state: StateRequest,
    digest: String,
    last: Option<Duration>,
    now: Instant,
) -> Tracked {
    let at = format!("{}/{}", entry.machine, entry.instance);
    let sent = ctl.open(&entry.machine).and_then(|s| cred_state::send(&s, &entry.id, &state));
    ctl.landed();
    match sent {
        Ok(()) => {
            match cred_state::mark_sent(path, &entry.id, &digest) {
                Ok(()) => inputs.entry.sent = Some(digest),
                Err(e) => (io.log)(&format!("fleet: cannot record the claims' state sent to {at}: {e:#}")),
            }
            (io.log)(&format!("fleet: sent {at} its claims' state: {}", states_of(&state)));
            Tracked { inputs, owed: None }
        }
        Err(e) if e.is::<NotServed>() || e.is::<TooLarge>() => {
            (io.log)(&format!("fleet: the claims' state of {at} isn't sent until it changes: {e:#}"));
            Tracked { inputs, owed: None }
        }
        Err(e) => {
            if last.is_none() {
                (io.log)(&format!("fleet: cannot send {at} its claims' state ({e:#}): sent again once it is reachable"));
            }
            let backoff = backoff(last, io.every);
            Tracked { inputs, owed: Some(Owed { state, digest, due: now + backoff, backoff }) }
        }
    }
}

fn states_of(state: &StateRequest) -> String {
    let states: Vec<String> = state.claims.iter().map(|(kind, s)| format!("{kind} {}", label(*s))).collect();
    states.join(", ")
}

fn label(state: crate::credentials::instance::ClaimState) -> &'static str {
    match state {
        crate::credentials::instance::ClaimState::Granted => "granted",
        crate::credentials::instance::ClaimState::None => "none",
    }
}

fn resend(io: &Io, ctl: &Ctl, memo: &mut Memo) {
    let Ok(state) = State::load_at(&io.state) else { return };
    let pending: Vec<(&String, &Instance)> = state.instances.iter().filter(|(_, i)| i.resend.is_some()).collect();
    memo.unreached.retain(|key| pending.iter().any(|(k, _)| *k == key));
    for (key, inst) in pending {
        if ctl.stopping() {
            return;
        }
        resend_one(io, ctl, memo, key, inst);
    }
}

fn resend_one(io: &Io, ctl: &Ctl, memo: &mut Memo, key: &str, inst: &Instance) {
    let log = io.log;
    let (Some(placement), Some(placer)) = (inst.placement.as_deref(), super::packages::placer(&io.data, inst)) else {
        log(&format!("fleet: `{key}` names no member that placed it: its claims stay none"));
        return end(io, key, inst, None);
    };
    let Some(wire) = wiring::resend_request(key, inst) else { return };
    let asked = ctl.open(&placer).and_then(|s| wiring::ask_on(&s, placement, &wire));
    ctl.landed();
    if ctl.stopping() {
        return;
    }
    let answer = match asked {
        Ok(answer) => answer,
        Err(e) if e.is::<NotServed>() => {
            log(&format!("fleet: {placer} refused the claims of `{key}` sent again ({e:#}): they stay none until a rebuild"));
            return end(io, key, inst, None);
        }
        Err(e) => {
            if memo.unreached.insert(key.to_string()) {
                log(&format!("fleet: cannot ask {placer} about the claims of `{key}` ({e:#}): asked again once it is reachable"));
            }
            return;
        }
    };
    memo.unreached.remove(key);
    if let Some(r) = &answer.refused {
        log(&format!(
            "fleet: the claims of `{key}` stay none: {}: run `devsandbox access approve {}` on `{placer}`, then `devsandbox rebuild {key}`",
            r.why, r.credential
        ));
        return end(io, key, inst, None);
    }
    for line in &answer.notes {
        log(&format!("fleet: `{key}`: {line}"));
    }
    end(io, key, inst, Some((&wire, &answer)));
    log(&format!("fleet: {placer} answered the claims of `{key}` sent again: {}", answered(&wire, &answer)));
}

fn answered(wire: &WireRequest, answer: &WireAnswer) -> String {
    let state = |kind: &str| answer.claims.iter().find(|c| c.kind == kind).map_or("none", |c| label(c.state));
    let states: Vec<String> = wire.claims.iter().map(|c| format!("{} {}", c.kind, state(&c.kind))).collect();
    states.join(", ")
}

fn end(io: &Io, key: &str, inst: &Instance, answered: Option<(&WireRequest, &WireAnswer)>) {
    let owner = inst.resend.as_ref().map(|r| r.owner.clone()).unwrap_or_default();
    let saved = State::update_at(&io.state, |state| {
        let Some(i) = state.instances.get_mut(key).filter(|i| i.instance_id == inst.instance_id && i.resend == inst.resend) else {
            return Ok(None);
        };
        i.resend = None;
        Ok(answered.map(|(wire, answer)| (i.container.clone(), wiring::apply(&mut i.claims, wire, answer, &owner))))
    });
    match saved {
        Ok(Some((container, files))) if !files.is_empty() => match (io.write)(&container, &files) {
            Ok(written) => {
                for (path, outcome) in written {
                    match outcome {
                        Ok(()) => (io.log)(&format!("fleet: wrote `{path}` in `{key}`")),
                        Err(why) => (io.log)(&format!("fleet: `{path}` in `{key}`: {why}")),
                    }
                }
            }
            Err(why) => (io.log)(&format!("fleet: the filled phantom files of `{key}` are written at its next start: {why}")),
        },
        Ok(_) => {}
        Err(e) => (io.log)(&format!("fleet: cannot save the claims of `{key}`: {e:#}")),
    }
}

pub fn write_outcome(code: Option<i32>, stderr: &str) -> Result<(), String> {
    match code {
        Some(0) => Ok(()),
        Some(SKIPPED_EXIT) => Err("left as is: it holds other content".into()),
        _ => Err(format!("not written: {}", stderr.lines().next().unwrap_or("the writer failed").trim())),
    }
}

pub fn write_in(container: &str, files: &[(String, File)]) -> Result<Written, String> {
    use crate::runtime::backend;
    if backend().is_running(container).ok().flatten() != Some(true) {
        return Err(format!("`{container}` isn't running"));
    }
    let write = |phantom: &str, f: &File| -> Result<(), String> {
        let args = ["exec", "-i", "-u", &f.owner, container, crate::devsbd::BIN, WRITE_VERB, &f.path, phantom];
        let mut child = std::process::Command::new(backend().bin())
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("not written: {e}"))?;
        let fed = child.stdin.take().map(|mut stdin| stdin.write_all(f.content.as_bytes()));
        let out = child.wait_with_output().map_err(|e| format!("not written: {e}"))?;
        write_outcome(out.status.code(), &String::from_utf8_lossy(&out.stderr))?;
        fed.transpose().map(drop).map_err(|e| format!("not written: {e}"))
    };
    Ok(files.iter().map(|(phantom, f)| (f.path.clone(), write(phantom, f))).collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    use super::*;
    use crate::credentials::instance::{ClaimState, Resend, Template};
    use crate::serve::fleet::cred::Request;
    use crate::serve::fleet::cred_state::StateRequest;
    use crate::serve::fleet::placements::PlacedClaim;
    use crate::serve::fleet::wiring::{ClaimAnswer, Filled, Refusal};

    type Seen = Arc<Mutex<Vec<(Request, Option<StateRequest>)>>>;

    fn member_at(dir: &Path, member: &str, answer: impl Fn(&Request) -> String + Send + 'static) -> Seen {
        std::fs::create_dir_all(dir).unwrap();
        let listener = UnixListener::bind(crate::serve::endpoint::fleet_socket(dir, member)).unwrap();
        let seen: Seen = Arc::default();
        let into = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut channel = [0u8; 1];
                stream.read_exact(&mut channel).unwrap();
                assert_eq!(channel[0], crate::devsbd::proto::channel::CRED);
                let line = cred::read_line(&mut stream, "CRED request").unwrap();
                let request = Request::parse(&line).unwrap();
                let state = (request.op == "state").then(|| StateRequest::read(&request, &mut stream).unwrap());
                let answered = answer(&request);
                into.lock().unwrap().push((request, state));
                let _ = stream.write_all(answered.as_bytes());
            }
        });
        seen
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-cred-sync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn logged(line: &str) {
        LOGGED.lock().unwrap().push(line.to_string());
    }

    fn lines_naming(what: &str) -> usize {
        LOGGED.lock().unwrap().iter().filter(|l| l.contains(what)).count()
    }

    fn io(base: &Path, write: Write) -> Io {
        Io { dir: base.join("sockets"), data: base.join("data"), state: base.join("data/state.toml"), every: EVERY, write, log: logged }
    }

    fn unwritten(_: &str, _: &[(String, File)]) -> Result<Written, String> {
        Err("not running".into())
    }

    fn entry(root: &Path, machine: &str, instance: &str) -> Entry {
        let version = crate::credentials::home::tests::sentry().version();
        Entry {
            id: placements::fresh_id().unwrap(),
            machine: machine.into(),
            instance: instance.into(),
            sandbox: "web".into(),
            root: root.to_path_buf(),
            profile: None,
            moved: None,
            remotes: Default::default(),
            github: Vec::new(),
            claims: vec![PlacedClaim {
                kind: "sentry".into(),
                features: Vec::new(),
                builtin: false,
                version,
                claim: String::new(),
                phantom: "sntrys_x".into(),
                minted: BTreeMap::new(),
            }],
            lfs: None,
            sent: None,
        }
    }

    #[test]
    fn a_placement_is_recomputed_when_its_own_inputs_move_and_retried_when_owed_and_due() {
        let base = scratch("step");
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let e = entry(&root, "box", "web-2");
        let now = Instant::now();
        let first = inputs(None, &e);
        assert!(first.config.iter().all(|(p, _)| p.parent() == Some(root.as_path())) && !first.config.is_empty());
        assert_eq!(step(None, &first, now, false), Step::Recompute, "never computed");
        let idle = Tracked { inputs: first.clone(), owed: None };
        assert_eq!(step(Some(&idle), &first, now, false), Step::Skip, "no config load while nothing moved");
        assert_eq!(step(Some(&idle), &first, now, true), Step::Skip, "a poke alone recomputes nothing");
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n").unwrap();
        assert_eq!(step(Some(&idle), &inputs(None, &e), now, false), Step::Recompute, "its config edited");
        let at = Some((SystemTime::UNIX_EPOCH, 1));
        assert_eq!(step(Some(&idle), &inputs(at, &e), now, false), Step::Recompute, "credentials.toml moved");
        let sent = Entry { sent: Some("d".into()), ..e.clone() };
        assert_eq!(step(Some(&idle), &inputs(None, &sent), now, false), Step::Recompute, "its entry moved");

        let current = inputs(None, &e);
        let owed = |due| Tracked { inputs: current.clone(), owed: Some(Owed { state: StateRequest::default(), digest: "d".into(), due, backoff: EVERY }) };
        assert_eq!(step(Some(&owed(now + EVERY)), &current, now, false), Step::Skip, "backing off");
        assert_eq!(step(Some(&owed(now + EVERY)), &current, now, true), Step::Retry, "a link came up");
        assert_eq!(step(Some(&owed(now)), &current, now, false), Step::Retry, "due");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_backoff_doubles_from_the_pass_to_its_cap() {
        assert_eq!(backoff(None, EVERY), EVERY);
        assert_eq!(backoff(Some(EVERY), EVERY), EVERY * 2);
        assert_eq!(backoff(Some(Duration::from_secs(200)), EVERY), MAX_BACKOFF);
        assert_eq!(backoff(Some(MAX_BACKOFF), EVERY), MAX_BACKOFF);
    }

    fn placer_with(base: &Path, access: &str) -> (String, PathBuf) {
        let (data, root) = (base.join("data"), base.join("root"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), format!("[sandbox.web]\nimage = \"x\"\n{access}")).unwrap();
        let mut credential = home::Entry::new("sentry", None);
        credential.approve(home::Version::of(&crate::credentials::home::tests::sentry()));
        home::update(&home::path(&data), |h| Ok(h.insert("sentry-work".into(), credential))).unwrap();
        let entry = entry(&root, "box", "web-2");
        let id = entry.id.clone();
        placements::update(&data.join("placements.json"), |all| placements::record(all, entry)).unwrap();
        (id, root)
    }

    fn states(seen: &Seen) -> Vec<StateRequest> {
        seen.lock().unwrap().iter().filter_map(|(_, s)| s.clone()).collect()
    }

    fn ctl<'a>(inner: &'a Inner, io: &'a Io) -> Ctl<'a> {
        Ctl { inner, dir: &io.dir }
    }

    #[test]
    fn the_placer_pushes_once_per_change_of_credentials_toml_or_the_sandboxs_access() {
        let base = scratch("push");
        let io = io(&base, unwritten);
        let (id, root) = placer_with(&base, "[sandbox.web.access.sentry]\nscopes = [\"project:read\"]\n");
        let seen = member_at(&io.dir, "box", |_| cred::Answer::ok().line());
        let inner = Inner::default();
        let (ctl, mut memo) = (ctl(&inner, &io), Memo::default());
        push(&io, &ctl, &mut memo, false, Instant::now());
        let sent = states(&seen);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].claims, BTreeMap::from([("sentry".to_string(), ClaimState::Granted)]));
        assert_eq!(sent[0].access["sentry"].scopes, ["project:read"]);
        assert_eq!(seen.lock().unwrap()[0].0.placement, id);
        let entry = &placements::load(&io.data.join("placements.json")).unwrap()[0];
        assert_eq!(entry.sent.as_deref(), Some(cred_state::digest(&sent[0]).as_str()));
        assert_eq!(memo.placed[&id].inputs.entry, *entry, "its own record of the send counts as unchanged");
        push(&io, &ctl, &mut memo, false, Instant::now());
        push(&io, &ctl, &mut memo, true, Instant::now());
        assert_eq!(states(&seen).len(), 1, "nothing changed since");

        home::update(&home::path(&io.data), |h| {
            h.clear();
            Ok(())
        })
        .unwrap();
        push(&io, &ctl, &mut memo, false, Instant::now());
        let sent = states(&seen);
        assert_eq!(sent.len(), 2, "a logout or `access revoke` moves credentials.toml");
        assert_eq!(sent[1].claims["sentry"], ClaimState::None);

        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n[sandbox.web.access.sentry]\nscopes = [\"project:read\", \"org:read\"]\n").unwrap();
        push(&io, &ctl, &mut memo, false, Instant::now());
        let sent = states(&seen);
        assert_eq!(sent.len(), 3, "an `access` edit");
        assert_eq!(sent[2].access["sentry"].scopes, ["project:read", "org:read"]);
        assert_eq!(sent[2].minted["sentry"], BTreeMap::new());

        placements::update(&io.data.join("placements.json"), |all| {
            all[0].claims[0].minted.insert("refresh_token".into(), "sntrys_r".into());
        })
        .unwrap();
        push(&io, &ctl, &mut memo, false, Instant::now());
        let sent = states(&seen);
        assert_eq!(sent.len(), 4, "a brokered login on the placer minted a phantom");
        assert_eq!(sent[3].minted["sentry"], BTreeMap::from([("refresh_token".to_string(), "sntrys_r".to_string())]));
        push(&io, &ctl, &mut memo, false, Instant::now());
        assert_eq!(states(&seen).len(), 4);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn an_unreachable_worker_is_retried_after_its_backoff_and_a_refusal_waits_for_a_change() {
        let base = scratch("push-retry");
        let io = io(&base, unwritten);
        let (id, root) = placer_with(&base, "");
        let inner = Inner::default();
        let (ctl, mut memo) = (ctl(&inner, &io), Memo::default());
        let start = Instant::now();
        push(&io, &ctl, &mut memo, false, start);
        let owed = memo.placed[&id].owed.as_ref().expect("no link to box: owed");
        assert_eq!((owed.backoff, owed.due), (EVERY, start + EVERY));
        assert_eq!(placements::load(&io.data.join("placements.json")).unwrap()[0].sent, None);
        std::fs::write(root.join("devsandboxes.toml"), "not toml").unwrap();
        push(&io, &ctl, &mut memo, false, start + EVERY);
        assert!(memo.placed[&id].owed.is_none(), "its config moved: recomputed, and it no longer resolves");

        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n").unwrap();
        push(&io, &ctl, &mut memo, false, start);
        push(&io, &ctl, &mut memo, false, start + EVERY);
        assert_eq!(memo.placed[&id].owed.as_ref().unwrap().backoff, EVERY * 2, "doubled");
        let seen = member_at(&io.dir, "box", |_| cred::Answer::refused("no instance here is placement `x`").line());
        push(&io, &ctl, &mut memo, false, start + EVERY * 2);
        assert_eq!(seen.lock().unwrap().len(), 0, "not due yet");
        push(&io, &ctl, &mut memo, true, start + EVERY * 2);
        assert_eq!(states(&seen).len(), 1, "a poke retries at once, its state kept");
        assert!(memo.placed[&id].owed.is_none(), "a refusal waits for the next change");
        push(&io, &ctl, &mut memo, true, start + MAX_BACKOFF);
        assert_eq!(states(&seen).len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_config_that_doesnt_resolve_is_logged_once_per_change() {
        let base = scratch("push-bad-config");
        let io = io(&base, unwritten);
        let (_, root) = placer_with(&base, "");
        let mut entries = placements::load(&io.data.join("placements.json")).unwrap();
        entries[0].machine = "box-bad-config".into();
        placements::update(&io.data.join("placements.json"), |all| *all = entries).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "not toml").unwrap();
        let inner = Inner::default();
        let (ctl, mut memo) = (ctl(&inner, &io), Memo::default());
        for _ in 0..3 {
            push(&io, &ctl, &mut memo, false, Instant::now());
        }
        assert_eq!(lines_naming("no claims' state for box-bad-config/web-2"), 1);
        std::fs::write(root.join("devsandboxes.toml"), "still not toml").unwrap();
        push(&io, &ctl, &mut memo, false, Instant::now());
        push(&io, &ctl, &mut memo, false, Instant::now());
        assert_eq!(lines_naming("no claims' state for box-bad-config/web-2"), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_stopped_sync_cuts_the_request_in_flight_and_joins() {
        let base = scratch("stop");
        let io = io(&base, unwritten);
        placer_with(&base, "");
        std::fs::create_dir_all(&io.dir).unwrap();
        let listener = UnixListener::bind(crate::serve::endpoint::fleet_socket(&io.dir, "box")).unwrap();
        let held = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let sync = CredSync::spawn(Io { every: Duration::from_secs(60), ..io });
        let silent = held.join().unwrap().unwrap();
        let begun = Instant::now();
        drop(sync);
        assert!(begun.elapsed() < JOIN_WAIT, "the request waiting on a silent worker was cut: {:?}", begun.elapsed());
        drop(silent);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_write_skipped_for_other_content_says_so() {
        assert_eq!(write_outcome(Some(0), ""), Ok(()));
        assert_eq!(write_outcome(Some(SKIPPED_EXIT), ""), Err("left as is: it holds other content".into()));
        assert_eq!(write_outcome(Some(1), "devsbd: /x: denied\nmore"), Err("not written: devsbd: /x: denied".into()));
        assert_eq!(write_outcome(None, ""), Err("not written: the writer failed".into()));
    }

    fn worker_with(base: &Path, id: &str) {
        let data = base.join("data");
        let root = data.join("fleet/lap/roots/0123456789abcdef/cfg");
        std::fs::create_dir_all(&root).unwrap();
        let mut inst: Instance = toml::from_str(&format!(
            "sandbox = \"web\"\ninstance_id = \"id-w\"\ncontainer = \"devsandbox-web-2\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\nplacement = \"{id}\"\nconfig_dir = {:?}\n\
             [[claims]]\nkind = \"chatgpt\"\nfeatures = [\"./codex\"]\nversion = \"v\"\nclaim = \"{{}}\"\nphantom = \"dsbx_chatgpt_x\"\nstate = \"none\"\n",
            root.to_str().unwrap()
        ))
        .unwrap();
        let template = Template { feature: "./codex".into(), path: ".codex/auth.json".into(), template: "{accessToken}".into() };
        inst.resend = Some(Resend { home: "/home/dev".into(), owner: "dev".into(), files: BTreeMap::from([("chatgpt".to_string(), vec![template])]) });
        State::update_at(&data.join("state.toml"), |s| Ok(s.instances.insert("web-2".into(), inst))).unwrap();
    }

    fn inst(io: &Io) -> Instance {
        State::load_at(&io.state).unwrap().instances["web-2"].clone()
    }

    fn wired(answer: &crate::serve::fleet::wiring::WireAnswer) -> String {
        cred::Answer::ok().line() + &answer.line()
    }

    static WRITTEN: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

    fn written(container: &str, files: &[(String, File)]) -> Result<Written, String> {
        WRITTEN.lock().unwrap().extend(files.iter().map(|(p, f)| (container.to_string(), p.clone(), f.path.clone())));
        Ok(files.iter().map(|(_, f)| (f.path.clone(), Ok(()))).collect())
    }

    #[test]
    fn the_worker_sends_its_wiring_again_once_the_placer_is_reachable_and_takes_the_answer() {
        let base = scratch("resend");
        let io = io(&base, written);
        let id = placements::fresh_id().unwrap();
        worker_with(&base, &id);
        let mut memo = Memo::default();
        resend(&io, &ctl(&Inner::default(), &io), &mut memo);
        assert!(inst(&io).resend.is_some(), "unreachable: kept");
        assert!(memo.unreached.contains("web-2"));

        let auth = Filled { path: "/home/dev/.codex/auth.json".into(), content: "{\"a\": \"dsbx_chatgpt_x\"}".into() };
        let minted = BTreeMap::from([("refresh_token".to_string(), "dsbx_chatgpt_r".to_string())]);
        let answer = crate::serve::fleet::wiring::WireAnswer {
            claims: vec![ClaimAnswer { kind: "chatgpt".into(), state: ClaimState::Granted, why: None, minted: minted.clone(), files: vec![auth] }],
            ..Default::default()
        };
        let seen = member_at(&io.dir, "lap", move |_| wired(&answer));
        resend(&io, &ctl(&Inner::default(), &io), &mut memo);
        let sent = seen.lock().unwrap()[0].0.clone();
        assert_eq!((sent.op.as_str(), sent.placement.as_str()), ("wire", id.as_str()));
        let wire = WireRequest::of(&sent).unwrap();
        assert_eq!((wire.home.as_str(), wire.instance.as_str(), wire.claims[0].phantom.as_str()), ("/home/dev", "web-2", "dsbx_chatgpt_x"));
        assert_eq!(wire.claims[0].files[0].path, ".codex/auth.json", "the templates `run` sent");
        let now = inst(&io);
        assert_eq!(now.resend, None);
        assert!(memo.unreached.is_empty());
        let c = &now.claims[0];
        assert_eq!((c.state, &c.minted), (Some(ClaimState::Granted), &minted), "the answer replaces none");
        let files: Vec<(&str, &str, bool)> = c.files.iter().map(|f| (f.path.as_str(), f.owner.as_str(), f.from_login)).collect();
        assert_eq!(files, [("/home/dev/.codex/auth.json", "dev", true)]);
        let wrote = WRITTEN.lock().unwrap().clone();
        assert_eq!(wrote, [("devsandbox-web-2".to_string(), "dsbx_chatgpt_x".to_string(), "/home/dev/.codex/auth.json".to_string())]);
        resend(&io, &ctl(&Inner::default(), &io), &mut memo);
        assert_eq!(seen.lock().unwrap().len(), 1, "sent once");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_refusal_or_an_unapproved_version_ends_the_resend_with_every_claim_none() {
        for (tag, answer) in [
            ("refused", cred::Answer::refused("this member placed no `P-x`").line()),
            ("unapproved", wired(&crate::serve::fleet::wiring::WireAnswer {
                refused: Some(Refusal { credential: "c".into(), why: "credential `c` hasn't approved".into() }),
                ..Default::default()
            })),
        ] {
            let base = scratch(tag);
            let io = io(&base, unwritten);
            worker_with(&base, &placements::fresh_id().unwrap());
            let seen = member_at(&io.dir, "lap", move |_| answer.clone());
            resend(&io, &ctl(&Inner::default(), &io), &mut Memo::default());
            assert_eq!(seen.lock().unwrap().len(), 1, "{tag}");
            let now = inst(&io);
            assert_eq!((now.resend.as_ref(), now.claims[0].state), (None, Some(ClaimState::None)), "{tag}");
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn a_placed_instance_is_wired_again_over_a_link_then_sent_its_state() {
        use crate::credentials::instance;
        use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
        let pair = Pair::build("cred-sync", Vec::new(), |_| {}, |_| {}, |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        });
        let k_data = pair.base.join("k-data");
        let cfg = k_data.join("fleet/lap/roots/0123456789abcdef/cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let kept = instance::select(vec![("./codex".into(), instance::tests::codex())]).unwrap();
        let mut claims = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap().claims;
        claims[0].state = Some(ClaimState::None);
        let templates = instance::login_files(&kept[0], "/home/dev", &[])
            .into_iter()
            .map(|(feature, f)| Template { feature: feature.into(), path: f.path.clone(), template: f.template.clone() })
            .collect();
        let id = placements::fresh_id().unwrap();
        let mut inst: Instance = toml::from_str(&format!(
            "sandbox = \"web\"\ninstance_id = \"id-2\"\ncontainer = \"devsandbox-web-2\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\nplacement = \"{id}\"\nconfig_dir = {:?}\n",
            cfg.to_str().unwrap()
        ))
        .unwrap();
        inst.claims = claims;
        inst.resend = Some(Resend { home: "/home/dev".into(), owner: "dev".into(), files: BTreeMap::from([("chatgpt".to_string(), templates)]) });
        let k_state = k_data.join("state.toml");
        State::update_at(&k_state, |s| Ok(s.instances.insert("web-2".into(), inst))).unwrap();

        let l_data = pair.base.join("l-data");
        let root = pair.base.join("l-root");
        std::fs::create_dir_all(root.join("codex")).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/codex/devcontainer-feature.json");
        std::fs::copy(fixture, root.join("codex/devcontainer-feature.json")).unwrap();
        std::fs::write(
            root.join("devsandboxes.toml"),
            "[sandbox.web]\nimage = \"x\"\n[sandbox.web.features]\n\"./codex\" = true\n[sandbox.web.access.chatgpt]\ncredential = \"chatgpt\"\n",
        )
        .unwrap();
        crate::commands::run::claims::tests::chatgpt_logged_in(&l_data);
        let entry = Entry {
            id: id.clone(),
            machine: "box".into(),
            instance: "web-2".into(),
            sandbox: "web".into(),
            root,
            profile: None,
            moved: None,
            remotes: Default::default(),
            github: Vec::new(),
            claims: Vec::new(),
            lfs: None,
            sent: None,
        };
        placements::update(&l_data.join("placements.json"), |all| placements::record(all, entry)).unwrap();
        pair.wait_box("box connected", connected);

        let web = || State::load_at(&k_state).unwrap().instances["web-2"].clone();
        wait_for("box wiring web-2 again", Duration::from_secs(30), || web().resend.is_none());
        let c = &web().claims[0];
        assert_eq!(c.state, Some(ClaimState::Granted), "the placer's answer replaces none");
        let files: Vec<(&str, bool)> = c.files.iter().map(|f| (f.path.as_str(), f.from_login)).collect();
        assert_eq!(files, [("/home/dev/.codex/auth.json", true)]);
        let kept_there = placements::load(&l_data.join("placements.json")).unwrap()[0].claims.clone();
        assert_eq!((kept_there[0].phantom.as_str(), &kept_there[0].minted), (c.phantom.as_str(), &c.minted));

        wait_for("lap sending web-2 its state", Duration::from_secs(30), || web().placer_access.is_some());
        let access = web().placer_access.unwrap();
        assert_eq!(access["chatgpt"].credential.as_deref(), Some("chatgpt"), "the placer's `access` table");
        assert_eq!(web().claims[0].state, Some(ClaimState::Granted));
        pair.finish();
    }
}
