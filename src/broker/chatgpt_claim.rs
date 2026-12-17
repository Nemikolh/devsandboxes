//! Test-only: the built-in `chatgpt` claim held to the calls Codex makes
//! (`tests/fixtures/agents/codex-calls.json`: those a session, a login and
//! a logout make, and the ones only a user action, a non-default feature
//! or another plan does, read from Codex's source), each decided by
//! [`policy::decide`] as a call carrying the phantom. Every `scope` call is
//! injected, every `other` one refused under `other: deny`, every `never`
//! one refused as `never`, every `auth` one refused as an auth host naming
//! the claim's `browserRefused.hint`, every `brokered` one decided as the
//! brokered login's call for its endpoint, its body (when the fixture
//! gives one) passing the broker's check; a call the start or a turn needs
//! must be a `scope` one, every scoped route is some `scope` call's, and no
//! scoped route may be shadowed by another scope's. An `upgrade` call (the
//! WebSocket handshake) is read only by an upgradable head read, its route
//! is one the claim's `websocket` lists, and it is decided as its route's
//! call; every `websocket` route is some `upgrade` call's.

use serde::Deserialize;
use serde_json::Value;

use super::HttpError;
use super::head::{parse_head, read_upgradable_head};
use super::policy::tests::{caller, claims, instance};
use super::policy::{self, Action, Call, Sources};
use super::route::{self, Scoped};
use crate::config::Access;
use crate::credentials::builtin;
use crate::credentials::claim::{self, Claim, Route};
use crate::credentials::home::{Entry, Home, Version};
use crate::devsbd::proto::ProxyHeader;
use crate::state::{Instance, State};

const PHANTOM: &str = "dsbx_chatgpt_phantom";

const DEVICE_LOGIN: &str = "log in with `codex login --device-auth`";

#[derive(Deserialize)]
struct Calls {
    session: Vec<Captured>,
    in_the_source: Vec<Captured>,
    elsewhere: Vec<String>,
}

#[derive(Deserialize)]
struct Captured {
    host: String,
    call: String,
    #[serde(default)]
    needed: bool,
    #[serde(default)]
    upgrade: bool,
    #[serde(default, rename = "contentType")]
    content_type: Option<String>,
    #[serde(default)]
    body: Option<String>,
    want: String,
}

fn calls() -> Calls {
    serde_json::from_str(include_str!("../../tests/fixtures/agents/codex-calls.json")).unwrap()
}

fn chatgpt() -> Claim {
    builtin::by_kind("chatgpt").unwrap().clone()
}

struct Src(Home);

impl Sources for Src {
    fn home(&self) -> anyhow::Result<Home> {
        Ok(self.0.clone())
    }
    fn access(&self, _: &Instance, _: &str) -> anyhow::Result<Option<Access>> {
        Ok(None)
    }
}

fn setup() -> (State, Src) {
    let claim = chatgpt();
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(std::slice::from_ref(&claim), &[PHANTOM])));
    let mut entry = Entry::new("chatgpt", Some(vec!["work".into()]));
    entry.approve(Version::of(&claim));
    (state, Src(Home::from([("chatgpt".to_string(), entry)])))
}

fn decide_raw(state: &State, src: &Src, host: &str, raw: &str) -> policy::Outcome {
    let head = parse_head(raw.as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.to_string(), port: 443 };
    policy::decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, state, src)
}

fn decide(state: &State, src: &Src, c: &Captured) -> policy::Outcome {
    let (method, target) = c.call.split_once(' ').unwrap();
    let raw = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {PHANTOM}\r\nchatgpt-account-id: acct-1\r\n\r\n", c.host);
    decide_raw(state, src, &c.host, &raw)
}

fn body(o: &policy::Outcome) -> Value {
    let Action::Refuse(r) = &o.action else { panic!("{:?}", o.action) };
    serde_json::from_slice(&r.body(o.context.shape.as_ref()).1).unwrap()
}

