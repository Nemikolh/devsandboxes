//! `port-env`: the ports an instance on the host is given, each in an env var
//! the config names (docs/architecture/instances/lifecycle.md, *Ports*), so
//! that parallel instances of one dev server don't meet on one.
//!
//! [`claim`] is called under the state lock, with the state the record goes
//! in, so two `run`s never choose the same port. A port recorded for any
//! instance or forward counts as taken whether or not anything listens on it.
//! Nothing holds it afterwards: the instance's own programs are to bind it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::devsbd::control;
use crate::state::State;

const SPAN: u16 = 1000;

const CONNECT_WAIT: Duration = Duration::from_millis(200);

pub(crate) fn check_name(name: &str) -> std::result::Result<(), &'static str> {
    if control::parse_env(&format!("{name}=")) != Ok((name.to_string(), String::new())) {
        return Err("isn't a valid env var name");
    }
    if ours(name) {
        return Err("is a variable the system or devsandbox sets");
    }
    Ok(())
}

fn ours(name: &str) -> bool {
    #[cfg(unix)]
    if super::os_sandbox::owns(name) || crate::credentials::host_logins::OWN_VARS.contains(&name) {
        return true;
    }
    control::denied_env(name) || name.starts_with("DEVSANDBOX_")
}

pub(super) fn claim(
    wanted: &BTreeMap<String, u16>,
    state: &State,
    free: impl Fn(u16) -> bool,
) -> Result<BTreeMap<String, u16>> {
    let forwards = state.instances.values().map(|i| &i.forwarded_ports).chain(state.global_forwarded_ports.values());
    let mut taken: BTreeSet<u16> = forwards.flat_map(|ports| ports.values().copied()).collect();
    taken.extend(state.instance_ports().chain(state.login_port));
    let mut given = BTreeMap::new();
    for (name, &preferred) in wanted {
        let last = preferred.saturating_add(SPAN - 1);
        let port = (preferred..=last)
            .find(|p| !taken.contains(p) && free(*p))
            .with_context(|| format!("`port-env`: no free port for `{name}` from {preferred} to {last}"))?;
        taken.insert(port);
        given.insert(name.clone(), port);
    }
    Ok(given)
}

pub(super) fn refuse_env(wanted: &BTreeMap<String, u16>, given: &[(String, String)]) -> Result<()> {
    if let Some((name, _)) = given.iter().find(|(name, _)| wanted.contains_key(name)) {
        bail!("--env `{name}`: the sandbox's `port-env` sets it");
    }
    Ok(())
}

pub(super) fn line(name: &str, port: u16, preferred: Option<u16>) -> String {
    match preferred.filter(|p| *p != port) {
        Some(preferred) => format!("port: {name}={port} ({preferred} is taken)"),
        None => format!("port: {name}={port}"),
    }
}

pub(super) fn free_here(port: u16) -> bool {
    let addresses: [SocketAddr; 4] = [
        (Ipv4Addr::LOCALHOST, port).into(),
        (Ipv4Addr::UNSPECIFIED, port).into(),
        (Ipv6Addr::LOCALHOST, port).into(),
        (Ipv6Addr::UNSPECIFIED, port).into(),
    ];
    addresses.into_iter().all(|address| {
        nothing_listens(address).unwrap_or_else(|e| !matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied))
    })
}

