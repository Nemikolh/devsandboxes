//! Who may open a terminal from elsewhere in an instance with no container
//! (docs/architecture/instances/lifecycle.md, *Who may*): one machine, by
//! its member key (`member.toml`'s `host-terminals`), or one paired device
//! (its record in `web-devices.json`), each given on this host's command
//! line and off until then.
//!
//! [`check`] is the one decision, and [`Elsewhere`] what a program started
//! for somebody elsewhere may enter: `devsandbox exec` refuses the rest
//! itself, from the record it is about to use, so neither a stale row nor a
//! name that moved to another instance widens anything.

use crate::state::{Instance, on_this_host};

pub const GIVES: &str = "a shell on this host as you, inside the OS's sandbox, in every instance with `isolation = \"none\"`";

pub const UNSANDBOXED: &str = "`os-sandbox = false` leaves it without the OS's sandbox, so only its own user can enter it, \
     from this host's command line or dashboard";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Elsewhere {
    Containers,
    Sandboxed,
}

impl Elsewhere {
    pub fn as_str(self) -> &'static str {
        match self {
            Elsewhere::Containers => "containers",
            Elsewhere::Sandboxed => "sandboxed",
        }
    }
}

pub fn enter(key: &str, instance: &Instance, from: Option<Elsewhere>) -> anyhow::Result<()> {
    let Some(from) = from else { return Ok(()) };
    check(key, instance, from == Elsewhere::Sandboxed, &Caller::Unnamed).map_err(anyhow::Error::msg)
}

pub enum Caller<'a> {
    Machine(&'a str),
    Device(&'a str),
    Unnamed,
}

impl Caller<'_> {
    pub fn command(&self) -> Option<String> {
        match self {
            Caller::Machine(name) => Some(format!("devsandbox machine set {name} --host-terminals on")),
            Caller::Device(id) => Some(format!("devsandbox web set {id} --host-terminals on")),
            Caller::Unnamed => None,
        }
    }
}

pub fn check(key: &str, instance: &Instance, allowed: bool, caller: &Caller) -> Result<(), String> {
    if !instance.on_host() {
        return Ok(());
    }
    if instance.os_sandbox.off {
        return Err(on_this_host(key, UNSANDBOXED));
    }
    if allowed {
        return Ok(());
    }
    let off = "terminals from elsewhere are off";
    Err(on_this_host(key, &match caller.command() {
        Some(command) => format!("{off} for this caller; on that host, `{command}` allows them"),
        None => off.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Container;

    fn instance(on_host: bool, off: bool) -> Instance {
        let text = "instance_id = \"i\"\nsandbox = \"app\"\ncontainer = \"devsandbox-app\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n";
        let mut instance: Instance = toml::from_str(text).unwrap();
        if on_host {
            instance.container = Container::OnHost;
        }
        instance.os_sandbox.off = off;
        instance
    }

    #[test]
    fn a_caller_elsewhere_enters_a_container_or_with_the_permission_a_sandboxed_instance() {
        let machine = "`devsandbox machine set box --host-terminals on`";
        let device = "`devsandbox web set D-1 --host-terminals on`";
        for (caller, command) in [(Caller::Machine("box"), Some(machine)), (Caller::Device("D-1"), Some(device)), (Caller::Unnamed, None)] {
            for (on_host, off, allowed, refused) in [
                (false, false, false, None),
                (false, false, true, None),
                (true, false, true, None),
                (true, false, false, Some("terminals from elsewhere are off")),
                (true, true, false, Some("`os-sandbox = false`")),
                (true, true, true, Some("`os-sandbox = false`")),
            ] {
                let got = check("app", &instance(on_host, off), allowed, &caller);
                match (got, refused) {
                    (Ok(()), None) => {}
                    (Err(why), Some(want)) => {
                        assert!(why.contains(want) && why.contains("`app` runs on this host"), "{why}");
                        assert_eq!(command.is_some_and(|c| why.contains(c)), !off && command.is_some(), "{why}");
                    }
                    (got, want) => panic!("on_host {on_host} off {off} allowed {allowed}: {got:?}, not {want:?}"),
                }
                let entered = enter("app", &instance(on_host, off), Some(if allowed { Elsewhere::Sandboxed } else { Elsewhere::Containers }));
                assert_eq!(entered.is_ok(), refused.is_none(), "`exec` by the same rule");
                enter("app", &instance(on_host, off), None).expect("its own user's terminal enters any");
            }
        }
    }
}