#[test]
fn every_codex_call_is_decided_as_the_claim_means() {
    let claim = chatgpt();
    let (state, src) = setup();
    let calls = calls();
    let mut wrong = Vec::new();
    for c in calls.session.iter().chain(&calls.in_the_source) {
        if c.upgrade {
            let (method, target) = c.call.split_once(' ').unwrap();
            let raw = format!(
                "{method} {target} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {PHANTOM}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n",
                c.host
            );
            assert_eq!(parse_head(raw.as_bytes()).err(), Some(HttpError::Upgrade), "`{}`: only an upgradable read takes it", c.call);
            let head = read_upgradable_head(&mut raw.as_bytes()).unwrap().unwrap();
            assert!(head.websocket, "`{}`", c.call);
            assert!(route::upgrades(&claim.pinned, method, target), "`{}` isn't a `websocket` route of the claim", c.call);
            let header = ProxyHeader::Intercept { host: c.host.clone(), port: 443 };
            let call = Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false };
            let o = policy::decide(&call, &state, &src);
            if c.want != "scope" || !matches!(o.action, Action::Inject(_)) {
                wrong.push(format!("`{} {}`'s handshake wants {}, got {:?}", c.host, c.call, c.want, o.action));
            }
        }
        let o = decide(&state, &src, c);
        if c.needed && c.want != "scope" {
            wrong.push(format!("`{} {}` is needed to start or run a turn, so it must be scoped", c.host, c.call));
        }
        let ok = match (c.want.as_str(), &o.action) {
            ("scope", Action::Inject(_)) => true,
            ("other", Action::Refuse(r)) => r.reason.contains("the claim denies every route it doesn't name"),
            ("never", Action::Refuse(r)) => r.reason.contains("is a `never` route"),
            ("brokered", Action::Exchange(x)) => {
                let checked = match (&c.content_type, &c.body) {
                    (Some(ct), Some(body)) => super::exchange::token_encoding(Some(ct.as_bytes()), &x.brokered)
                        .is_some_and(|e| super::exchange::check(body.as_bytes(), e, &x.brokered, &x.client_id, "chatgpt").is_ok()),
                    _ => true,
                };
                checked
                    && o.context.scope.as_deref() == Some("login")
                    && format!("https://{}{}", c.host, c.call.split_once(' ').unwrap().1) == x.brokered.url(x.endpoint)
            }
            ("auth", Action::Refuse(r)) => {
                r.status == 400
                    && o.context.shape == Some(claim::Refusal::Oauth {})
                    && r.reason.contains("is an auth host")
                    && r.todo.as_deref() == Some(DEVICE_LOGIN)
            }
            _ => false,
        };
        if !ok {
            wrong.push(format!("`{} {}` wants {}, got {:?}", c.host, c.call, c.want, o.action));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    let p = &claim.pinned;
    for r in &p.websocket {
        let named = calls.session.iter().chain(&calls.in_the_source).any(|c| c.upgrade && c.call == r.to_string());
        assert!(named, "`{r}` is a `websocket` route, but no handshake the client makes is to it");
    }
    assert!(!p.websocket.is_empty());
    let exercised: Vec<Route> = calls
        .session
        .iter()
        .chain(&calls.in_the_source)
        .filter(|c| c.want == "scope")
        .filter_map(|c| {
            let (m, path) = c.call.split_once(' ').unwrap();
            route::scope_of(p, m, path).unwrap().route
        })
        .collect();
    for r in p.scopes.values().flat_map(|s| &s.routes) {
        assert!(exercised.contains(r), "`{r}` is scoped, but no call the client makes needs it");
    }
    for r in &p.never {
        let named = calls.in_the_source.iter().any(|c| c.want == "never" && c.call == r.to_string());
        assert!(named, "`{r}` is `never`, but no call the client makes is it");
    }

    for host in &calls.elsewhere {
        assert!(claim.pinned.upstreams.iter().all(|u| u.host != *host), "`{host}` isn't the claim's: it goes out as any egress");
    }
}

#[test]
fn a_refusal_on_the_model_host_is_the_error_message_codex_prints() {
    let (state, src) = setup();
    let raw = format!("POST /backend-api/codex/analytics-events/events HTTP/1.1\r\nHost: chatgpt.com\r\nAuthorization: Bearer {PHANTOM}\r\n\r\n");
    let doc = body(&decide_raw(&state, &src, "chatgpt.com", &raw));
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("devsandbox: ") && message.contains("denies every route it doesn't name"), "{doc}");
    assert_eq!(doc["devsandbox"]["verdict"], "refused");
}

