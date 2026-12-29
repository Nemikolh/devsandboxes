//! `devsandbox web start|stop|status|devices|rename|set|revoke|pending|approve|deny`
//! (docs/reference/web-cli.md): the web dashboard's server, run by the
//! daemon, its paired devices and the pairing requests waiting for their
//! code, through the daemon's `web.*`, `webDevices.*` and `webPairing.*`
//! methods. `start` waits up to [`START_WAIT`] for the server to listen
//! and, with `tailscale` on, for its node to ask for a login or be ready.
//! Approving takes the 6 digits the device shows, never a yes/no
//! (docs/architecture/web/devices.md).
//! `rename`, `set` and `revoke` take a device id or a unique device name.

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Envelope;
use crate::daemon_config::{WebReach, WebReaches};
use crate::render::Cell;
use crate::serve::api::{PairingDecided, PairingRequest, WebDevice, WebReachChoice, WebStatus};
use crate::serve::client::{self, Conn};
use crate::serve::endpoint;
use crate::serve::proto::Response;
use crate::style::{Role, Style};

type Call<'a> = dyn FnMut(&str, Value) -> Result<Response> + 'a;

#[derive(Clone, Copy)]
struct View {
    style: Style,
    now: u64,
    utc_offset: i64,
}

impl View {
    fn stdout() -> View {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        View { style: Style::stdout(), now, utc_offset: crate::inbox::clock::local_utc_offset() }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Devices {
    devices: Vec<WebDevice>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    requests: Vec<PairingRequest>,
}

fn connect() -> Result<Conn> {
    client::connect(&endpoint::socket_dir()?, "cli").context("the web dashboard needs devsandbox serve")
}

const START_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const START_POLL: std::time::Duration = std::time::Duration::from_millis(100);

pub fn start(port: Option<u16>, reaches: Vec<WebReach>, json: bool) -> Result<()> {
    run(|call, view| start_with(call, port, &reaches, json, view, &mut || std::thread::sleep(START_POLL)))
}

pub fn stop(json: bool) -> Result<()> {
    run(|call, view| stop_with(call, json, view))
}

pub fn status(json: bool) -> Result<()> {
    run(|call, view| status_with(call, json, view))
}

fn run(with: impl FnOnce(&mut Call, View) -> Result<String>) -> Result<()> {
    let mut conn = connect()?;
    print!("{}", with(&mut |m, p| conn.call(m, p), View::stdout())?);
    Ok(())
}

pub fn devices(json: bool) -> Result<()> {
    run(|call, view| devices_with(call, json, view))
}

pub fn pending(json: bool) -> Result<()> {
    run(|call, view| pending_with(call, json, view))
}

pub fn approve(code: &str, json: bool) -> Result<()> {
    run(|call, view| approve_with(call, code, json, view))
}

pub fn deny(request: &str, json: bool) -> Result<()> {
    run(|call, view| deny_with(call, request, json, view))
}

pub fn rename(device: &str, name: &str, json: bool) -> Result<()> {
    run(|call, view| rename_with(call, device, name, json, view))
}

pub fn set(device: &str, host_terminals: bool, json: bool) -> Result<()> {
    run(|call, view| set_with(call, device, host_terminals, json, view))
}

pub fn revoke(device: &str, json: bool) -> Result<()> {
    run(|call, view| revoke_with(call, device, json, view))
}

fn result<T: DeserializeOwned>(r: Response, method: &str) -> Result<T> {
    if let Some(e) = r.error {
        bail!("{}", e.message);
    }
    serde_json::from_value(r.result.unwrap_or(Value::Null)).with_context(|| format!("unexpected {method} answer"))
}

fn shown<T: Serialize>(json: bool, data: &T, verb: &str, text: impl FnOnce() -> String) -> Result<String> {
    if !json {
        return Ok(text());
    }
    let doc = serde_json::to_string_pretty(&Envelope::new(data)).with_context(|| format!("serialize web {verb}"))?;
    Ok(doc + "\n")
}

fn start_with(call: &mut Call, port: Option<u16>, reaches: &[WebReach], json: bool, view: View, pause: &mut dyn FnMut()) -> Result<String> {
    let mut params = serde_json::Map::new();
    if let Some(port) = port {
        params.insert("port".into(), json!(port));
    }
    if !reaches.is_empty() {
        let reaches: WebReaches = reaches.iter().copied().collect();
        params.insert("reaches".into(), json!(reaches.iter().map(|r| r.as_str()).collect::<Vec<_>>()));
    }
    let mut status: WebStatus = result(call("web.start", Value::Object(params))?, "web.start")?;
    for _ in 0..START_WAIT.as_millis() / START_POLL.as_millis() {
        if (status.running && node_settled(&status)) || status.error.is_some() || !status.enabled {
            break;
        }
        pause();
        status = result(call("web.status", Value::Null)?, "web.status")?;
    }
    shown(json, &status, "start", || {
        let mut out = status_text(view.style, &status);
        if status.running && !node_settled(&status) {
            out.push_str("`devsandbox web status` shows the node's login link if it needs one\n");
        }
        if status.running {
            let here = status.reaches == [WebReach::Local.as_str()];
            let open = if here { "open the address in a browser here" } else { "open the address on it" };
            out.push_str(&format!(
                "pair a device: {open}, then type the code it shows in the dashboard's Web UI tab or `devsandbox web approve <code>`\n"
            ));
        }
        out
    })
}

fn stop_with(call: &mut Call, json: bool, view: View) -> Result<String> {
    let status: WebStatus = result(call("web.stop", Value::Null)?, "web.stop")?;
    shown(json, &status, "stop", || view.style.ok("stopped the web server (kept stopped when the daemon starts again)") + "\n")
}

fn status_with(call: &mut Call, json: bool, view: View) -> Result<String> {
    let status: WebStatus = result(call("web.status", Value::Null)?, "web.status")?;
    shown(json, &status, "status", || status_text(view.style, &status))
}

fn status_text(style: Style, s: &WebStatus) -> String {
    let mut out = match (s.enabled, s.running, s.pid) {
        (false, ..) => "stopped (`devsandbox web start` runs it)\n".to_string(),
        (true, true, Some(pid)) => style.ok(&format!("running, pid {pid}")) + "\n",
        (true, true, None) => style.ok("running") + "\n",
        (true, false, _) if s.error.is_some() => format!("not running, starting it again (restarts: {})\n", s.restarts),
        (true, false, _) => "starting\n".to_string(),
    };
    if s.enabled {
        let on: Vec<&WebReachChoice> = s.choices.iter().filter(|c| c.on).collect();
        let width = on.iter().map(|c| c.reach.chars().count()).max().unwrap_or(0);
        for c in on {
            let address = c.address.as_deref().unwrap_or(match c.reach.parse() {
                Ok(WebReach::Network) => "no network address a phone could reach",
                Ok(WebReach::Tailscale) => "once its node is ready",
                _ => "no address now",
            });
            out.push_str(&format!("  {:<width$}  {address}\n", c.reach));
        }
        if let Some(why) = node(s).and_then(|c| c.why.as_deref()) {
            match crate::serve::web::login_url(why) {
                Some(url) => out.push_str(&format!("log in to add this machine's dashboard node to your tailnet: {url}\n")),
                None => out.push_str(&format!("{why}\n")),
            }
        }
        if s.running && s.restarts > 0 {
            out.push_str(&format!("restarts: {}\n", s.restarts));
        }
    }
    if let Some(error) = &s.error {
        out.push_str(&format!("last error: {error}\n"));
    }
    out
}

fn node(s: &WebStatus) -> Option<&WebReachChoice> {
    s.choices.iter().find(|c| c.on && c.reach == WebReach::Tailscale.as_str())
}

fn node_settled(s: &WebStatus) -> bool {
    node(s).is_none_or(|c| c.address.is_some() || !c.available || c.why.as_deref().and_then(crate::serve::web::login_url).is_some())
}

fn listed(call: &mut Call) -> Result<Vec<WebDevice>> {
    let listed: Devices = result(call("webDevices.list", Value::Null)?, "webDevices.list")?;
    Ok(listed.devices)
}

fn devices_with(call: &mut Call, json: bool, view: View) -> Result<String> {
    let listed = Devices { devices: listed(call)? };
    shown(json, &listed, "devices", || devices_text(view, &listed.devices))
}

fn devices_text(view: View, list: &[WebDevice]) -> String {
    if list.is_empty() {
        return "no paired devices\n".into();
    }
    let age = |at| Cell::new(crate::inbox::clock::short_age(at, view.now, view.utc_offset), Role::Dim);
    let cells: Vec<[Cell; 5]> = list
        .iter()
        .map(|d| {
            let host_terminals = if d.host_terminals { Cell::from("on") } else { Cell::new("off", Role::Dim) };
            [d.id.as_str().into(), Cell::new(d.name.as_str(), Role::Name), host_terminals, age(d.paired), age(d.last_seen)]
        })
        .collect();
    crate::render::table(view.style, &["ID", "NAME", "HOST TERMINALS", "PAIRED", "LAST SEEN"], &cells)
}

fn pending_with(call: &mut Call, json: bool, view: View) -> Result<String> {
    let listed: Pending = result(call("webPairing.pending", Value::Null)?, "webPairing.pending")?;
    shown(json, &listed, "pending", || pending_text(view.style, &listed.requests))
}

fn pending_text(style: Style, list: &[PairingRequest]) -> String {
    if list.is_empty() {
        return "no pairing requests\n".into();
    }
    let cells: Vec<[Cell; 4]> = list
        .iter()
        .map(|r| {
            [
                r.id.as_str().into(),
                Cell::new(r.name.as_str(), Role::Name),
                r.address.as_str().into(),
                Cell::new(crate::render::humanize_secs(r.age), Role::Dim),
            ]
        })
        .collect();
    crate::render::table(style, &["ID", "NAME", "ADDRESS", "AGE"], &cells)
}

fn pairing_code(typed: &str) -> Option<String> {
    let code: String = typed.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    (code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())).then_some(code)
}

fn decided(call: &mut Call, params: Value, code: Option<&str>) -> Result<PairingDecided> {
    let r = call("webPairing.decide", params)?;
    match (&r.error, code) {
        (Some(e), Some(code)) if e.code == "not-found" => {
            bail!("no pairing request shows code {code} (decided already, expired, or mistyped)")
        }
        _ => result(r, "webPairing.decide"),
    }
}

fn approve_with(call: &mut Call, typed: &str, json: bool, view: View) -> Result<String> {
    let Some(code) = pairing_code(typed) else {
        bail!("`{typed}` isn't a pairing code: the 6 digits the device shows (`482913`, or `482 913`)")
    };
    let done = decided(call, json!({ "code": code }), Some(&code))?;
    shown(json, &done, "approve", || {
        let line = match &done.device {
            Some(d) => format!("paired {} as {}", d.name, d.id),
            None => format!("approved {}", done.request),
        };
        view.style.ok(&line) + "\n"
    })
}

fn deny_with(call: &mut Call, arg: &str, json: bool, view: View) -> Result<String> {
    let done = if arg.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("P-")) {
        decided(call, json!({ "id": arg.to_ascii_uppercase(), "deny": true }), None)?
    } else if let Some(code) = pairing_code(arg) {
        decided(call, json!({ "code": code, "deny": true }), Some(&code))?
    } else {
        bail!("`{arg}` is neither a pairing request id (`P-…`) nor a pairing code (the 6 digits the device shows)")
    };
    shown(json, &done, "deny", || view.style.ok(&format!("denied {}", done.request)) + "\n")
}

