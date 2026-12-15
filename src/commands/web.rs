//! `devsandbox web devices|rename|revoke|pending|approve|deny`
//! (docs/reference/web-cli.md): the web dashboard's paired devices and the
//! pairing requests waiting for their code, through the daemon's
//! `webDevices.*` and `webPairing.*` methods. Approving takes the 6 digits
//! the device shows, never a yes/no (docs/architecture/web/devices.md).
//! `rename` and `revoke` take a device id or a unique device name.

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Envelope;
use crate::render::Cell;
use crate::serve::api::{PairingDecided, PairingRequest, WebDevice};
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
    client::connect(&endpoint::socket_dir()?, "cli").context("web devices and pairing need devsandbox serve")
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
    let cells: Vec<[Cell; 4]> =
        list.iter().map(|d| [d.id.as_str().into(), Cell::new(d.name.as_str(), Role::Name), age(d.paired), age(d.last_seen)]).collect();
    crate::render::table(view.style, &["ID", "NAME", "PAIRED", "LAST SEEN"], &cells)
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
        WebDevice { id: id.into(), name: name.into(), paired: NOW - 3 * 86_400, last_seen: NOW - 2 * 3600 }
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

    fn data(out: &str) -> Value {
        let doc: Value = serde_json::from_str(out).unwrap();
        doc["data"].clone()
    }

    #[test]
    fn devices_lists_id_name_and_ages() {
        let mut d = Daemon::new(vec![device("D-AAAAAAAAAAAA", "iPhone · Safari"), device("D-BBBBBBBBBBBB", "Mac · Firefox")], Response::ok(None, Value::Null));
        let text = devices_with(&mut d.call(), false, view()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0].split_whitespace().collect::<Vec<_>>(), ["ID", "NAME", "PAIRED", "LAST", "SEEN"], "{text}");
        for want in ["D-AAAAAAAAAAAA", "iPhone · Safari", "3d", "2h"] {
            assert!(lines[1].contains(want), "{want}: {text}");
        }
        assert!(lines[2].contains("Mac · Firefox"), "{text}");

        let out = devices_with(&mut d.call(), true, view()).unwrap();
        assert_eq!(data(&out)["devices"][1], json!({"id": "D-BBBBBBBBBBBB", "name": "Mac · Firefox", "paired": NOW - 3 * 86_400, "last_seen": NOW - 7200}));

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
    fn an_ambiguous_or_unknown_device_is_refused_before_the_daemon() {
        let mut d = Daemon::new(two_iphones(), Response::ok(None, json!({"ok": true})));
        let err = revoke_with(&mut d.call(), "iPhone · Safari", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "2 web devices are named `iPhone · Safari` (D-AAAAAAAAAAAA, D-BBBBBBBBBBBB): give its id");
        let err = rename_with(&mut d.call(), "iphone", "x", false, view()).unwrap_err();
        assert_eq!(err.to_string(), "no web device `iphone` (an id or a name, as `devsandbox web devices` lists them)");
        assert!(d.sent.is_empty(), "never sent");
    }
}
