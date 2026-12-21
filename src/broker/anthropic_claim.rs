//! Test-only: the built-in `anthropic` claim held to the calls Claude Code
//! makes (`tests/fixtures/agents/claude-code-calls.json`: those a spike
//! captured running it offline, and the ones found only in its binary),
//! each decided by [`policy::decide`] as a call carrying the phantom.
//! Every `scope` call is injected, every `other` one refused under
//! `other: deny`, every `never` one refused as `never`, every `auth` one
//! refused as an auth host, every `pass` one forwarded uninjected without
//! the phantom and refused with it, every `exchange` one (the claim's
//! `brokered.token`) brokered as a login's token exchange; a call the turn needs must be a
//! `scope` or `pass` one, every scoped route is some `scope` call's (the
//! table names nothing the client wasn't seen to call), and no scoped
//! route may be shadowed by another scope's.

use serde::Deserialize;

use super::head::parse_head;
use super::policy::tests::{caller, claims, instance};
use super::policy::{self, Action, Call, Sources};
use super::route::{self, Scoped};
use crate::config::Access;
use crate::credentials::builtin;
use crate::credentials::claim::{self, Claim, Route};
use crate::credentials::home::{Entry, Home, Version};
use crate::devsbd::proto::ProxyHeader;
use crate::state::{Instance, State};

const PHANTOM: &str = "sk-ant-oat01-dsbx_phantom";

#[derive(Deserialize)]
struct Calls {
    captured: Vec<Captured>,
    in_the_binary: Vec<Captured>,
    elsewhere: Vec<String>,
}

#[derive(Deserialize)]
struct Captured {
    host: String,
    call: String,
    #[serde(default)]
    needed: bool,
    want: String,
}

fn calls() -> Calls {
    serde_json::from_str(include_str!("../../tests/fixtures/agents/claude-code-calls.json")).unwrap()
}

fn anthropic() -> Claim {
    builtin::by_kind("anthropic").unwrap().clone()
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

fn decide(state: &State, src: &Src, c: &Captured, phantom: bool) -> policy::Outcome {
    let (method, target) = c.call.split_once(' ').unwrap();
    let auth = if phantom { format!("Authorization: Bearer {PHANTOM}\r\n") } else { String::new() };
    let raw = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\n{auth}\r\n", c.host);
    let head = parse_head(raw.as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: c.host.clone(), port: 443 };
    policy::decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, state, src)
}

#[test]
fn every_claude_code_call_is_decided_as_the_claim_means() {
    let claim = anthropic();
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(std::slice::from_ref(&claim), &[PHANTOM])));
    let mut entry = Entry::new("anthropic", Some(vec!["work".into()]));
    entry.approve(Version::of(&claim));
    let src = Src(Home::from([("claude".to_string(), entry)]));

    let calls = calls();
    let mut wrong = Vec::new();
    for c in calls.captured.iter().chain(&calls.in_the_binary) {
        let o = decide(&state, &src, c, true);
        if c.needed && c.want != "scope" && c.want != "pass" {
            wrong.push(format!("`{} {}` is needed to start or run a turn, so it must be scoped or passed", c.host, c.call));
        }
        let ok = match (c.want.as_str(), &o.action) {
            ("scope", Action::Inject(_)) => true,
            ("other", Action::Refuse(r)) => r.reason.contains("the claim denies every route it doesn't name"),
            ("never", Action::Refuse(r)) => r.reason.contains("is a `never` route"),
            ("auth", Action::Refuse(r)) => {
                r.status == 400 && o.context.shape == Some(claim::Refusal::Oauth {}) && r.reason.contains("is an auth host")
            }
            ("exchange", Action::Exchange(x)) => {
                x.credential == "claude" && x.expect != crate::credentials::home::Expect::New && x.brokered.token == format!("https://{}{}", c.host, c.call.split_once(' ').unwrap().1)
            }
            ("pass", Action::Refuse(r)) => {
                r.verdict == "leak"
                    && matches!(decide(&state, &src, c, false).action, Action::Uninjected { private: false })
            }
            _ => false,
        };
        if !ok {
            wrong.push(format!("`{} {}` wants {}, got {:?}", c.host, c.call, c.want, o.action));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    let p = &claim.pinned;
    let exercised: Vec<Route> = calls
        .captured
        .iter()
        .chain(&calls.in_the_binary)
        .filter(|c| c.want == "scope")
        .filter_map(|c| {
            let (m, path) = c.call.split_once(' ').unwrap();
            route::scope_of(p, m, path).unwrap().route
        })
        .collect();
    for r in p.scopes.values().flat_map(|s| &s.routes) {
        assert!(exercised.contains(r), "`{r}` is scoped, but no call the client makes needs it");
    }
    for u in &p.upstreams {
        for r in &u.pass {
            let named = calls.captured.iter().chain(&calls.in_the_binary).any(|c| {
                c.want == "pass" && c.host == u.host && c.call.split('?').next() == Some(r.to_string().as_str())
            });
            assert!(named, "`{} {r}` passes, but no call the client makes needs it", u.host);
        }
    }

    for host in &calls.elsewhere {
        assert!(claim.pinned.upstreams.iter().all(|u| u.host != *host), "`{host}` isn't the claim's: it goes out as any egress");
    }
}

#[test]
fn a_builtin_is_its_own_approved_copy_and_an_older_one_needs_its_record() {
    let wired = claim::parse("anthropic", &serde_json::json!({ "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"] } })).unwrap();
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(std::slice::from_ref(&wired), &[PHANTOM])));
    assert!(state.instances["web-1"].claims[0].builtin);
    let unrecorded = Src(Home::from([("claude".to_string(), Entry::new("anthropic", Some(vec!["work".into()])))]));
    let call = Captured { host: "api.anthropic.com".into(), call: "POST /v1/messages".into(), needed: true, want: "scope".into() };
    assert!(matches!(decide(&state, &unrecorded, &call, true).action, Action::Inject(_)), "the shipped version needs no record");

    let mut older = wired.clone();
    older.pinned.scopes.remove("client.read");
    let rec = &mut state.instances.get_mut("web-1").unwrap().claims[0];
    (rec.version, rec.claim) = (older.version(), older.canonical());
    let o = decide(&state, &unrecorded, &call, true);
    let Action::Refuse(r) = &o.action else { panic!("{:?}", o.action) };
    assert!(r.reason.contains("runs version") && r.reason.contains("of the built-in `anthropic` claim"), "{}", r.reason);
    assert!(!r.reason.contains("feature"), "a built-in's refusal names no feature: {}", r.reason);
    assert_eq!(r.todo.as_deref(), Some("devsandbox rebuild web-1"));

    let mut entry = Entry::new("anthropic", Some(vec!["work".into()]));
    entry.approve(Version::of(&older));
    let recorded = Src(Home::from([("claude".to_string(), entry)]));
    assert!(matches!(decide(&state, &recorded, &call, true).action, Action::Inject(_)), "an older version runs on the copy recorded when it ran");
}

#[test]
fn every_scoped_route_matches_itself_and_never_is_unreachable() {
    let p = anthropic().pinned;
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
