//! How a container finds its services, and the outside, where the runtime's
//! own DNS doesn't reach it or can't be counted on: Apple `container`, which
//! has none, docker under gVisor, whose network stack never sees docker's
//! resolver at 127.0.0.11, and podman, whose DNS can stop answering
//! (docs/architecture/instances/services.md, *Reaching a service*). Pure:
//! the backends inspect, exec and decide when.
//!
//! `/etc/hosts` and `/etc/resolv.conf` may be mounts, so both are rewritten
//! in place, never renamed over. Hosts entries are spliced into a root shell
//! script, which is why [`hosts_entry`] only lets plain tokens through;
//! `resolv.conf` content goes over stdin, and only lines understood are kept.

use std::collections::BTreeMap;
use std::net::IpAddr;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub const RESOLV_CONF_FROM_STDIN: &str = "cat > /etc/resolv.conf";

pub const INSPECT_FORMAT: &str = concat!(
    r#"{"Image":{{json .Image}},"Runtime":{{json .HostConfig.Runtime}},"#,
    r#""Networks":{{json .NetworkSettings.Networks}}}"#,
);

pub const PODMAN_INSPECT_FORMAT: &str = concat!(
    r#"{"Image":{{json .Image}},"Runtime":{{json .OCIRuntime}},"#,
    r#""Networks":{{json .NetworkSettings.Networks}}}"#,
);

#[derive(Debug, Deserialize)]
pub struct Inspected {
    #[serde(rename = "Image")]
    pub image: String,
    #[serde(rename = "Runtime", default)]
    pub runtime: Option<String>,
    #[serde(rename = "Networks", default)]
    networks: Option<BTreeMap<String, Endpoint>>,
}

#[derive(Debug, Deserialize)]
struct Endpoint {
    #[serde(rename = "IPAddress", default)]
    ip_address: String,
}

impl Inspected {
    pub fn parse(json: &str) -> Result<Inspected> {
        serde_json::from_str(json.trim()).context("unexpected `inspect` JSON")
    }

    pub fn under_gvisor(&self) -> bool {
        self.runtime.as_deref().is_some_and(super::gvisor::is_runtime)
    }

    fn shared_with<'a>(&'a self, other: &'a Inspected) -> impl Iterator<Item = &'a Endpoint> {
        let theirs = other.networks.as_ref();
        let shared = move |name: &String| theirs.is_some_and(|t| t.contains_key(name));
        self.networks.iter().flatten().filter(move |(name, _)| shared(name)).map(|(_, e)| e)
    }

    pub fn shares_a_network_with(&self, other: &Inspected) -> bool {
        self.shared_with(other).next().is_some()
    }

    pub fn ipv4_shared_with<'a>(&'a self, other: &'a Inspected) -> Option<&'a str> {
        self.shared_with(other).map(|e| e.ip_address.as_str()).find(|ip| !ip.is_empty())
    }
}

fn plain_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

pub fn hosts_entry(ip: &str, alias: &str) -> Result<(String, String)> {
    if !plain_token(alias) || !plain_token(ip) {
        bail!("cannot map service `{alias}` to `{ip}` in /etc/hosts");
    }
    Ok((ip.to_string(), alias.to_string()))
}

pub fn hosts_script(entries: &[(String, String)]) -> String {
    let mut script = String::from("set -e; h=/etc/hosts; ");
    for (ip, alias) in entries {
        script.push_str(&format!(
            "t=$(grep -v '[[:space:]]{alias}$' $h || [ $? -eq 1 ]); printf '%s\\n{ip} {alias}\\n' \"$t\" > $h; "
        ));
    }
    script
}

pub fn hosts_script_of_reachable(sandbox: &Inspected, services: &[(&str, Inspected)]) -> Result<String> {
    let (mut entries, mut without_address) = (Vec::new(), String::new());
    for (alias, service) in services {
        match service.ipv4_shared_with(sandbox) {
            Some(ip) => entries.push(hosts_entry(ip, alias)?),
            None if plain_token(alias) => without_address.push_str(&format!(
                "t=$(grep -v '[[:space:]]{alias}$' $h || [ $? -eq 1 ]); printf '%s\\n' \"$t\" > $h; "
            )),
            None => bail!("cannot take service `{alias}` out of /etc/hosts"),
        }
    }
    Ok(hosts_script(&entries) + &without_address)
}