pub(crate) fn nothing_listens(address: SocketAddr) -> io::Result<bool> {
    drop(TcpListener::bind(address)?);
    let target = match address {
        SocketAddr::V4(a) if a.ip().is_unspecified() => (Ipv4Addr::LOCALHOST, a.port()).into(),
        SocketAddr::V6(a) if a.ip().is_unspecified() => (Ipv6Addr::LOCALHOST, a.port()).into(),
        _ => address,
    };
    Ok(TcpStream::connect_timeout(&target, CONNECT_WAIT).is_err())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Instance;

    fn wanted(entries: &[(&str, u16)]) -> BTreeMap<String, u16> {
        entries.iter().map(|(name, port)| (name.to_string(), *port)).collect()
    }

    fn on_host(ports: &[(&str, u16)]) -> Instance {
        let text = "sandbox = \"app\"\ncontainer = false\nfolder = \"/f\"\nworkspace = \"/f\"\ncreated_unix = 0\n";
        Instance { ports: wanted(ports), ..toml::from_str(text).unwrap() }
    }

    #[test]
    fn each_gets_the_port_it_prefers_or_the_next_free_one() {
        let state = State::default();
        let two = wanted(&[("API_PORT", 4000), ("PORT", 3000)]);
        assert_eq!(claim(&two, &state, |_| true).unwrap(), two);
        let moved = claim(&two, &state, |p| ![3000, 3001, 4000].contains(&p)).unwrap();
        assert_eq!(moved, wanted(&[("API_PORT", 4001), ("PORT", 3002)]));
        let same = claim(&wanted(&[("A", 3000), ("B", 3000)]), &state, |_| true).unwrap();
        assert_eq!(same, wanted(&[("A", 3000), ("B", 3001)]));
    }

    #[test]
    fn a_recorded_port_is_taken_though_nothing_listens_on_it() {
        let mut state = State::default();
        state.instances.insert("stopped-elsewhere".into(), Instance { project: "p2".into(), ..on_host(&[("PORT", 3000)]) });
        let forwarding = Instance { forwarded_ports: wanted(&[("3000", 3001)]), ..on_host(&[]) };
        state.instances.insert("forwarding".into(), forwarding);
        state.global_forwarded_ports.insert("p3".into(), wanted(&[("db:5432", 3002)]));
        state.login_port = Some(3003);
        let app = wanted(&[("PORT", 3000)]);
        assert_eq!(claim(&app, &state, |_| true).unwrap(), wanted(&[("PORT", 3004)]));
        state.instances.remove("stopped-elsewhere");
        assert_eq!(claim(&app, &state, |_| true).unwrap(), app, "gone with its record");
    }

    #[test]
    fn none_free_names_the_entry_and_the_top_of_the_range_is_not_passed() {
        let none = |preferred| claim(&wanted(&[("PORT", preferred)]), &State::default(), |_| false).unwrap_err().to_string();
        assert_eq!(none(3000), "`port-env`: no free port for `PORT` from 3000 to 3999");
        assert_eq!(none(65530), "`port-env`: no free port for `PORT` from 65530 to 65535");
    }

    #[test]
    fn claims_made_at_once_never_share_a_port() {
        let dir = std::env::temp_dir().join(format!("dsv-port-claims-{}", std::process::id()));
        let path = dir.join("state.toml");
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    State::update_at(path, |state| {
                        let ports = claim(&wanted(&[("API", 3000), ("PORT", 3000)]), state, |_| true)?;
                        state.instances.insert(format!("app-{n}"), Instance { ports, ..on_host(&[]) });
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        let state = State::load_at(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let given: BTreeSet<u16> = state.instance_ports().collect();
        assert_eq!(given, (3000..3016).collect());
    }

    #[test]
    fn a_listener_on_loopback_or_on_every_address_takes_its_port() {
        let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok();
        let mut on: Vec<SocketAddr> = vec![(Ipv4Addr::LOCALHOST, 0).into(), (Ipv4Addr::UNSPECIFIED, 0).into()];
        if v6 {
            on.extend([SocketAddr::from((Ipv6Addr::LOCALHOST, 0)), (Ipv6Addr::UNSPECIFIED, 0).into()]);
        }
        for address in on {
            let held = TcpListener::bind(address).unwrap();
            assert!(!free_here(held.local_addr().unwrap().port()), "{address}");
        }
    }

    #[test]
    fn a_name_the_system_or_devsandbox_sets_is_not_a_ports() {
        for good in ["PORT", "API_PORT", "_p", "vite_port"] {
            assert_eq!(check_name(good), Ok(()), "{good}");
        }
        for bad in ["", "A-B", "1A", "A=B", "A B", "É"] {
            assert_eq!(check_name(bad), Err("isn't a valid env var name"), "{bad:?}");
        }
        for ours in ["PATH", "HOME", "LD_PRELOAD", "DYLD_X", "TMPDIR", "GIT_DIR", "DEVSANDBOX_RUN"] {
            assert!(check_name(ours).is_err(), "{ours}");
        }
        #[cfg(unix)]
        for ours in ["CLAUDE_CONFIG_DIR", "CARGO_HOME", "npm_config_cache", "NPM_CONFIG_CACHE", "XDG_RUNTIME_DIR", "HTTPS_PROXY", "DOCKER_HOST"] {
            assert!(check_name(ours).is_err(), "{ours}");
        }
    }

    #[test]
    fn a_port_given_with_env_is_refused_not_ignored() {
        let given = |name: &str| refuse_env(&wanted(&[("PORT", 3000)]), &[(name.to_string(), "1".to_string())]);
        assert!(given("OTHER").is_ok());
        assert_eq!(given("PORT").unwrap_err().to_string(), "--env `PORT`: the sandbox's `port-env` sets it");
    }

    #[test]
    fn a_line_says_when_it_isnt_the_port_asked_for() {
        assert_eq!(line("PORT", 3000, Some(3000)), "port: PORT=3000");
        assert_eq!(line("PORT", 3001, Some(3000)), "port: PORT=3001 (3000 is taken)");
    }
}
