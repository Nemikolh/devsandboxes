//! How one host reaches another's devsandbox (docs/architecture/daemon/fleet.md,
//! *Transport*): [`Transport::dial`] of a target and a devsandbox command
//! line gives a [`Duplex`], one byte pipe to that command's stdio, which a
//! link (`fleet::link`) runs on. The seam keeps what carries the bytes one
//! module's business: ssh is the only implementation ([`Transport::ssh`]),
//! and tests hand back one end of an in-process socket pair
//! ([`Transport::new`]).

use std::ffi::OsString;
use std::sync::Arc;

use anyhow::Result;

use crate::serve::machines::ssh::{self, Duplex};

type Dial = dyn Fn(&str, &str, &[String]) -> Result<Duplex> + Send + Sync;

#[derive(Clone)]
pub struct Transport(Arc<Dial>);

impl Transport {
    pub fn ssh() -> Transport {
        Transport(Arc::new(|target, program, args| ssh::spawn(&ssh_argv(target, program, args)?)))
    }

    #[cfg(test)]
    pub fn new(dial: impl Fn(&str, &[String]) -> Result<Duplex> + Send + Sync + 'static) -> Transport {
        Transport(Arc::new(move |target, _, args| dial(target, args)))
    }

    pub fn dial(&self, target: &str, program: &str, args: &[String]) -> Result<Duplex> {
        (self.0)(target, program, args)
    }
}

fn ssh_argv(target: &str, program: &str, args: &[String]) -> Result<Vec<OsString>> {
    ssh::target_argv(target, &["-T", "-o", "BatchMode=yes"], program, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn the_ssh_argv() {
        let link = args(&["fleet-link", "--peer", "lap"]);
        let argv = ssh_argv("ssh://me@control_plane:2200", "devsandbox", &link).unwrap();
        let want = [
            "ssh",
            "-T",
            "-o",
            "BatchMode=yes",
            "-p",
            "2200",
            "--",
            "me@control_plane",
            r#"exec "$SHELL" -lc 'exec devsandbox '\''fleet-link'\'' '\''--peer'\'' '\''lap'\'''"#,
        ];
        assert_eq!(argv, want.map(OsString::from));
        assert_eq!(ssh_argv("control_plane", "devsandbox", &link).unwrap()[4..6], [OsString::from("--"), "control_plane".into()]);
        assert!(ssh_argv("-oProxyCommand=x", "devsandbox", &link).is_err());
        let custom = ssh_argv("control_plane", "~/bin/ds", &args(&["fleet-link"])).unwrap();
        assert_eq!(custom.last().unwrap(), r#"exec "$SHELL" -lc 'exec ~/bin/ds '\''fleet-link'\'''"#);
    }

    #[test]
    fn a_fake_sees_the_target_and_args() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let saw = Arc::clone(&seen);
        let transport = Transport::new(move |target, args| {
            *saw.lock().unwrap() = Some((target.to_string(), args.to_vec()));
            anyhow::bail!("no route")
        });
        let err = transport.clone().dial("me@control_plane", "devsandbox", &args(&["fleet-link"])).err().unwrap();
        assert_eq!(err.to_string(), "no route");
        assert_eq!(*seen.lock().unwrap(), Some(("me@control_plane".to_string(), args(&["fleet-link"]))));
    }
}