fn resolve(call: &mut Call, arg: &str) -> Result<WebDevice> {
    let mut devices = listed(call)?;
    if let Some(at) = devices.iter().position(|d| d.id == arg) {
        return Ok(devices.swap_remove(at));
    }
    let mut named: Vec<WebDevice> = devices.into_iter().filter(|d| d.name == arg).collect();
    match named.len() {
        0 => bail!("no web device `{arg}` (an id or a name, as `devsandbox web devices` lists them)"),
        1 => Ok(named.remove(0)),
        n => {
            let ids: Vec<&str> = named.iter().map(|d| d.id.as_str()).collect();
            bail!("{n} web devices are named `{arg}` ({}): give its id", ids.join(", "))
        }
    }
}

fn rename_with(call: &mut Call, arg: &str, name: &str, json: bool, view: View) -> Result<String> {
    let device = resolve(call, arg)?;
    let renamed: WebDevice = result(call("webDevices.rename", json!({ "id": device.id, "name": name }))?, "webDevices.rename")?;
    shown(json, &renamed, "rename", || view.style.ok(&format!("renamed {} to {}", renamed.id, renamed.name)) + "\n")
}

fn set_with(call: &mut Call, arg: &str, host_terminals: bool, json: bool, view: View) -> Result<String> {
    let device = resolve(call, arg)?;
    let set: WebDevice = result(call("webDevices.set", json!({ "id": device.id, "host_terminals": host_terminals }))?, "webDevices.set")?;
    shown(json, &set, "set", || {
        let line = match set.host_terminals {
            true => format!("{} ({}): host terminals on: it can open {}", set.id, set.name, crate::host_terminals::GIVES),
            false => format!("{} ({}): host terminals off: what it had open is hung up, its sessions keep running here", set.id, set.name),
        };
        view.style.ok(&line) + "\n"
    })
}

