//! `endpoint.open {instance, name, machine, start}` (docs/reference/api.md,
//! *Endpoints*; docs/architecture/daemon/client-server.md, *Endpoint
//! streams*): the instance and endpoint a local client asks for ([`target`],
//! which a fleet `ENDPOINT` stream's request resolves through too), or the
//! fleet request a `machine` makes of it ([`Open::Remote`]), the API error
//! of each refusal, the wake of a stopped instance ([`open_waking`]),
//! and the splice its connection becomes once answered.
//!
//! A woken instance's bridge gets [`BRIDGE_WAIT`] from the end of its start
//! (or from the open, for a container already running): the start installs
//! the helper, but the daemon's bridge to it is spawned by a later reconcile,
//! its handshake alone may take `devsbd::bridge`'s 10 s, and a failed one is
//! retried [`RETRY`] apart, never in a hot loop. A container already running
//! is only waited for, never started twice (a second `postStartCommand`).

use std::io;
use std::net::Shutdown;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::api::{self, ApiError};
use super::endpoint::Stream;
use super::helper::EndpointError;
use crate::devsbd::endpoint::Request;
use crate::devsbd::mux::Conn;
use crate::endpoints::{Caller, Endpoint, Via};
use crate::runtime::ContainerRef;
use crate::state::State;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    instance: String,
    name: String,
    machine: Option<String>,
    #[serde(default = "yes")]
    start: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub instance: String,
    pub container: ContainerRef,
    pub endpoint: Endpoint,
    pub workspace: String,
    pub user: Option<String>,
    pub env: Vec<(String, String)>,
    pub root: Option<PathBuf>,
    pub start: bool,
}

impl Target {
    pub fn request(&self, caller: Caller) -> Request {
        match &self.endpoint.via {
            Via::Socket(socket) => Request::Socket(socket.clone()),
            Via::Command(command) => Request::Command {
                command: command.clone(),
                cwd: self.workspace.clone(),
                user: self.user.clone(),
                env: self.env.clone(),
                caller: caller.word().to_string(),
            },
        }
    }
}