pub fn resolv_conf(given: &str) -> Result<String> {
    let mut out = String::new();
    let (mut nameservers, mut loopback) = (0, None);
    for line in given.lines() {
        let words: Vec<&str> = line.split_whitespace().take_while(|w| !w.starts_with(['#', ';'])).collect();
        match words.as_slice() {
            ["nameserver", ip] => {
                let Ok(ip) = ip.parse::<IpAddr>() else { continue };
                if ip.to_canonical().is_loopback() {
                    loopback = Some(ip);
                    continue;
                }
                nameservers += 1;
            }
            ["search" | "domain" | "options", values @ ..] if !values.is_empty() && values.iter().all(|v| plain_token(v)) => {}
            _ => continue,
        }
        out.push_str(&words.join(" "));
        out.push('\n');
    }
    match (nameservers, loopback) {
        (0, Some(ip)) => bail!("its nameserver {ip} answers only on the engine's own loopback, not in the container"),
        (0, None) => bail!("no nameserver in it"),
        _ => {}
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_script_replaces_alias_line() {
        let script = hosts_script(&[("192.168.64.3".into(), "db".into())]);
        assert!(script.contains("grep -v '[[:space:]]db$'"));
        assert!(script.contains("192.168.64.3 db"));
        assert!(plain_token("db-primary.local"));
        assert!(!plain_token("db; rm -rf /"));
    }

    #[test]
    fn hosts_entries_are_plain_tokens() {
        assert_eq!(hosts_entry("10.0.0.2", "db").unwrap(), ("10.0.0.2".to_string(), "db".to_string()));
        for (ip, alias) in [("10.0.0.2", "a b"), ("10.0.0.2", "$(id)"), ("", "db"), ("10.0.0.2'", "db"), ("10.0.0.2", "")] {
            assert!(hosts_entry(ip, alias).is_err(), "{ip} {alias}");
        }
    }

    #[test]
    fn hosts_script_run_twice_keeps_one_line_per_alias_and_the_others() {
        let dir = std::env::temp_dir().join(format!("devsandbox-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n10.0.0.9 mydb\n").unwrap();
        for ip in ["10.0.0.2", "10.0.0.3"] {
            let entries = [hosts_entry(ip, "db").unwrap(), hosts_entry("10.0.1.2", "cache").unwrap()];
            let script = hosts_script(&entries).replace("h=/etc/hosts", &format!("h='{}'", hosts.display()));
            let done = std::process::Command::new(crate::runtime::SH).args(["-c", &script]).status().unwrap();
            assert!(done.success());
        }
        let text = std::fs::read_to_string(&hosts).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(text, "127.0.0.1 localhost\n10.0.0.9 mydb\n10.0.0.3 db\n10.0.1.2 cache\n");
    }

    #[test]
    fn a_service_without_an_address_loses_its_old_line_and_the_others_get_theirs() {
        let on = |networks: &str| Inspected::parse(&format!(r#"{{"Image":"sha256:ab","Networks":{networks}}}"#)).unwrap();
        let sandbox = on(r#"{"own":{"IPAddress":"10.1.0.3"}}"#);
        let services =
            [("db", on(r#"{"own":{"IPAddress":"10.1.0.7"}}"#)), ("stopped", on(r#"{"own":{"IPAddress":""}}"#)), ("late", on("{}"))];
        let dir = std::env::temp_dir().join(format!("devsandbox-hosts-reachable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n10.1.0.2 db\n10.1.0.4 stopped\n10.1.0.5 unstopped\n").unwrap();
        let script = hosts_script_of_reachable(&sandbox, &services).unwrap();
        let script = script.replace("h=/etc/hosts", &format!("h='{}'", hosts.display()));
        let done = std::process::Command::new(crate::runtime::SH).args(["-c", &script]).status().unwrap();
        let text = std::fs::read_to_string(&hosts).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(done.success());
        assert_eq!(text, "127.0.0.1 localhost\n10.1.0.5 unstopped\n10.1.0.7 db\n");
        for alias in ["$(id)", "a b"] {
            assert!(hosts_script_of_reachable(&sandbox, &[(alias, on("{}"))]).is_err(), "{alias}");
        }
    }

    #[test]
    fn a_failed_read_of_hosts_leaves_it_alone() {
        let dir = std::env::temp_dir().join(format!("devsandbox-hosts-nogrep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n").unwrap();
        let script = hosts_script(&[hosts_entry("10.0.0.2", "db").unwrap()])
            .replace("h=/etc/hosts", &format!("PATH=/nonexistent; h='{}'", hosts.display()));
        let out = std::process::Command::new(crate::runtime::SH).args(["-c", &script]).output().unwrap();
        let text = std::fs::read_to_string(&hosts).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!out.status.success());
        assert_eq!(text, "127.0.0.1 localhost\n");
    }

    #[test]
    fn resolv_conf_keeps_what_it_understands() {
        let given = "# Generated by Docker Engine.\n; old\n\nnameserver 168.63.129.16\nnameserver 2001:4860:4860::8888 # v6\n\
                     nameserver fe80::1%eth0\nsearch corp.example. lan\noptions edns0 ndots:0\nsortlist 10.0.0.0\n\
                     search $(id)\noptions\n\n# ExtServers: [host(127.0.0.53)]\n";
        assert_eq!(
            resolv_conf(given).unwrap(),
            "nameserver 168.63.129.16\nnameserver 2001:4860:4860::8888\nsearch corp.example. lan\noptions edns0 ndots:0\n"
        );
    }

    #[test]
    fn resolv_conf_skips_a_loopback_nameserver_when_another_is_left() {
        assert_eq!(resolv_conf("nameserver 127.0.0.53\nnameserver 1.1.1.1\n").unwrap(), "nameserver 1.1.1.1\n");
    }

    #[test]
    fn resolv_conf_without_a_usable_nameserver_is_an_error() {
        for given in ["", "# nameserver 1.1.1.1\n", "search lan\n", "nameserver\n", "nameserver dns.example\n"] {
            assert!(resolv_conf(given).unwrap_err().to_string().contains("no nameserver"), "{given:?}");
        }
        for given in ["nameserver 127.0.0.11\n", "nameserver ::1\n", "nameserver ::ffff:127.0.0.11\n"] {
            assert!(resolv_conf(given).unwrap_err().to_string().contains("loopback"), "{given:?}");
        }
    }

    #[test]
    fn a_services_address_is_the_one_on_a_network_the_sandbox_is_on() {
        let sandbox = Inspected::parse(
            r#"{"Image":"sha256:ab","Runtime":"runsc","Networks":{"own":{"IPAddress":"10.1.0.3"},"global":{"IPAddress":"10.2.0.3"}}}"#,
        )
        .unwrap();
        assert_eq!((sandbox.image.as_str(), sandbox.under_gvisor()), ("sha256:ab", true));
        let on_podman = Inspected::parse(r#"{"Image":"ab","Runtime":"devsandbox-gvisor","Networks":{}}"#).unwrap();
        assert!(on_podman.under_gvisor());
        let service = |networks: &str| {
            Inspected::parse(&format!(r#"{{"Image":"sha256:cd","Runtime":"runc","Networks":{networks}}}"#)).unwrap()
        };
        let both = service(r#"{"elsewhere":{"IPAddress":"10.9.0.2"},"own":{"IPAddress":"10.1.0.2"}}"#);
        assert_eq!(both.ipv4_shared_with(&sandbox), Some("10.1.0.2"));
        assert!(!both.under_gvisor() && both.shares_a_network_with(&sandbox));
        assert!(service(r#"{"own":{"IPAddress":""}}"#).shares_a_network_with(&sandbox));
        for apart in [r#"{"elsewhere":{"IPAddress":"10.9.0.2"}}"#, "{}", "null"] {
            assert!(!service(apart).shares_a_network_with(&sandbox), "{apart}");
        }
        for unreachable in [r#"{"elsewhere":{"IPAddress":"10.9.0.2"}}"#, r#"{"own":{"IPAddress":""}}"#, "{}", "null"] {
            assert_eq!(service(unreachable).ipv4_shared_with(&sandbox), None, "{unreachable}");
        }
    }
}
