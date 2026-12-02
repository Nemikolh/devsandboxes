//! `devsbd bridge`: run by the host as `exec -i <c> devsbd bridge`. Does the
//! `Hello` exchange with the daemon (control socket) and the host (stdio),
//! then copies bytes verbatim between the two; the daemon parses frames.
//!
//! The daemon handshake comes first, so a missing or mismatched daemon fails
//! the host's handshake instead of leaving a bridge that routes nowhere. The
//! host is offered only `OWN_CAPS & daemon caps`, so a forward is attempted
//! only when it can be served end to end. A mismatch is printed from the
//! helper's side and exits `proto::MISMATCH_EXIT`, so the host classifies it
//! without string-matching. Connecting retries for 2s and, when nothing
//! listens, starts one daemon itself (`docs/architecture/helper/protocol.md`);
//! that daemon's stdout is null because ours is the frame stream to the host.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::daemon::CTL;
use crate::proto::{self, caps};

const OWN_CAPS: u32 = caps::TCP_FORWARD | caps::PORT_INFO | caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND;

pub fn run(hash: &str) -> io::Result<()> {
    let ctl = connect_ctl()
        .map_err(|e| io::Error::new(e.kind(), format!("daemon not running ({CTL}: {e})")))?;
    let daemon = match proto::handshake(&mut ctl.try_clone()?, &mut ctl.try_clone()?, hash, OWN_CAPS) {
        Ok(peer) => peer,
        Err(e) => {
            if let Some(vm) = proto::version_mismatch(&e) {
                eprintln!("devsbd: {}", daemon_mismatch(vm));
                std::process::exit(proto::MISMATCH_EXIT);
            }
            return Err(e);
        }
    };
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    proto::handshake(&mut stdin, &mut stdout, hash, OWN_CAPS & daemon.caps)?;
    drop(stdout);

    let mut from_daemon = ctl.try_clone()?;
    std::thread::spawn(move || {
        let mut out = io::stdout().lock();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match from_daemon.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                        break;
                    }
                }
            }
        }
        std::process::exit(0);
    });
    let mut to_daemon = ctl;
    io::copy(&mut stdin, &mut to_daemon)?;
    Ok(())
}

fn daemon_mismatch(vm: &proto::VersionMismatch) -> String {
    let dir = if vm.peer < vm.ours { "older" } else { "newer" };
    format!(
        "daemon in container is {dir} (protocol {}) than this helper ({})",
        vm.peer, vm.ours
    )
}

fn connect_ctl() -> io::Result<UnixStream> {
    let mut tries = 40;
    let mut spawned = false;
    loop {
        match UnixStream::connect(CTL) {
            Ok(s) => return Ok(s),
            Err(e) if tries == 0 => return Err(e),
            Err(e) => {
                if !spawned && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) {
                    spawned = true;
                    let _ = spawn_daemon();
                }
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn spawn_daemon() -> io::Result<()> {
    Command::new(std::env::current_exe()?)
        .arg("daemon")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bridge_passes_every_daemon_cap() {
        assert_eq!(OWN_CAPS & crate::daemon::DAEMON_CAPS, crate::daemon::DAEMON_CAPS);
        assert_ne!(OWN_CAPS & caps::RPC, 0);
        assert_ne!(OWN_CAPS & caps::ENDPOINT, 0);
        assert_ne!(OWN_CAPS & caps::ENDPOINT_COMMAND, 0);
    }
}