#[test]
fn a_browser_code_exchange_from_the_sandbox_is_refused_by_its_callback() {
    let (state, src) = setup();
    let form = "grant_type=authorization_code&code=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&client_id=app_EMoamEEZ73f0CkXaXp7hrann&code_verifier=v";
    let raw = format!(
        "POST /oauth/token HTTP/1.1\r\nHost: auth.openai.com\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
        form.len()
    );
    let o = decide_raw(&state, &src, "auth.openai.com", &raw);
    let Action::Exchange(x) = &o.action else { panic!("{:?}", o.action) };
    let r = super::exchange::check(form.as_bytes(), x.brokered.body, &x.brokered, &x.client_id, "chatgpt").unwrap_err();
    assert_eq!(r.status, 400);
    assert!(r.reason.contains("isn't the `chatgpt` claim's device callback"), "Codex prints `error_description`: {}", r.reason);
}

#[test]
fn a_policy_refusal_on_a_device_endpoint_is_a_400_never_codexs_pending_403() {
    let (state, _) = setup();
    let mut entry = Entry::new("chatgpt", Some(vec!["personal".into()]));
    entry.approve(Version::of(&chatgpt()));
    let ungranted = Src(Home::from([("chatgpt".to_string(), entry)]));
    let post = |path: &str| {
        let raw = format!("POST {path} HTTP/1.1\r\nHost: auth.openai.com\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n");
        decide_raw(&state, &ungranted, "auth.openai.com", &raw)
    };
    for path in ["/api/accounts/deviceauth/token", "/api/accounts/deviceauth/usercode"] {
        let o = post(path);
        let Action::Refuse(r) = &o.action else { panic!("{path}: {:?}", o.action) };
        assert_eq!(r.status, 400, "{path}: Codex polls on a 403 or 404 until its 15 minutes run out");
        assert!(r.reason.contains("isn't granted to profile `work`"), "{path}: {}", r.reason);
        assert_eq!(body(&o)["error"], "unauthorized_client", "{path}");
    }
    let Action::Refuse(r) = &post("/oauth/token").action else { panic!() };
    assert_eq!(r.status, 403, "the token endpoint's refusals are as they were");
}

#[test]
fn only_a_bare_post_to_a_device_endpoint_is_brokered() {
    let (state, src) = setup();
    for raw in [
        "GET /api/accounts/deviceauth/usercode HTTP/1.1\r\nHost: auth.openai.com\r\n\r\n",
        "POST /api/accounts/deviceauth/token?x=1 HTTP/1.1\r\nHost: auth.openai.com\r\nContent-Length: 0\r\n\r\n",
        "POST /api/accounts/deviceauth/token/ HTTP/1.1\r\nHost: auth.openai.com\r\nContent-Length: 0\r\n\r\n",
        "POST /deviceauth/callback HTTP/1.1\r\nHost: auth.openai.com\r\nContent-Length: 0\r\n\r\n",
    ] {
        let o = decide_raw(&state, &src, "auth.openai.com", raw);
        let Action::Refuse(r) = &o.action else { panic!("{raw}: {:?}", o.action) };
        assert_eq!((r.status, r.todo.as_deref()), (400, Some(DEVICE_LOGIN)), "{raw}");
        assert!(body(&o)["error_description"].as_str().unwrap().contains("is an auth host"), "{raw}");
    }
}

#[test]
fn every_scoped_route_matches_itself_and_never_is_unreachable() {
    let p = chatgpt().pinned;
    let instance = |path: &str| -> String {
        path.split('/').map(|seg| if seg.starts_with('{') { "x1" } else { seg }).collect::<Vec<_>>().join("/")
    };
    for (name, s) in &p.scopes {
        for r in &s.routes {
            let Route::Http { method, path } = r else { panic!("`{r}`: the claim has no GraphQL") };
            let got = route::scope_of(&p, method.as_str(), &instance(path)).unwrap().scoped;
            assert_eq!(got, Scoped::Scope(name.clone()), "`{r}`: shadowed by another scope's route");
        }
    }
    for r in &p.never {
        let Route::Http { method, path } = r else { panic!("`{r}`") };
        assert_eq!(route::scope_of(&p, method.as_str(), &instance(path)).unwrap().scoped, Scoped::Never, "{r}");
    }
}