pub fn describe(params: &Value) -> String {
    let field = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("?").escape_debug().to_string();
    let on = params.get("machine").and_then(Value::as_str).map(|m| format!(" on {}", m.escape_debug())).unwrap_or_default();
    format!("{} of {}{on}", field("name"), field("instance"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Open {
    Local(Target),
    Remote { machine: String, request: crate::serve::fleet::endpoint::Request },
}

pub fn resolve(params: Value, state: impl FnOnce() -> Result<State, ApiError>, host_agent: bool) -> Result<Open, ApiError> {
    let p: Params = api::parse(params)?;
    let Some(machine) = p.machine else {
        return target(&state()?, &p.instance, &p.name, p.start, host_agent, |_| true).map(Open::Local);
    };
    check_names(&p.instance, &p.name)?;
    crate::serve::machines::check_name(&machine).map_err(|e| ApiError::invalid(format!("`machine`: {e:#}")))?;
    let request = crate::serve::fleet::endpoint::Request { instance: p.instance, name: p.name, start: p.start };
    Ok(Open::Remote { machine, request })
}

fn check_names(instance: &str, name: &str) -> Result<(), ApiError> {
    if instance.is_empty() {
        return Err(ApiError::invalid("`instance` is empty"));
    }
    if name.is_empty() {
        return Err(ApiError::invalid("`name` is empty"));
    }
    Ok(())
}

pub fn target(state: &State, instance: &str, name: &str, start: bool, host_agent: bool, admits: impl Fn(&str) -> bool) -> Result<Target, ApiError> {
    check_names(instance, name)?;
    let found = state.instances.get_key_value(instance).or_else(|| state.instances.iter().find(|(_, i)| i.instance_id == instance));
    let Some((key, recorded)) = found.filter(|(key, _)| admits(key)) else {
        return Err(ApiError::not_found(format!("no instance `{instance}`")));
    };
    let container =
        recorded.contained(key, "it has no endpoints").map_err(|e| ApiError::unsupported(e.to_string()))?;
    let endpoint = crate::endpoints::find(&recorded.endpoints, key, name).map_err(ApiError::no_endpoint)?;
    let exec = crate::commands::exec::exec_context(recorded, host_agent);
    Ok(Target {
        instance: key.clone(),
        container,
        endpoint: endpoint.clone(),
        workspace: exec.cwd.to_string(),
        user: exec.user.map(str::to_string),
        env: exec.env,
        root: recorded.config_dir.clone(),
        start,
    })
}

pub fn refusal(target: &Target, e: &EndpointError) -> ApiError {
    match e {
        EndpointError::NoBridge(_) => ApiError::not_running(format!("`{}` isn't running: {e}", target.instance)),
        EndpointError::Unsupported(..) => ApiError::unsupported(e.to_string()),
        EndpointError::Refused(_) | EndpointError::Io(_) => {
            ApiError::failed(format!("endpoint `{}` of `{}`: {e}", target.endpoint.name, target.instance))
        }
    }
}

pub const BRIDGE_WAIT: Duration = Duration::from_secs(60);

pub const RETRY: Duration = Duration::from_millis(500);

#[derive(Debug, PartialEq, Eq)]
pub enum Woke {
    Started,
    Running,
    Gone,
}

pub trait Wake {
    type Opened;
    fn open(&mut self) -> Result<Self::Opened, EndpointError>;
    fn ensure_started(&mut self) -> Result<Woke, String>;
    fn wait_bridge(&mut self, left: Duration) -> Result<(), String>;
    fn gone(&mut self) -> bool;
}

pub fn needs_start(running: Option<bool>) -> bool {
    running != Some(true)
}

pub fn open_waking<W: Wake>(target: &Target, wake: &mut W, bound: Duration, retry: Duration) -> Result<Option<W::Opened>, ApiError> {
    match wake.open() {
        Ok(opened) => return Ok(Some(opened)),
        Err(EndpointError::NoBridge(_)) if target.start => {}
        Err(e) => return Err(refusal(target, &e)),
    }
    match wake.ensure_started() {
        Ok(Woke::Started | Woke::Running) => {}
        Ok(Woke::Gone) => return Ok(None),
        Err(why) => return Err(ApiError::failed(format!("cannot start `{}`: {why}", target.instance))),
    }
    let deadline = Instant::now() + bound;
    loop {
        let why = match wake.wait_bridge(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => match wake.open() {
                Ok(opened) => return Ok(Some(opened)),
                Err(e @ EndpointError::NoBridge(_)) => e.to_string(),
                Err(e) => return Err(refusal(target, &e)),
            },
            Err(why) => why,
        };
        if wake.gone() {
            return Ok(None);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let secs = bound.as_secs_f64();
            return Err(ApiError::not_running(format!("`{}`'s helper didn't come up within {secs}s: {why}", target.instance)));
        }
        std::thread::sleep(retry.min(left));
    }
}

pub fn splice(client: Stream, endpoint: Conn) {
    let (Ok(client2), Ok(endpoint2)) = (client.try_clone(), endpoint.try_clone()) else { return };
    let back = std::thread::Builder::new().name("serve-endpoint-down".into()).spawn(move || {
        match io::copy(&mut &endpoint2, &mut &client2) {
            Ok(_) => {
                let _ = client2.shutdown(Shutdown::Write);
            }
            Err(_) => cut(&client2, &endpoint2),
        }
    });
    let Ok(back) = back else {
        cut(&client, &endpoint);
        return;
    };
    match io::copy(&mut &client, &mut &endpoint) {
        Ok(_) => {
            let _ = endpoint.shutdown(Shutdown::Write);
        }
        Err(_) => cut(&client, &endpoint),
    }
    let _ = back.join();
}

fn cut(client: &Stream, endpoint: &Conn) {
    let _ = client.shutdown(Shutdown::Both);
    let _ = endpoint.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::{CallerLine, Via};
    use serde_json::json;
    use std::io::{Read, Write};

    fn state() -> State {
        toml::from_str(
            "[instance.web]\nsandbox = \"web\"\ncontainer = \"devsandbox-web\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\ninstance_id = \"id-web\"\nconfig_dir = \"/cfg\"\n\
             [[instance.web.endpoints]]\nname = \"other\"\nsocket = \"/run/other.sock\"\n\
             [[instance.web.endpoints]]\nname = \"zidane\"\nsocket = \"/run/zidane.sock\"\n\
             [[instance.web.endpoints]]\nname = \"agent\"\ncommand = [\"/bin/agent\", \"--stdio\"]\n\
             [instance.bare]\nsandbox = \"web\"\ncontainer = \"devsandbox-bare\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\n\
             [instance.vs]\nsandbox = \"web\"\ncontainer = \"devsandbox-vs\"\nfolder = \"/w\"\nworkspace = \"/workspaces/vs\"\n\
             created_unix = 1\nremote_user = \"vscode\"\nhome = \"/home/vscode\"\nssh_auth_sock = \"/run/agent.sock\"\n\
             [instance.vs.remote_env]\nEDITOR = \"vi\"\n\
             [[instance.vs.endpoints]]\nname = \"agent\"\ncommand = [\"/bin/agent\", \"--stdio\"]\n",
        )
        .unwrap()
    }

    fn local(params: Value, host_agent: bool) -> Result<Target, ApiError> {
        match resolve(params, || Ok(state()), host_agent)? {
            Open::Local(target) => Ok(target),
            remote => panic!("{remote:?}"),
        }
    }

    fn code(params: Value) -> &'static str {
        local(params, false).unwrap_err().code
    }

    #[test]
    fn an_instance_by_name_or_id_resolves_to_its_container_and_socket() {
        let want = Target {
            instance: "web".into(),
            container: ContainerRef::new(crate::runtime::default_runtime(), "devsandbox-web"),
            endpoint: Endpoint { name: "zidane".into(), via: Via::Socket("/run/zidane.sock".into()), caller: CallerLine::Line },
            workspace: "/w".into(),
            user: None,
            env: Vec::new(),
            root: Some("/cfg".into()),
            start: true,
        };
        assert_eq!(local(json!({"instance": "web", "name": "zidane"}), false).unwrap(), want);
        assert_eq!(local(json!({"instance": "id-web", "name": "zidane"}), false).unwrap(), want);
        let quiet = local(json!({"instance": "web", "name": "zidane", "start": false}), false).unwrap();
        assert!(!quiet.start);
        assert_eq!(want.request(Caller::User), Request::Socket("/run/zidane.sock".into()));
    }

    #[test]
    fn a_command_endpoint_runs_in_the_workspace_as_the_remote_user() {
        let agent = local(json!({"instance": "web", "name": "agent"}), false).unwrap();
        let want = Request::Command {
            command: vec!["/bin/agent".into(), "--stdio".into()],
            cwd: "/w".into(),
            user: None,
            env: Vec::new(),
            caller: "user".into(),
        };
        assert_eq!(agent.request(Caller::User), want);
        let vs = local(json!({"instance": "vs", "name": "agent"}), false).unwrap();
        let Request::Command { command, caller, .. } = want else { unreachable!() };
        let env: Vec<(String, String)> = [("EDITOR", "vi"), ("HOME", "/home/vscode"), ("SSH_AUTH_SOCK", "/run/agent.sock")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .to_vec();
        let want = Request::Command { command, cwd: "/workspaces/vs".into(), user: Some("vscode".into()), env, caller };
        assert_eq!(vs.request(Caller::User), want, "devsandbox exec's env, its agent socket included");
        let recorded = state();
        let exec = crate::commands::exec::exec_context(&recorded.instances["vs"], true);
        assert_eq!(local(json!({"instance": "vs", "name": "agent"}), true).unwrap().env, exec.env);
    }

    #[test]
    fn the_npm_typings_match_the_params() {
        use crate::serve::dts::{assert_matches, prop_type};
        let params = json!({"instance": "web", "name": "zidane", "start": false});
        assert_matches("EndpointOpenParams", &params);
        assert!(local(params, false).is_ok());
        let remote = json!({"instance": "web", "name": "zidane", "machine": "box", "start": false});
        assert_matches("EndpointOpenParams", &remote);
        assert!(matches!(resolve(remote, || Ok(state()), false), Ok(Open::Remote { .. })));
        let ty = prop_type("ApiMethods", "endpoint.open").expect("ApiMethods lacks `endpoint.open`");
        assert!(ty.contains("EndpointOpenParams") && ty.contains("OkResult"), "{ty}");
    }

    #[test]
    fn refusals_have_their_codes() {
        assert_eq!(code(json!({"instance": "nope", "name": "zidane"})), "not-found");
        assert_eq!(code(json!({"instance": "web"})), "invalid");
        assert_eq!(code(json!({"instance": "", "name": "zidane"})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": ""})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": "zidane", "extra": 1})), "invalid");

        let missing = local(json!({"instance": "web", "name": "nope"}), false).unwrap_err();
        assert_eq!(missing.code, "no-endpoint");
        assert!(missing.message.contains("it declares `other`, `zidane`, `agent`"), "{}", missing.message);
        let none = local(json!({"instance": "bare", "name": "zidane"}), false).unwrap_err();
        assert_eq!((none.code, none.message.contains("it declares none")), ("no-endpoint", true), "{}", none.message);
    }

    #[test]
    fn a_machine_makes_a_fleet_request_without_reading_this_hosts_state() {
        let unread = || -> Result<State, ApiError> { panic!("read this host's state") };
        let remote = |params: Value| resolve(params, unread, false);
        let want = |start: bool| Open::Remote {
            machine: "box".into(),
            request: crate::serve::fleet::endpoint::Request { instance: "id-far".into(), name: "zidane".into(), start },
        };
        assert_eq!(remote(json!({"instance": "id-far", "name": "zidane", "machine": "box"})).unwrap(), want(true));
        assert_eq!(remote(json!({"instance": "id-far", "name": "zidane", "machine": "box", "start": false})).unwrap(), want(false));
        let code = |params: Value| remote(params).unwrap_err().code;
        assert_eq!(code(json!({"instance": "web", "name": "zidane", "machine": "a/b"})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": "zidane", "machine": ""})), "invalid");
        assert_eq!(code(json!({"instance": "", "name": "zidane", "machine": "box"})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": "", "machine": "box"})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": "zidane", "machine": 3})), "invalid");
        let e = remote(json!({"instance": "web", "name": "zidane", "machine": ".."})).unwrap_err();
        assert!(e.message.starts_with("`machine`: "), "{}", e.message);
    }

    #[test]
    fn helper_failures_map_to_codes() {
        let target = local(json!({"instance": "web", "name": "zidane"}), false).unwrap();
        let of = |e: EndpointError| refusal(&target, &e).code;
        assert_eq!(of(EndpointError::NoBridge("devsandbox-web".into())), "not-running");
        assert_eq!(of(EndpointError::Unsupported("devsandbox-web".into(), "endpoints")), "unsupported");
        assert_eq!(of(EndpointError::Refused("no such socket".into())), "failed");
        assert_eq!(of(EndpointError::Io(io::Error::other("x"))), "failed");
        let why = refusal(&target, &EndpointError::Refused("no such socket (/run/zidane.sock)".into())).message;
        assert_eq!(why, "endpoint `zidane` of `web`: no such socket (/run/zidane.sock)");
    }

    struct Script {
        opens: Vec<Result<&'static str, &'static str>>,
        started: Result<Woke, String>,
        bridge: Result<(), String>,
        gone: bool,
        calls: Vec<&'static str>,
    }

    fn script(opens: Vec<Result<&'static str, &'static str>>) -> Script {
        Script { opens, started: Ok(Woke::Started), bridge: Ok(()), gone: false, calls: Vec::new() }
    }

    impl Wake for Script {
        type Opened = &'static str;
        fn open(&mut self) -> Result<&'static str, EndpointError> {
            self.calls.push("open");
            let next = if self.opens.len() > 1 { self.opens.remove(0) } else { self.opens[0] };
            next.map_err(|e| match e {
                "no-bridge" => EndpointError::NoBridge("devsandbox-web".into()),
                "unsupported" => EndpointError::Unsupported("devsandbox-web".into(), "endpoints"),
                why => EndpointError::Refused(why.into()),
            })
        }
        fn ensure_started(&mut self) -> Result<Woke, String> {
            self.calls.push("start");
            std::mem::replace(&mut self.started, Ok(Woke::Started))
        }
        fn wait_bridge(&mut self, _: Duration) -> Result<(), String> {
            self.calls.push("wait");
            self.bridge.clone()
        }
        fn gone(&mut self) -> bool {
            self.gone
        }
    }

    fn target(start: bool) -> Target {
        let mut t = local(json!({"instance": "web", "name": "zidane"}), false).unwrap();
        t.start = start;
        t
    }

    const SHORT: Duration = Duration::from_millis(50);

    fn wake(start: bool, s: &mut Script) -> Result<Option<&'static str>, ApiError> {
        open_waking(&target(start), s, SHORT, Duration::from_millis(5))
    }

    #[test]
    fn only_a_stopped_container_is_started() {
        assert!(needs_start(Some(false)));
        assert!(needs_start(None), "no container: `start` says why");
        assert!(!needs_start(Some(true)));
    }

    #[test]
    fn a_live_bridge_opens_without_a_wake() {
        let mut s = script(vec![Ok("conn")]);
        assert_eq!(wake(true, &mut s).unwrap(), Some("conn"));
        assert_eq!(s.calls, ["open"]);
    }

    #[test]
    fn no_start_answers_not_running_untouched() {
        let mut s = script(vec![Err("no-bridge")]);
        assert_eq!(wake(false, &mut s).unwrap_err().code, "not-running");
        assert_eq!(s.calls, ["open"]);
    }

    #[test]
    fn other_refusals_never_wake() {
        let mut s = script(vec![Err("unsupported")]);
        assert_eq!(wake(true, &mut s).unwrap_err().code, "unsupported");
        let mut s = script(vec![Err("no such socket")]);
        assert_eq!(wake(true, &mut s).unwrap_err().code, "failed");
        assert_eq!(s.calls, ["open"]);
    }

    #[test]
    fn a_stopped_instance_is_started_then_opened_once_its_bridge_is_up() {
        let mut s = script(vec![Err("no-bridge"), Err("no-bridge"), Ok("conn")]);
        assert_eq!(wake(true, &mut s).unwrap(), Some("conn"));
        assert_eq!(s.calls, ["open", "start", "wait", "open", "wait", "open"], "a ready bridge whose link raced is waited again");
    }

    #[test]
    fn a_bridge_without_the_endpoint_cap_is_unsupported() {
        let mut s = script(vec![Err("no-bridge"), Err("unsupported")]);
        assert_eq!(wake(true, &mut s).unwrap_err().code, "unsupported");
    }

    #[test]
    fn a_failed_start_is_failed_with_its_message() {
        let mut s = script(vec![Err("no-bridge")]);
        s.started = Err("`web` has no container".into());
        let e = wake(true, &mut s).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("failed", "cannot start `web`: `web` has no container"));
        assert_eq!(s.calls, ["open", "start"]);
    }

    #[test]
    fn a_bridge_that_never_comes_is_not_running_past_the_bound() {
        let mut s = script(vec![Err("no-bridge")]);
        s.started = Ok(Woke::Running);
        s.bridge = Err("the helper handshake didn't finish".into());
        let at = Instant::now();
        let e = wake(true, &mut s).unwrap_err();
        assert!(at.elapsed() >= SHORT);
        assert_eq!(e.code, "not-running");
        assert!(e.message.contains("helper didn't come up within 0.05s: the helper handshake didn't finish"), "{}", e.message);
        assert!(s.calls.iter().filter(|c| **c == "wait").count() > 1, "retried: {:?}", s.calls);
        assert_eq!(s.calls.iter().filter(|c| **c == "open").count(), 1, "never opened past a failed wait");
    }

    #[test]
    fn a_client_gone_drops_the_open() {
        let mut s = script(vec![Err("no-bridge")]);
        s.started = Ok(Woke::Gone);
        assert_eq!(wake(true, &mut s).unwrap(), None);
        assert_eq!(s.calls, ["open", "start"]);
        let mut s = script(vec![Err("no-bridge")]);
        s.bridge = Err("pending".into());
        s.gone = true;
        assert_eq!(wake(true, &mut s).unwrap(), None);
        assert_eq!(s.calls, ["open", "start", "wait"]);
    }

    #[test]
    fn describe_names_whatever_was_sent() {
        assert_eq!(describe(&json!({"instance": "web", "name": "zidane"})), "zidane of web");
        assert_eq!(describe(&json!({"instance": 3})), "? of ?");
        assert_eq!(describe(&json!({"instance": "a\nb", "name": "z"})), "z of a\\nb");
        assert_eq!(describe(&json!({"instance": "web", "name": "z", "machine": "box"})), "z of web on box");
    }

    #[test]
    fn a_splice_passes_bytes_and_half_closes_both_ways() {
        let (client, client_far) = Stream::pair().unwrap();
        let (endpoint, endpoint_far) = Stream::pair().unwrap();
        let splice = std::thread::spawn(move || splice(client_far, endpoint.into()));
        (&client).write_all(b"up").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&endpoint_far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"up");
        (&endpoint_far).write_all(b"down").unwrap();
        drop(endpoint_far);
        let mut got = Vec::new();
        (&client).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"down");
        splice.join().unwrap();
    }

    #[test]
    fn a_gone_side_ends_the_other_direction_too() {
        let (client, client_far) = Stream::pair().unwrap();
        let (endpoint, endpoint_far) = Stream::pair().unwrap();
        let splice = std::thread::spawn(move || splice(client_far, endpoint.into()));
        drop(endpoint_far);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (&client).write_all(b"x").is_ok() {
            assert!(std::time::Instant::now() < deadline, "writes never failed");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        splice.join().unwrap();
    }
}
