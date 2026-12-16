//! The `tailscale` CLI as the daemon uses it for the web dashboard's
//! `tailscale` reach (docs/architecture/web/server.md, *Supervision*):
//! [`Tailscale::readiness`] reads `tailscale status --json` on each ask,
//! [`Tailscale::serve_on`] and [`Tailscale::serve_off`] set and remove the
//! `tailscale serve` rule on one HTTPS port, whatever holds it: the daemon
//! uses the web port, which no other rule normally takes, and turns off
//! only a rule it set.
//!
//! The CLI is the one on `PATH`, else the macOS app's bundled one
//! ([`find`]); without either the reach isn't offered. Every run is killed
//! past its timeout: `tailscale serve` without HTTPS certificates waits on
//! a link, so the daemon checks readiness before running it. [`Cli`]
//! builds the command, so tests run `sh` stand-ins, never a real tailnet.
//!
//! `serve-web` asks [`Tailscale::whois`] for the node behind a tailnet
//! address ([`is_tailnet`]) to name a pairing device: a hint, cleaned and
//! capped ([`whois_name`]), `None` on any failure.

use std::ffi::OsStr;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::daemon_config::WebReach;

pub const APP_CLI: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";
pub const TIMEOUT: Duration = Duration::from_secs(5);
pub const WHOIS_TIMEOUT: Duration = Duration::from_secs(2);
pub const NODE_NAME_CHARS: usize = 40;
pub const NOT_CONNECTED: &str = "Tailscale isn't connected";
pub const CERTS_OFF: &str = "HTTPS certificates are off in your tailnet: enable them at login.tailscale.com/admin/dns";

pub type Cli = Arc<dyn Fn(&[String]) -> Option<Command> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Absent,
    NotConnected,
    CertsOff,
    Unready(String),
    Ready { name: String },
}

impl Readiness {
    pub fn ready(&self) -> Result<&str, String> {
        match self {
            Readiness::Ready { name } => Ok(name),
            Readiness::Absent => Err("Tailscale isn't installed: no `tailscale` CLI".into()),
            Readiness::NotConnected => Err(NOT_CONNECTED.into()),
            Readiness::CertsOff => Err(CERTS_OFF.into()),
            Readiness::Unready(why) => Err(why.clone()),
        }
    }

    pub fn name(&self) -> Option<&str> {
        self.ready().ok()
    }
}

pub fn readiness(json: &str) -> Readiness {
    let status = match serde_json::from_str::<Value>(json) {
        Ok(status @ Value::Object(_)) => status,
        _ => return Readiness::Unready("tailscale status: an answer it can't read".into()),
    };
    if status["BackendState"] != "Running" {
        return Readiness::NotConnected;
    }
    if !status["CertDomains"].as_array().is_some_and(|domains| !domains.is_empty()) {
        return Readiness::CertsOff;
    }
    match crate::web_server::serve::tailnet_name(WebReach::Tailscale, status["Self"]["DNSName"].as_str()) {
        Ok(Some(name)) => Readiness::Ready { name },
        _ => Readiness::Unready("Tailscale gives this machine no usable DNS name".into()),
    }
}

pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => u32::from(v4) & 0xffc0_0000 == u32::from(Ipv4Addr::new(100, 64, 0, 0)),
        IpAddr::V6(v6) => v6.segments()[..3] == Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0).segments()[..3],
    }
}

pub fn whois_name(json: &str) -> Option<String> {
    let whois = serde_json::from_str::<Value>(json).ok()?;
    let clean = |name: &str| -> Option<String> {
        let kept: String = name.chars().filter(|c| !crate::web_devices::devices::hidden(*c)).collect();
        let kept: String = kept.trim().chars().take(NODE_NAME_CHARS).collect();
        let kept = kept.trim_end();
        (!kept.is_empty()).then(|| kept.to_string())
    };
    let node = &whois["Node"];
    let hostname = node["Hostinfo"]["Hostname"].as_str().filter(|h| !h.trim().eq_ignore_ascii_case("localhost"));
    hostname.into_iter().chain(node["ComputedName"].as_str()).find_map(clean)
}

