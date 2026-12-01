//! Waiting for the fleet's pinned dev build on a link
//! (docs/architecture/daemon/fleet.md, *Versions*): once
//! `update::decide` says `Decision::Receive`, the end that follows serves
//! nothing but the one `binary` transfer the peer that has the pin pushes
//! (`update::pushes`, `update::push`), into a private scratch dir, then
//! ends the link so the binary can be checked against the pin, installed
//! and handed off to (`update::install_received`). A link whose transfer
//! doesn't start within [`PUSH_WAIT`] ends too, and is redialed. Shared by
//! a peer link's two ends: the dialer's (`fleet::dialer`) and the dialed
//! end's (`commands::fleet_link`, *Peer links*). [`Follow`] is how either
//! one follows the pin and pushes it; its `dev_builds` is read at each
//! link's `Hello`s, so a hand edit of `member.toml` counts from the next
//! link.

use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::membership::Pin;
use super::transfer::Receivers;
use super::update::{BINARY_KIND, BINARY_LIMIT, Steps};
use crate::serve::endpoint::Stream;

#[derive(Clone)]
pub struct Follow {
    pub steps: Arc<dyn Steps>,
    pub dev_builds: Arc<dyn Fn() -> bool + Send + Sync>,
    pub builds: PathBuf,
}

pub const PUSH_WAIT: Duration = Duration::from_secs(60);

pub type EndLink = Box<dyn Fn() + Send + Sync>;

pub fn shutting(stream: Stream) -> EndLink {
    Box::new(move || {
        let _ = stream.shutdown(Shutdown::Both);
    })
}

#[derive(Default)]
pub struct Incoming {
    want: Mutex<Option<Want>>,
    wake: Condvar,
    seq: std::sync::atomic::AtomicU64,
}

pub struct Want {
    seq: u64,
    pub pin: Pin,
    pub dir: PathBuf,
    end: Option<EndLink>,
    started: bool,
    pub received: Option<PathBuf>,
    pub why: Option<String>,
}

impl Want {
    fn waiting(&self) -> bool {
        !self.started && self.received.is_none() && self.why.is_none()
    }
}

impl Incoming {
    pub fn expect(&self, pin: Pin, dir: PathBuf, end: Option<EndLink>) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        *self.want.lock().unwrap() = Some(Want { seq, pin, dir, end, started: false, received: None, why: None });
        seq
    }

    fn finish(&self, f: impl FnOnce(&mut Want)) {
        if let Some(w) = self.want.lock().unwrap().as_mut() {
            f(w);
            if let Some(end) = &w.end {
                end();
            }
        }
        self.wake.notify_all();
    }

    pub fn take(&self) -> Option<Want> {
        let want = self.want.lock().unwrap().take();
        self.wake.notify_all();
        want
    }

    pub fn watch(self: &Arc<Self>, seq: u64, wait: Duration) {
        let me = Arc::clone(self);
        let _ = std::thread::Builder::new().name("fleet-push-wait".into()).spawn(move || {
            let current = |w: &Option<Want>| w.as_ref().is_some_and(|w| w.seq == seq && w.waiting());
            let guard = me.want.lock().unwrap();
            let (guard, _) = me.wake.wait_timeout_while(guard, wait, |w| current(w)).unwrap();
            if current(&guard) {
                drop(guard);
                me.finish(|w| w.why = Some(format!("the peer sent no binary within {wait:?}")));
            }
        });
    }

    pub fn receiver(self: &Arc<Self>, receivers: Receivers) -> Receivers {
        let (take, done, failed) = (Arc::clone(self), Arc::clone(self), Arc::clone(self));
        receivers
            .with(
                BINARY_KIND,
                BINARY_LIMIT,
                move |_| {
                    let mut want = take.want.lock().unwrap();
                    match want.as_mut() {
                        Some(w) if w.waiting() => {
                            w.started = true;
                            take.wake.notify_all();
                            Ok(w.dir.join("devsandbox"))
                        }
                        _ => anyhow::bail!("this member isn't waiting for a binary"),
                    }
                },
                move |r| done.finish(|w| w.received = Some(r.path)),
            )
            .on_failure(BINARY_KIND, move |why| failed.finish(|w| w.why = Some(format!("the fleet's build didn't arrive: {why}"))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_receiver_takes_one_while_waited_for() {
        use crate::serve::fleet::transfer::{self, Header};
        let dir = std::env::temp_dir().join(format!("dsv-follow-incoming-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let incoming = Arc::new(Incoming::default());
        let receivers = Arc::new(incoming.receiver(Receivers::new(|_| {})));
        let (size, sha256) = transfer::digest(&b"bin"[..]).unwrap();
        let header = Header { kind: BINARY_KIND.into(), name: "devsandbox".into(), size, sha256, to: None, repo: None, refs: None };
        let err = transfer::send(receivers.accept().unwrap(), &header, &b"bin"[..]).unwrap_err();
        assert_eq!(format!("{err:#}"), "transfer refused: this member isn't waiting for a binary");

        let (link, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let pin = Pin::Published { semver: "0.9.0".into(), sums_sha256: [0; 32] };
        incoming.expect(pin.clone(), dir.clone(), Some(shutting(link.into())));
        transfer::send(receivers.accept().unwrap(), &header, &b"bin"[..]).unwrap();
        let err = transfer::send(receivers.accept().unwrap(), &header, &b"bin"[..]).unwrap_err();
        assert_eq!(format!("{err:#}"), "transfer refused: this member isn't waiting for a binary", "once");
        let start = std::time::Instant::now();
        while incoming.want.lock().unwrap().as_ref().unwrap().received.is_none() {
            assert!(start.elapsed() < Duration::from_secs(5), "received");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(std::io::Read::read(&mut &peer, &mut [0u8; 1]).unwrap(), 0, "the link is shut");
        let want = incoming.take().unwrap();
        assert_eq!(want.received, Some(dir.join("devsandbox")));
        assert_eq!(std::fs::read(dir.join("devsandbox")).unwrap(), b"bin");

        let (link, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let seq = incoming.expect(pin, dir.clone(), Some(shutting(link.into())));
        incoming.watch(seq, Duration::from_millis(20));
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(std::io::Read::read(&mut &peer, &mut [0u8; 1]).unwrap(), 0, "shut by the watch");
        assert_eq!(incoming.take().unwrap().why.as_deref(), Some("the peer sent no binary within 20ms"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