fn revoke_with(call: &mut Call, arg: &str, json: bool, view: View) -> Result<String> {
    let device = resolve(call, arg)?;
    let answer: Value = result(call("webDevices.revoke", json!({ "id": device.id }))?, "webDevices.revoke")?;
    shown(json, &answer, "revoke", || view.style.ok(&format!("revoked {} ({})", device.id, device.name)) + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn view() -> View {
        View { style: Style::plain(), now: NOW, utc_offset: 0 }
    }

    fn device(id: &str, name: &str) -> WebDevice {
        WebDevice { id: id.into(), name: name.into(), paired: NOW - 3 * 86_400, last_seen: NOW - 2 * 3600, host_terminals: false }
    }

    fn request() -> PairingRequest {
        PairingRequest { id: "P-7Q2M9XK4TB0D".into(), name: "iPhone · Safari".into(), address: "192.168.1.23".into(), age: 42 }
    }

    struct Daemon {
        devices: Vec<WebDevice>,
        answer: Option<Response>,
        sent: Vec<(String, Value)>,
    }

    impl Daemon {
        fn new(devices: Vec<WebDevice>, answer: Response) -> Daemon {
            Daemon { devices, answer: Some(answer), sent: Vec::new() }
        }

        fn call(&mut self) -> impl FnMut(&str, Value) -> Result<Response> + '_ {
            move |method, params| match method {
                "webDevices.list" => Ok(Response::ok(None, json!({ "devices": self.devices }))),
                "webPairing.pending" => Ok(Response::ok(None, json!({ "requests": [request()] }))),
                m => {
                    self.sent.push((m.to_string(), params));
                    Ok(self.answer.take().expect("answered once"))
                }
            }
        }
    }

    fn web(enabled: bool, running: bool, error: Option<&str>) -> WebStatus {
        WebStatus {
            enabled,
            running,
            pid: running.then_some(4242),
            port: 7690,
            reaches: vec!["local".into(), "network".into()],
            choices: crate::serve::web::choices(7690, Some(std::net::Ipv4Addr::new(192, 168, 0, 237)), &crate::serve::web::Node::Absent, &on(&[WebReach::Local, WebReach::Network])),
            urls: vec!["http://127.0.0.1:7690/".into(), "http://192.168.0.237:7690/".into()],
            error: error.map(Into::into),
            restarts: u32::from(error.is_some()) * 2,
        }
    }

    fn on(reaches: &[WebReach]) -> WebReaches {
        reaches.iter().copied().collect()
    }

    struct Server {
        answers: Vec<WebStatus>,
        sent: Vec<(String, Value)>,
    }

    impl Server {
        fn call(&mut self) -> impl FnMut(&str, Value) -> Result<Response> + '_ {
            move |method, params| {
                self.sent.push((method.to_string(), params));
                let answer = if self.answers.len() > 1 { self.answers.remove(0) } else { self.answers[0].clone() };
                Ok(Response::ok(None, serde_json::to_value(answer).unwrap()))
            }
        }
    }

    #[test]
    fn start_sends_where_waits_until_it_listens_and_says_how_to_pair() {
        let mut s = Server { answers: vec![web(true, false, None), web(true, false, None), web(true, true, None)], sent: vec![] };
        let mut pauses = 0;
        let picked = [WebReach::Network, WebReach::Local, WebReach::Network];
        let out = start_with(&mut s.call(), Some(7699), &picked, false, view(), &mut || pauses += 1).unwrap();
        assert_eq!(pauses, 2);
        let methods: Vec<&str> = s.sent.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["web.start", "web.status", "web.status"]);
        assert_eq!(s.sent[0].1, json!({"port": 7699, "reaches": ["local", "network"]}));
        assert_eq!(
            out,
            "running, pid 4242\n  local    http://127.0.0.1:7690/\n  network  http://192.168.0.237:7690/\n\
             pair a device: open the address on it, then type the code it shows in the dashboard's Web UI tab or `devsandbox web approve <code>`\n"
        );

        let mut here = web(true, true, None);
        here.reaches = vec!["local".into()];
        here.choices[1].on = false;
        let mut s = Server { answers: vec![here], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[WebReach::Local], false, view(), &mut || {}).unwrap();
        assert!(out.starts_with("running, pid 4242\n  local  http://127.0.0.1:7690/\npair a device"), "{out}");
        assert!(out.ends_with("pair a device: open the address in a browser here, then type the code it shows in the dashboard's Web UI tab or `devsandbox web approve <code>`\n"), "{out}");

        let mut s = Server { answers: vec![web(true, false, None)], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[], true, view(), &mut || {}).unwrap();
        assert_eq!(s.sent[0].1, json!({}), "no reach: the saved set");
        assert_eq!(s.sent.len(), 1 + (START_WAIT.as_millis() / START_POLL.as_millis()) as usize, "gives up waiting");
        assert_eq!(data(&out)["running"], false);

        let busy = "devsandbox: cannot listen on 0.0.0.0 port 7690: Address already in use (exit 1)";
        let mut s = Server { answers: vec![web(true, false, Some(busy))], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[], false, view(), &mut || {}).unwrap();
        assert_eq!(s.sent.len(), 1, "an error answers at once");
        assert!(out.starts_with("not running, starting it again (restarts: 2)\n"), "{out}");
        assert!(out.ends_with(&format!("last error: {busy}\n")), "{out}");
        assert!(!out.contains("pair a device"), "{out}");
    }

    #[test]
    fn status_and_stop_say_whether_it_runs_where_and_why_not() {
        let mut s = Server { answers: vec![web(false, false, None)], sent: vec![] };
        assert_eq!(status_with(&mut s.call(), false, view()).unwrap(), "stopped (`devsandbox web start` runs it)\n");
        let out = status_with(&mut s.call(), true, view()).unwrap();
        assert_eq!(data(&out)["enabled"], false);
        let mut s = Server { answers: vec![web(true, true, Some("the web server ended (signal 9)"))], sent: vec![] };
        assert_eq!(
            status_with(&mut s.call(), false, view()).unwrap(),
            "running, pid 4242\n  local    http://127.0.0.1:7690/\n  network  http://192.168.0.237:7690/\nrestarts: 2\nlast error: the web server ended (signal 9)\n"
        );
        let mut off_lan = web(true, true, None);
        off_lan.choices[1].address = None;
        let mut s = Server { answers: vec![off_lan], sent: vec![] };
        assert_eq!(
            status_with(&mut s.call(), false, view()).unwrap(),
            "running, pid 4242\n  local    http://127.0.0.1:7690/\n  network  no network address a phone could reach\n"
        );
        let mut s = Server { answers: vec![web(false, false, None)], sent: vec![] };
        assert_eq!(stop_with(&mut s.call(), false, view()).unwrap(), "stopped the web server (kept stopped when the daemon starts again)\n");
        assert_eq!(s.sent, [("web.stop".to_string(), Value::Null)]);
    }

    const LOGIN: &str = "https://login.tailscale.com/a/1f2e3d";
    const NODE: &str = "https://devsandbox-mac.tail1234.ts.net/";

    fn on_tailnet(running: bool, why: Option<&str>, address: Option<&str>) -> WebStatus {
        let mut s = web(true, running, None);
        s.reaches = vec!["local".into(), "tailscale".into()];
        s.urls.truncate(1);
        s.urls.extend(address.map(String::from));
        s.choices[1].on = false;
        let available = why != Some(crate::serve::web::CERTS_OFF);
        s.choices.push(WebReachChoice { reach: "tailscale".into(), on: true, available, why: why.map(Into::into), address: address.map(Into::into) });
        s
    }

    fn needs_login(running: bool) -> WebStatus {
        on_tailnet(running, Some(&format!("log in at {LOGIN}")), None)
    }

    #[test]
    fn start_on_the_tailnet_waits_for_the_node_and_prints_its_login_link() {
        let connecting = Some(crate::serve::web::CONNECTING);
        let answers = vec![needs_login(false), on_tailnet(true, None, None), on_tailnet(true, connecting, None), needs_login(true)];
        let mut s = Server { answers, sent: vec![] };
        let mut pauses = 0;
        let out = start_with(&mut s.call(), None, &[WebReach::Local, WebReach::Tailscale], false, view(), &mut || pauses += 1).unwrap();
        assert_eq!(pauses, 3, "a stale login while not running, no report, then connecting: all waited past");
        assert_eq!(s.sent[0].1, json!({"reaches": ["local", "tailscale"]}));
        assert_eq!(
            out,
            format!(
                "running, pid 4242\n  local      http://127.0.0.1:7690/\n  tailscale  once its node is ready\n\
                 log in to add this machine's dashboard node to your tailnet: {LOGIN}\n\
                 pair a device: open the address on it, then type the code it shows in the dashboard's Web UI tab or `devsandbox web approve <code>`\n"
            )
        );

        let mut s = Server { answers: vec![on_tailnet(true, connecting, None)], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[], false, view(), &mut || {}).unwrap();
        assert_eq!(s.sent.len(), 1 + (START_WAIT.as_millis() / START_POLL.as_millis()) as usize, "gives up waiting");
        assert!(
            out.contains("connecting to the tailnet\n`devsandbox web status` shows the node's login link if it needs one\npair a device"),
            "{out}"
        );

        let mut s = Server { answers: vec![on_tailnet(true, None, Some(NODE))], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[], false, view(), &mut || {}).unwrap();
        assert_eq!(s.sent.len(), 1, "ready answers at once");
        assert!(out.starts_with(&format!("running, pid 4242\n  local      http://127.0.0.1:7690/\n  tailscale  {NODE}\npair a device")), "{out}");

        let mut s = Server { answers: vec![on_tailnet(true, Some(crate::serve::web::CERTS_OFF), None)], sent: vec![] };
        let out = start_with(&mut s.call(), None, &[], false, view(), &mut || {}).unwrap();
        assert_eq!(s.sent.len(), 1, "certificates off answers at once");
        assert!(out.contains(&format!("\n{}\n", crate::serve::web::CERTS_OFF)) && !out.contains("login link"), "{out}");
    }

    #[test]
    fn status_says_the_nodes_state_and_json_keeps_it_in_the_choice() {
        let mut s = Server { answers: vec![needs_login(true)], sent: vec![] };
        assert_eq!(
            status_with(&mut s.call(), false, view()).unwrap(),
            format!(
                "running, pid 4242\n  local      http://127.0.0.1:7690/\n  tailscale  once its node is ready\n\
                 log in to add this machine's dashboard node to your tailnet: {LOGIN}\n"
            )
        );
        let out = status_with(&mut s.call(), true, view()).unwrap();
        assert_eq!(data(&out)["reaches"], json!(["local", "tailscale"]));
        assert_eq!(data(&out)["choices"][2], json!({"reach": "tailscale", "on": true, "available": true, "why": format!("log in at {LOGIN}"), "address": null}));

        let mut s = Server { answers: vec![on_tailnet(true, Some(crate::serve::web::CONNECTING), None)], sent: vec![] };
        assert_eq!(
            status_with(&mut s.call(), false, view()).unwrap(),
            "running, pid 4242\n  local      http://127.0.0.1:7690/\n  tailscale  once its node is ready\nconnecting to the tailnet\n"
        );
        let mut s = Server { answers: vec![on_tailnet(true, None, Some(NODE))], sent: vec![] };
        assert_eq!(status_with(&mut s.call(), false, view()).unwrap(), format!("running, pid 4242\n  local      http://127.0.0.1:7690/\n  tailscale  {NODE}\n"));

        let mut elsewhere = needs_login(true);
        elsewhere.reaches = vec!["local".into()];
        elsewhere.choices[2].on = false;
        let mut s = Server { answers: vec![elsewhere], sent: vec![] };
        assert!(!status_with(&mut s.call(), false, view()).unwrap().contains("log in"), "another reach runs: no node line");
    }

    fn data(out: &str) -> Value {
        let doc: Value = serde_json::from_str(out).unwrap();
        doc["data"].clone()
    }

    #[test]
    fn devices_lists_id_name_and_ages() {
        let mut d = Daemon::new(vec![device("D-AAAAAAAAAAAA", "iPhone · Safari"), device("D-BBBBBBBBBBBB", "Mac · Firefox")], Response::ok(None, Value::Null));
        let text = devices_with(&mut d.call(), false, view()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0].split_whitespace().collect::<Vec<_>>(), ["ID", "NAME", "HOST", "TERMINALS", "PAIRED", "LAST", "SEEN"], "{text}");
        for want in ["D-AAAAAAAAAAAA", "iPhone · Safari", "off", "3d", "2h"] {
            assert!(lines[1].contains(want), "{want}: {text}");
        }
        assert!(lines[2].contains("Mac · Firefox"), "{text}");

        let out = devices_with(&mut d.call(), true, view()).unwrap();
        assert_eq!(data(&out)["devices"][1], json!({"id": "D-BBBBBBBBBBBB", "name": "Mac · Firefox", "paired": NOW - 3 * 86_400, "last_seen": NOW - 7200, "host_terminals": false}));

        let mut none = Daemon::new(vec![], Response::ok(None, Value::Null));
        assert_eq!(devices_with(&mut none.call(), false, view()).unwrap(), "no paired devices\n");
    }

    #[test]
    fn pending_lists_requests_without_their_code() {
        let mut d = Daemon::new(vec![], Response::ok(None, Value::Null));
        let text = pending_with(&mut d.call(), false, view()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0].split_whitespace().collect::<Vec<_>>(), ["ID", "NAME", "ADDRESS", "AGE"], "{text}");
        for want in ["P-7Q2M9XK4TB0D", "iPhone · Safari", "192.168.1.23", "42s"] {
            assert!(lines[1].contains(want), "{want}: {text}");
        }
        let out = pending_with(&mut d.call(), true, view()).unwrap();
        assert_eq!(data(&out), json!({"requests": [{"id": "P-7Q2M9XK4TB0D", "name": "iPhone · Safari", "address": "192.168.1.23", "age": 42}]}));
        assert_eq!(pending_text(Style::plain(), &[]), "no pairing requests\n");
    }

    #[test]
    fn a_code_is_six_digits_spaced_or_dashed_or_refused_before_the_daemon() {
        for typed in ["482913", "482 913", "482-913", " 48 29 13 "] {
            assert_eq!(pairing_code(typed).as_deref(), Some("482913"), "{typed}");
        }
        let mut d = Daemon::new(vec![], Response::ok(None, Value::Null));
        for typed in ["48291", "4829134", "48291a", "４８２９１３", ""] {
            let err = approve_with(&mut d.call(), typed, false, view()).unwrap_err();
            assert_eq!(err.to_string(), format!("`{typed}` isn't a pairing code: the 6 digits the device shows (`482913`, or `482 913`)"));
        }
        assert!(d.sent.is_empty(), "never sent");
    }

    fn paired() -> Response {
        Response::ok(None, json!({"request": "P-7Q2M9XK4TB0D", "approved": true, "device": device("D-AAAAAAAAAAAA", "iPhone · Safari")}))
    }

    #[test]
    fn approve_sends_the_code_and_names_the_paired_device() {
        let mut d = Daemon::new(vec![], paired());
        assert_eq!(approve_with(&mut d.call(), "482 913", false, view()).unwrap(), "paired iPhone · Safari as D-AAAAAAAAAAAA\n");
        assert_eq!(d.sent, [("webPairing.decide".to_string(), json!({"code": "482913"}))]);

        let mut d = Daemon::new(vec![], paired());
        let out = approve_with(&mut d.call(), "482913", true, view()).unwrap();
        assert_eq!(data(&out)["device"]["id"], "D-AAAAAAAAAAAA");
        assert_eq!(data(&out)["approved"], true);

        let gone = Response::err(None, "not-found", "no pending pairing request with code `482913`");
        let err = approve_with(&mut Daemon::new(vec![], gone).call(), "482913", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "no pairing request shows code 482913 (decided already, expired, or mistyped)");
        let wrong = Response::err(None, "invalid", "the code doesn't match");
        let err = approve_with(&mut Daemon::new(vec![], wrong).call(), "482913", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "the code doesn't match");
    }

    #[test]
    fn deny_takes_a_request_id_or_a_code() {
        let denied = || Response::ok(None, json!({"request": "P-7Q2M9XK4TB0D", "approved": false}));
        let mut d = Daemon::new(vec![], denied());
        assert_eq!(deny_with(&mut d.call(), "P-7Q2M9XK4TB0D", false, view()).unwrap(), "denied P-7Q2M9XK4TB0D\n");
        assert_eq!(d.sent, [("webPairing.decide".to_string(), json!({"id": "P-7Q2M9XK4TB0D", "deny": true}))]);

        let mut d = Daemon::new(vec![], denied());
        let out = deny_with(&mut d.call(), "482-913", true, view()).unwrap();
        assert_eq!(d.sent, [("webPairing.decide".to_string(), json!({"code": "482913", "deny": true}))]);
        assert_eq!(data(&out), json!({"request": "P-7Q2M9XK4TB0D", "approved": false}));

        let mut d = Daemon::new(vec![], denied());
        deny_with(&mut d.call(), "p-7q2m9xk4tb0d", false, view()).unwrap();
        assert_eq!(d.sent, [("webPairing.decide".to_string(), json!({"id": "P-7Q2M9XK4TB0D", "deny": true}))]);

        let gone = Response::err(None, "not-found", "no pending pairing request `P-7Q2M9XK4TB0D`");
        let err = deny_with(&mut Daemon::new(vec![], gone).call(), "P-7Q2M9XK4TB0D", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "no pending pairing request `P-7Q2M9XK4TB0D`");
        let gone = Response::err(None, "not-found", "no pending pairing request with code `482913`");
        let mut d = Daemon::new(vec![], gone);
        let err = deny_with(&mut d.call(), "482 913", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "no pairing request shows code 482913 (decided already, expired, or mistyped)");
        assert_eq!(d.sent, [("webPairing.decide".to_string(), json!({"code": "482913", "deny": true}))]);

        let mut d = Daemon::new(vec![], denied());
        let err = deny_with(&mut d.call(), "iphone", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "`iphone` is neither a pairing request id (`P-…`) nor a pairing code (the 6 digits the device shows)");
        assert!(d.sent.is_empty(), "never sent");
    }

    fn two_iphones() -> Vec<WebDevice> {
        vec![device("D-AAAAAAAAAAAA", "iPhone · Safari"), device("D-BBBBBBBBBBBB", "iPhone · Safari"), device("D-CCCCCCCCCCCC", "Mac · Firefox")]
    }

    #[test]
    fn rename_and_revoke_take_an_id_or_a_unique_name() {
        let renamed = Response::ok(None, serde_json::to_value(device("D-CCCCCCCCCCCC", "laptop")).unwrap());
        let mut d = Daemon::new(two_iphones(), renamed);
        assert_eq!(rename_with(&mut d.call(), "Mac · Firefox", "laptop", false, view()).unwrap(), "renamed D-CCCCCCCCCCCC to laptop\n");
        assert_eq!(d.sent, [("webDevices.rename".to_string(), json!({"id": "D-CCCCCCCCCCCC", "name": "laptop"}))]);
        let renamed = Response::ok(None, serde_json::to_value(device("D-CCCCCCCCCCCC", "laptop")).unwrap());
        let out = rename_with(&mut Daemon::new(two_iphones(), renamed).call(), "D-CCCCCCCCCCCC", "laptop", true, view()).unwrap();
        assert_eq!(data(&out)["name"], "laptop");

        let mut d = Daemon::new(two_iphones(), Response::ok(None, json!({"ok": true})));
        assert_eq!(revoke_with(&mut d.call(), "D-BBBBBBBBBBBB", false, view()).unwrap(), "revoked D-BBBBBBBBBBBB (iPhone · Safari)\n");
        assert_eq!(d.sent, [("webDevices.revoke".to_string(), json!({"id": "D-BBBBBBBBBBBB"}))]);
        let out = revoke_with(&mut Daemon::new(two_iphones(), Response::ok(None, json!({"ok": true}))).call(), "Mac · Firefox", true, view()).unwrap();
        assert_eq!(data(&out), json!({"ok": true}));
    }

    #[test]
    fn setting_host_terminals_names_the_device_by_id_and_says_what_it_gives() {
        for (on, says) in [
            (true, "on: it can open a shell on this host as you, inside the OS's sandbox, in every instance with `isolation = \"none\"`"),
            (false, "off: what it had open is hung up, its sessions keep running here"),
        ] {
            let answer = WebDevice { host_terminals: on, ..device("D-CCCCCCCCCCCC", "Mac · Firefox") };
            let mut d = Daemon::new(two_iphones(), Response::ok(None, serde_json::to_value(answer).unwrap()));
            let out = set_with(&mut d.call(), "Mac · Firefox", on, false, view()).unwrap();
            assert_eq!(out, format!("D-CCCCCCCCCCCC (Mac · Firefox): host terminals {says}\n"));
            assert_eq!(d.sent, [("webDevices.set".to_string(), json!({"id": "D-CCCCCCCCCCCC", "host_terminals": on}))]);
        }
    }

    #[test]
    fn an_ambiguous_or_unknown_device_is_refused_before_the_daemon() {
        let mut d = Daemon::new(two_iphones(), Response::ok(None, json!({"ok": true})));
        let err = revoke_with(&mut d.call(), "iPhone · Safari", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "2 web devices are named `iPhone · Safari` (D-AAAAAAAAAAAA, D-BBBBBBBBBBBB): give its id");
        let err = rename_with(&mut d.call(), "iphone", "x", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "no web device `iphone` (an id or a name, as `devsandbox web devices` lists them)");
        assert!(d.sent.is_empty(), "never sent");
    }
}