pub fn find(path: Option<&OsStr>, app: Option<&Path>, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("tailscale"))
        .find(|cli| exists(cli));
    on_path.or_else(|| app.filter(|app| exists(app)).map(Path::to_path_buf))
}

pub fn system_cli() -> Cli {
    Arc::new(|args| {
        let app = cfg!(target_os = "macos").then_some(Path::new(APP_CLI));
        let cli = find(std::env::var_os("PATH").as_deref(), app, Path::is_file)?;
        let mut cmd = Command::new(cli);
        cmd.args(args);
        Some(cmd)
    })
}

#[derive(Clone)]
pub struct Tailscale {
    cli: Cli,
    timeout: Duration,
}

impl Tailscale {
    pub fn new(cli: Cli, timeout: Duration) -> Tailscale {
        Tailscale { cli, timeout }
    }

    pub fn system() -> Tailscale {
        Tailscale::new(system_cli(), TIMEOUT)
    }

    pub fn readiness(&self) -> Readiness {
        match self.run(&["status", "--json"]) {
            None => Readiness::Absent,
            Some(Err(why)) => Readiness::Unready(format!("tailscale status: {why}")),
            Some(Ok(out)) => readiness(&out),
        }
    }

    pub fn serve_on(&self, port: u16) -> Result<(), String> {
        self.done(&["serve", "--bg", &format!("--https={port}"), &format!("http://127.0.0.1:{port}")])
    }

    pub fn serve_off(&self, port: u16) -> Result<(), String> {
        self.done(&["serve", &format!("--https={port}"), "off"])
    }

    pub fn whois(&self, addr: IpAddr) -> Option<String> {
        let out = self.run(&["whois", "--json", &addr.to_string()])?.ok()?;
        whois_name(&out)
    }

    fn done(&self, args: &[&str]) -> Result<(), String> {
        match self.run(args) {
            None => Err("no `tailscale` CLI".into()),
            Some(ran) => ran.map(drop),
        }
    }

    fn run(&self, args: &[&str]) -> Option<Result<String, String>> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let cmd = (self.cli)(&args)?;
        Some(run(cmd, self.timeout))
    }
}

fn run(mut cmd: Command, timeout: Duration) -> Result<String, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run it: {e}"))?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer in {timeout:?}"));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot wait for it: {e}"));
            }
        }
    };
    let collect = |rx: mpsc::Receiver<String>| rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
    let (stdout, stderr) = (collect(out), collect(err));
    if status.success() {
        return Ok(stdout);
    }
    let last = stderr.lines().map(str::trim).rev().find(|l| !l.is_empty()).map(String::from);
    Err(last.unwrap_or_else(|| match status.code() {
        Some(code) => format!("exit {code}"),
        None => status.to_string(),
    }))
}

fn drain(from: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut from) = from {
        let _ = std::thread::Builder::new().name("tailscale-out".into()).spawn(move || {
            let mut buf = Vec::new();
            let _ = from.read_to_end(&mut buf);
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
    }
    rx
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    const RUNNING: &str = r#"{"BackendState": "Running", "CertDomains": ["mac.tail1.ts.net"], "Self": {"DNSName": "Mac.tail1.ts.net."}}"#;

    pub(crate) fn stand_in(script: &str) -> (Tailscale, Arc<Mutex<Vec<String>>>) {
        let script = script.to_string();
        let ran: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&ran);
        let cli: Cli = Arc::new(move |args| {
            log.lock().unwrap().push(args.join(" "));
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &script, "tailscale"]).args(args);
            Some(cmd)
        });
        (Tailscale::new(cli, Duration::from_millis(500)), ran)
    }

    #[test]
    fn it_is_ready_when_connected_with_certificates_and_a_dns_name() {
        assert_eq!(readiness(RUNNING), Readiness::Ready { name: "mac.tail1.ts.net".into() });
        assert_eq!(readiness(RUNNING).name(), Some("mac.tail1.ts.net"));
    }

    #[test]
    fn it_says_why_it_is_not_ready() {
        let stopped = r#"{"BackendState": "Stopped", "CertDomains": ["mac.tail1.ts.net"], "Self": {"DNSName": "mac.tail1.ts.net."}}"#;
        assert_eq!(readiness(stopped), Readiness::NotConnected);
        assert_eq!(readiness(stopped).ready(), Err(NOT_CONNECTED.into()));
        for certs in [r#""CertDomains": null,"#, r#""CertDomains": [],"#, ""] {
            let json = format!(r#"{{"BackendState": "Running", {certs} "Self": {{"DNSName": "mac.tail1.ts.net."}}}}"#);
            assert_eq!(readiness(&json), Readiness::CertsOff, "{json}");
        }
        assert_eq!(readiness(&json_without_name()).ready(), Err("Tailscale gives this machine no usable DNS name".into()));
        let bad = r#"{"BackendState": "Running", "CertDomains": ["x"], "Self": {"DNSName": "localhost."}}"#;
        assert!(matches!(readiness(bad), Readiness::Unready(_)), "a name serve-web would refuse");
        for junk in ["", "hello", "[]", "{"] {
            assert_eq!(readiness(junk), Readiness::Unready("tailscale status: an answer it can't read".into()), "{junk}");
        }
    }

    fn json_without_name() -> String {
        r#"{"BackendState": "Running", "CertDomains": ["mac.tail1.ts.net"], "Self": {}}"#.into()
    }

    #[test]
    fn the_cli_is_the_one_on_path_else_the_macos_app_s() {
        let has = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == Path::new(n));
        let path = OsStr::new("relative:/usr/bin:/opt/homebrew/bin");
        let app = Some(Path::new(APP_CLI));
        assert_eq!(find(Some(path), app, has(&["/opt/homebrew/bin/tailscale", APP_CLI])), Some("/opt/homebrew/bin/tailscale".into()));
        assert_eq!(find(Some(path), app, has(&[APP_CLI])), Some(APP_CLI.into()));
        assert_eq!(find(Some(path), None, has(&[APP_CLI])), None, "the app's CLI on macOS only");
        assert_eq!(find(None, app, has(&[])), None);
        assert_eq!(find(Some(path), app, has(&["relative/tailscale"])), None, "never a relative PATH entry");
    }

    #[test]
    fn readiness_runs_status_json_and_a_failing_or_silent_cli_is_not_ready_but_offered() {
        let (ts, ran) = stand_in(&format!("echo '{RUNNING}'"));
        assert_eq!(ts.readiness().name(), Some("mac.tail1.ts.net"));
        assert_eq!(*ran.lock().unwrap(), ["status --json"]);
        let (ts, _) = stand_in("echo 'failed to connect to local tailscaled' >&2; exit 1");
        assert_eq!(ts.readiness(), Readiness::Unready("tailscale status: failed to connect to local tailscaled".into()));
        let (ts, _) = stand_in("exec sleep 5");
        let asked = Instant::now();
        assert_eq!(ts.readiness(), Readiness::Unready("tailscale status: no answer in 500ms".into()));
        assert!(asked.elapsed() < Duration::from_secs(3), "killed past the timeout");
        let absent = Tailscale::new(Arc::new(|_| None), TIMEOUT);
        assert_eq!(absent.readiness(), Readiness::Absent);
        assert!(absent.serve_on(7690).is_err());
    }

    #[test]
    fn a_tailnet_address_is_in_tailscale_s_cgnat_or_ula_range() {
        for (ip, tailnet) in [
            ("100.63.255.255", false),
            ("100.64.0.0", true),
            ("100.127.255.255", true),
            ("100.128.0.0", false),
            ("fd7a:115c:a1e0::1", true),
            ("fd7a:115c:a1e1::1", false),
            ("::ffff:100.64.0.1", true),
            ("::ffff:192.168.0.1", false),
            ("192.168.0.1", false),
            ("127.0.0.1", false),
        ] {
            assert_eq!(is_tailnet(ip.parse().unwrap()), tailnet, "{ip}");
        }
    }

    #[test]
    fn the_whois_name_is_the_node_s_hostname_else_its_computed_name_cleaned_and_capped() {
        let whois = |hostname: &str, computed: &str| {
            json!({"Node": {"Name": "sams-macbook-pro.taile89ee6.ts.net.", "ComputedName": computed, "Hostinfo": {"Hostname": hostname}}, "UserProfile": {}, "CapMap": {}})
                .to_string()
        };
        assert_eq!(whois_name(&whois("Sam’s MacBook Pro", "sams-macbook-pro")).as_deref(), Some("Sam’s MacBook Pro"));
        assert_eq!(whois_name(&whois("  ", "sams-macbook-pro")).as_deref(), Some("sams-macbook-pro"));
        assert_eq!(whois_name(&whois("\u{7}\u{202e}", " sams-iphone ")).as_deref(), Some("sams-iphone"));
        assert_eq!(whois_name(r#"{"Node": {"ComputedName": "sams-iphone"}}"#).as_deref(), Some("sams-iphone"));
        let iphone = json!({"Node": {"Name": "iphone182.taile89ee6.ts.net.", "ComputedName": "iphone182", "ComputedNameWithHost": "iphone182 (localhost)", "Hostinfo": {"Hostname": "localhost", "OS": "iOS"}}});
        assert_eq!(whois_name(&iphone.to_string()).as_deref(), Some("iphone182"), "iOS reports localhost: the admin console's name instead");
        assert_eq!(whois_name(&whois(" LocalHost ", "pixel-8")).as_deref(), Some("pixel-8"));
        assert_eq!(whois_name(&whois(" Sam’s\n iPhone\u{200b} ", "x")).as_deref(), Some("Sam’s iPhone"));
        let long = whois_name(&whois(&"é".repeat(100), "x")).unwrap();
        assert_eq!(long, "é".repeat(NODE_NAME_CHARS));
        let spaced = format!("{} b", "a".repeat(NODE_NAME_CHARS - 1));
        assert_eq!(whois_name(&whois(&spaced, "x")), Some("a".repeat(NODE_NAME_CHARS - 1)), "no trailing space after the cut");
        for junk in ["", "peer not found", "[]", "{}", r#"{"Node": {"Hostinfo": {"Hostname": 3}}}"#, &whois("", "")] {
            assert_eq!(whois_name(junk), None, "{junk}");
        }
    }

    #[test]
    fn whois_asks_about_the_address_and_any_failure_is_no_name() {
        let answer = r#"{"Node": {"ComputedName": "sams-iphone", "Hostinfo": {"Hostname": "Sam’s iPhone"}}}"#;
        let (ts, ran) = stand_in(&format!("echo '{answer}'"));
        assert_eq!(ts.whois("100.64.0.5".parse().unwrap()).as_deref(), Some("Sam’s iPhone"));
        assert_eq!(*ran.lock().unwrap(), ["whois --json 100.64.0.5"]);
        let (ts, _) = stand_in("echo 'peer not found' >&2; exit 1");
        assert_eq!(ts.whois("100.64.0.5".parse().unwrap()), None);
        let (ts, _) = stand_in("echo garbage");
        assert_eq!(ts.whois("100.64.0.5".parse().unwrap()), None);
        let (ts, _) = stand_in("exec sleep 5");
        let asked = Instant::now();
        assert_eq!(ts.whois("100.64.0.5".parse().unwrap()), None);
        assert!(asked.elapsed() < Duration::from_secs(3), "killed past the timeout");
        assert_eq!(Tailscale::new(Arc::new(|_| None), TIMEOUT).whois("100.64.0.5".parse().unwrap()), None);
    }

    #[test]
    fn serve_sets_and_removes_the_rule_on_its_own_port_and_fails_with_the_cli_s_last_line() {
        let (ts, ran) = stand_in("exit 0");
        assert_eq!((ts.serve_on(7690), ts.serve_off(7690)), (Ok(()), Ok(())));
        assert_eq!(*ran.lock().unwrap(), ["serve --bg --https=7690 http://127.0.0.1:7690", "serve --https=7690 off"]);
        let (ts, _) = stand_in("echo noise >&2; echo 'serve config denied' >&2; echo >&2; exit 1");
        assert_eq!(ts.serve_on(7690), Err("serve config denied".into()));
        let (ts, _) = stand_in("exit 3");
        assert_eq!(ts.serve_off(7690), Err("exit 3".into()));
    }
}
