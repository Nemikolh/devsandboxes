use super::*;
use crate::broker::head::parse_head;
use crate::credentials::home::{Entry, Version};
use crate::credentials::instance::{plan, sel};

pub(crate) const OWN: &str = "sntrys_own";
pub(crate) const FOREIGN: &str = "sntrys_foreign";
pub(crate) const OTHER_CLAIM: &str = "dsbx_anth_x";
pub(crate) const GH: &str = "dsbx_github_own";

pub(crate) fn sentry() -> claim::Claim {
    crate::credentials::home::tests::sentry_cli()
}

fn anth() -> claim::Claim {
    let v = serde_json::json!({
        "upstreams": ["api.llm.test"],
        "mode": "base-url",
        "baseUrl": "ANTHROPIC_BASE_URL",
        "inject": [{ "header": "x-api-key", "format": "{token}" }],
        "phantom": { "env": ["ANTHROPIC_API_KEY"] },
        "login": [{ "method": "paste" }],
    });
    claim::parse("anth", &v).unwrap()
}

pub(crate) fn github() -> claim::Claim {
    let v = serde_json::json!({
        "upstreams": ["api.github.com", "github.com"],
        "mode": "intercept",
        "inject": [{ "header": "Authorization", "format": "token {token}" }],
        "phantom": { "env": ["GH_TOKEN"] },
        "login": [{ "method": "paste" }],
        "scopes": { "user.read": { "routes": ["GET /user"] } },
    });
    claim::parse("github", &v).unwrap()
}

pub(crate) const MCP_HOST: &str = "mcp.example.com";

fn mcp_value() -> serde_json::Value {
    serde_json::json!({
        "upstreams": [{ "host": MCP_HOST, "authRoutes": ["GET /authorize", "POST /token", "POST /register", "POST /register/{client}"] }],
        "mode": "intercept",
        "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
        "login": [{ "method": "paste" }],
        "scopes": { "mcp": ["POST /mcp", "GET /mcp"] },
        "other": "deny",
        "bare": ["POST /mcp", "GET /mcp", "DELETE /mcp"],
        "refusal": { "shape": "mcp" },
    })
}

pub(crate) fn mcp() -> claim::Claim {
    claim::parse_test_builtin("mcp:example", &mcp_value()).unwrap()
}

fn mcp_registered_value() -> serde_json::Value {
    let mut v = mcp_value();
    v["brokered"] = serde_json::json!({
        "register": format!("https://{MCP_HOST}/register"),
        "authorize": [format!("https://{MCP_HOST}/authorize")],
        "redirectUri": claim::LOOPBACK,
        "token": format!("https://{MCP_HOST}/token"),
        "resource": format!("https://{MCP_HOST}/mcp"),
        "body": "form",
        "hold": 120,
    });
    v
}

pub(crate) fn mcp_registered() -> claim::Claim {
    claim::parse_test_builtin("mcp:example", &mcp_registered_value()).unwrap()
}

pub(crate) fn mcp_revoking_value(path: &str) -> serde_json::Value {
    let mut v = mcp_registered_value();
    v["upstreams"][0]["authRoutes"].as_array_mut().unwrap().push("POST /revoke".into());
    v["brokered"]["revoke"] = format!("https://{MCP_HOST}{path}").into();
    v
}

pub(crate) fn mcp_revoking(path: &str) -> claim::Claim {
    claim::parse_test_builtin("mcp:example", &mcp_revoking_value(path)).unwrap()
}

pub(crate) fn mcp_home(claim: &claim::Claim) -> Home {
    let mut e = Entry::new("mcp:example", Some(vec!["work".into()]));
    e.approve(Version::of(claim));
    Home::from([("mcp-example-work".to_string(), e)])
}

pub(crate) fn intercept_state(github: claim::Claim) -> State {
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(&[sentry(), github.clone()], &[OWN, GH])));
    state.instances.insert("other".into(), instance("other", claims(&[github], &[FOREIGN])));
    state
}

pub(crate) fn intercept_home(claim: &claim::Claim) -> Home {
    let mut home = home_with(&sentry());
    let mut e = Entry::new("github", Some(vec!["work".into()]));
    e.approve(Version::of(claim));
    home.insert("github-work".into(), e);
    home
}

pub(crate) fn instance(key: &str, claims: Vec<InstanceClaim>) -> Instance {
    let state: State = toml::from_str(&format!(
        "[instance.{key}]\nsandbox = \"web\"\ninstance_id = \"{key}-id\"\ncontainer = \"devsandbox-{key}\"\n\
         folder = \"/src/web\"\nworkspace = \"/workspaces/web\"\ncreated_unix = 1\nprofile = \"work\"\n\
         incarnation = \"inc-{key}\"\n"
    ))
    .unwrap();
    let mut inst = state.instances.into_values().next().unwrap();
    inst.claims = claims;
    inst
}

pub(crate) fn claims(selected: &[claim::Claim], phantoms: &[&str]) -> Vec<InstanceClaim> {
    let selected: Vec<(String, claim::Claim)> = selected.iter().map(|c| (format!("./{}", c.kind), c.clone())).collect();
    let mut next = phantoms.iter();
    plan(&sel(&selected), &[], None, None, None, &[], |_| Ok(next.next().unwrap().to_string())).unwrap().claims
}

pub(crate) fn state_with(claim: claim::Claim) -> State {
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(&[claim.clone(), anth()], &[OWN, OTHER_CLAIM])));
    state.instances.insert("other".into(), instance("other", claims(&[claim], &[FOREIGN])));
    state
}

pub(crate) fn caller() -> Caller {
    Caller { instance: "web-1".into(), instance_id: "web-1-id".into() }
}

pub(crate) fn home_with(claim: &claim::Claim) -> Home {
    let mut e = Entry::new("sentry", Some(vec!["work".into()]));
    e.approve(Version::of(claim));
    Home::from([("sentry-work".to_string(), e)])
}

pub(crate) struct Src {
    pub home: Home,
    pub access: Option<Access>,
}

impl Sources for Src {
    fn home(&self) -> Result<Home> {
        Ok(self.home.clone())
    }
    fn access(&self, _: &Instance, kind: &str) -> Result<Option<Access>> {
        assert!(["sentry", "github", "mcp:example", "mcp:linear", "mcp:notion", "mcp:sentry", "mcp:cloudflare", "mcp:intercom", "mcp:intercom-eu", "mcp:paypal", "mcp:stripe", "mcp:atlassian"].contains(&kind), "{kind}");
        Ok(self.access.clone())
    }
}

fn port(state: &State, upstream: &str) -> u16 {
    state.instances["web-1"].claims[0].listeners.iter().find(|l| l.upstream == upstream).unwrap().port
}

struct Case {
    state: State,
    src: Src,
    upstream: String,
    port: u16,
}

impl Case {
    fn new() -> Case {
        let state = state_with(sentry());
        let port = port(&state, "sentry.io");
        Case { state, src: Src { home: home_with(&sentry()), access: None }, upstream: "sentry.io".into(), port }
    }

    fn run(&self, method: &str, path: &str, extra: &str) -> Outcome {
        let head =
            parse_head(format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}\r\n", self.port).as_bytes())
                .unwrap();
        let header = ProxyHeader::BaseUrl { upstream: self.upstream.clone(), listener: self.port };
        decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &self.state, &self.src)
    }

    fn get(&self, path: &str, extra: &str) -> Outcome {
        self.run("GET", path, extra)
    }
}

fn bearer(p: &str) -> String {
    format!("Authorization: Bearer {p}\r\n")
}

#[track_caller]
fn refused(o: &Outcome, wants: &str) -> Refusal {
    match &o.action {
        Action::Refuse(r) => {
            let text = format!("{} {}", r.reason, r.todo.as_deref().unwrap_or_default());
            assert!(text.contains(wants), "{wants:?} not in {text:?}");
            r.clone()
        }
        other => panic!("want a refusal with {wants:?}, got {other:?}"),
    }
}

#[track_caller]
fn injected(o: &Outcome) -> &Injection {
    match &o.action {
        Action::Inject(i) => i,
        other => panic!("want an injection, got {other:?}"),
    }
}

fn asked<'a>(o: &'a Outcome, scope: &str, repo: Option<&str>) -> &'a Ask {
    match &o.action {
        Action::Ask(a) => {
            assert_eq!((a.key.scope.as_str(), a.key.repo.as_deref()), (scope, repo), "{a:?}");
            a
        }
        other => panic!("want an ask, got {other:?}"),
    }
}

struct Granted<'a>(&'a dyn Sources, Vec<AskKey>);

impl Sources for Granted<'_> {
    fn home(&self) -> Result<Home> {
        self.0.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.0.access(inst, kind)
    }
    fn github(&self) -> Option<&dyn github::Lookup> {
        self.0.github()
    }
    fn granted(&self, key: &AskKey) -> bool {
        self.1.contains(key)
    }
}

#[test]
fn allowed_call_injects_into_the_slot_with_the_homes_copy() {
    let c = Case::new();
    let o = c.get("/api/0/organizations/acme/releases/?cursor=x", &bearer(OWN));
    let i = injected(&o);
    assert_eq!(i.credential, "sentry-work");
    assert_eq!(i.slot, Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() });
    assert!(!i.private);
    assert_eq!(o.context.scope.as_deref(), Some("releases.read"));
    assert_eq!(o.context.kind.as_deref(), Some("sentry"));
    assert_eq!(o.context.phantom, Some(Phantom::Own));
    assert_eq!(o.context.incarnation.as_deref(), Some("inc-web-1"));
    assert_eq!(o.context.shape, Some(Shape::Json { field: "detail".into() }));
    assert!(o.context.listeners.contains(&("us.sentry.io".to_string(), port(&c.state, "us.sentry.io"))));
    injected(&c.get("/api/0/", &format!("Authorization: bearer {OWN}\r\n")));
}

struct NoHome;

impl Sources for NoHome {
    fn home(&self) -> Result<Home> {
        panic!("a placed claim read this host's home")
    }
    fn access(&self, _: &Instance, _: &str) -> Result<Option<Access>> {
        panic!("a placed claim read this host's config")
    }
}

#[test]
fn a_placed_claims_phantom_goes_to_its_placer_when_granted_and_nothing_reads_this_hosts_home() {
    use crate::credentials::instance::ClaimState;
    let token = |p: &str| format!("Authorization: token {p}\r\n");
    let placed = |state: ClaimState| {
        let mut s = intercept_state(github());
        s.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(state));
        s
    };
    let granted = placed(ClaimState::Granted);
    let o = through(&granted, &NoHome, "api.github.com", 443, "/user", &token(GH));
    assert!(matches!(o.action, Action::Relay), "{:?}", o.action);
    assert_eq!((o.context.kind.as_deref(), o.context.phantom, o.context.credential.as_deref()), (Some("github"), Some(Phantom::Own), None));
    let o = through(&granted, &NoHome, "api.github.com", 443, "/repos/a/b/issues?x=1", &token(GH));
    assert!(matches!(o.action, Action::Relay), "whatever route, the placer decides it: {:?}", o.action);
    for state in [ClaimState::Granted, ClaimState::None] {
        let s = placed(state);
        assert!(matches!(through(&s, &NoHome, "github.com", 443, "/user", "").action, Action::Uninjected { private: false }), "{state:?}");
        let o = through(&s, &NoHome, "api.github.com", 443, "/user", &token(FOREIGN));
        assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)), "{state:?}");
        let o = through(&s, &NoHome, "api.github.com", 443, "/user", &bearer(OWN));
        assert_eq!(refused(&o, "the `sentry` claim's phantom was sent").verdict, "leak", "{state:?}");
        refused(&through(&s, &NoHome, "api.github.com", 443, "/a/../user", &token(GH)), "");
    }
    let none = placed(ClaimState::None);
    let o = through(&none, &NoHome, "api.github.com", 443, "/user", &token(GH));
    let r = refused(&o, "no `github` credential is granted to this sandbox on the member that placed it");
    assert_eq!((r.status, r.todo.as_deref()), (403, Some("devsandbox login github on the member that placed this sandbox")));
    assert_eq!((o.context.phantom, o.context.credential.as_deref()), (Some(Phantom::Own), None));

    let mut unanswered = intercept_state(github());
    unanswered.instances.get_mut("web-1").unwrap().placement = Some("P-0123456789AB".into());
    let o = through(&unanswered, &NoHome, "api.github.com", 443, "/user", &token(GH));
    refused(&o, "no `github` credential is granted to this sandbox on the member that placed it");

    let pending = asks::pending("r1", "waiting".into());
    assert_eq!(on_placer_todo(pending.clone(), false), pending);
    let there = on_placer_todo(pending, true);
    assert_eq!(
        there.todo.as_deref(),
        Some("devsbd access wait r1, then retry; on the member that placed this sandbox: devsandbox access approve r1")
    );
    let login = on_placer_todo(Refusal::refused("x").todo("devsandbox login github"), true);
    assert_eq!(login.todo.as_deref(), Some("devsandbox login github on the member that placed this sandbox"));
    assert_eq!(on_placer_todo(Refusal::refused("x"), true).todo, None);

    let mut c = Case::new();
    c.state.instances.get_mut("web-1").unwrap().claims[0].state = Some(ClaimState::Granted);
    refused(&c.get("/api/0/", &bearer(OWN)), "a `sentry` call to a broker listener with the credential of the member that placed this sandbox: not supported yet!");

    for state in [ClaimState::Granted, ClaimState::None] {
        let mut claude = anthropic_state();
        claude.instances.get_mut("web-1").unwrap().claims[0].state = Some(state);
        let here = Logins(Home::from([("claude".to_string(), Entry::new("anthropic", None))]), None);
        let o = exchange_at(&claude, &here, "POST", "platform.claude.com", "/v1/oauth/token", "Content-Length: 2\r\n");
        let r = refused(&o, "the `anthropic` claim of a placed instance reached this host's home");
        assert_eq!(r.status, 500, "its worker relays its logins before policy");
    }
}

#[test]
fn unknown_instance_or_listener() {
    let mut c = Case::new();
    c.state.instances.get_mut("web-1").unwrap().instance_id = "reused".into();
    refused(&c.get("/api/0/", &bearer(OWN)), "has no record");
    let mut c = Case::new();
    c.state.instances.get_mut("web-1").unwrap().claims.clear();
    refused(&c.get("/api/0/", &bearer(OWN)), "claims no credential");

    let mut c = Case::new();
    c.upstream = "us.sentry.io".into();
    refused(&c.get("/api/0/", &bearer(OWN)), "no broker listener for `us.sentry.io`");
    let mut c = Case::new();
    c.port = 3000;
    refused(&c.get("/api/0/", &bearer(OWN)), "port 3000");
}

#[test]
fn strict_paths_refused_before_anything() {
    let c = Case::new();
    for path in ["/api/0/organizations/acme/../other/", "/api/0/%2e%2e/", "/api//0/", "/api/0/./"] {
        let r = refused(&c.get(path, &bearer(OWN)), "");
        assert_eq!(r.status, 400, "{path}");
        assert!(matches!(c.get(path, "").action, Action::Refuse(_)), "{path}");
    }
}

#[test]
fn no_phantom_goes_uninjected() {
    let c = Case::new();
    for extra in ["".to_string(), bearer("sntrys_someone_elses_real_token"), "X-Api-Key: nope\r\n".into()] {
        let o = c.get("/api/0/whatever", &extra);
        assert!(matches!(o.action, Action::Uninjected { private: false }), "{extra}: {:?}", o.action);
        assert_eq!(o.context.phantom, None);
    }
    let o = c.get(&format!("/api/0/?token={OWN}"), &format!("X-Note: {OWN}\r\n"));
    assert!(matches!(o.action, Action::Uninjected { .. }), "{:?}", o.action);
    assert!(matches!(c.get("/api/0/", &format!("Authorization: token {OWN}\r\n")).action, Action::Uninjected { .. }));
}

#[test]
fn private_upstream_without_phantom_is_a_bare_401() {
    let mut claim = sentry();
    claim.pinned.upstreams.iter_mut().find(|u| u.host == "sentry.io").unwrap().private = true;
    let mut c = Case::new();
    c.state = state_with(claim.clone());
    c.src.home = home_with(&claim);
    assert!(matches!(c.get("/api/0/", "").action, Action::Uninjected { private: true }));
    assert!(injected(&c.get("/api/0/", &bearer(OWN))).private);
}

#[test]
fn leaks_are_refused_and_marked() {
    let c = Case::new();
    let o = c.get("/api/0/", &bearer(FOREIGN));
    let r = refused(&o, "another instance's phantom");
    assert_eq!((r.status, r.verdict), (403, "leak"));
    assert_eq!(o.context.phantom, Some(Phantom::Foreign));

    let o = c.get("/api/0/", &format!("X-Api-Key: {OTHER_CLAIM}\r\n"));
    let r = refused(&o, "the `anth` claim's phantom was sent to a `sentry` listener");
    assert_eq!(r.verdict, "leak");
    assert_eq!(o.context.phantom, Some(Phantom::OtherClaim));
    refused(&c.get("/api/0/", &bearer(OTHER_CLAIM)), "`anth` claim's phantom");
}

fn mint_refresh(state: &mut State, key: &str, claim: usize, phantom: &str) {
    state.instances.get_mut(key).unwrap().claims[claim].minted.insert("refresh_token".into(), phantom.into());
}

#[test]
fn minted_phantoms_are_in_the_phantom_table_and_the_own_refresh_phantom_is_never_injected() {
    let mut c = Case::new();
    mint_refresh(&mut c.state, "web-1", 0, "sntrys_ownrefresh");
    mint_refresh(&mut c.state, "web-1", 1, "dsbx_anth_refresh");
    mint_refresh(&mut c.state, "other", 0, "sntrys_foreignrefresh");
    let o = c.get("/api/0/", &bearer("sntrys_ownrefresh"));
    let r = refused(&o, "the `sentry` claim's `refresh_token` phantom was sent to a `sentry` listener: only its access phantom is injected");
    assert_eq!((r.status, r.verdict, o.context.phantom), (403, "leak", Some(Phantom::Own)));
    let o = c.get("/api/0/", "X-Api-Key: dsbx_anth_refresh\r\n");
    assert_eq!((refused(&o, "the `anth` claim's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let o = c.get("/api/0/", &bearer("sntrys_foreignrefresh"));
    assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    assert_eq!(injected(&c.get("/api/0/", &bearer(OWN))).credential, "sentry-work");

    let gh = with_auth_host(github(), "github.com");
    let mut gh_pass = gh.clone();
    gh_pass.pinned.upstreams.iter_mut().find(|u| u.host == "github.com").unwrap().pass =
        vec![claim::Route::parse("GET /v1/oauth/hello").unwrap()];
    let mut state = intercept_state(gh_pass);
    mint_refresh(&mut state, "web-1", 1, "dsbx_github_refresh");
    let src = Src { home: intercept_home(&gh), access: None };
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", "Authorization: token dsbx_github_refresh\r\n");
    let r = refused(&o, "the `github` claim's `refresh_token` phantom was sent to");
    assert_eq!((r.status, r.verdict, o.context.phantom), (400, "leak", Some(Phantom::Own)), "an auth host's pass route");

    let mut state = anthropic_state();
    mint_refresh(&mut state, "web-1", 0, "sk-ant-oat01-dsbx_refresh");
    let src = Logins(Home::from([("claude".to_string(), claude(None))]), None);
    let o = exchange_at(&state, &src, "POST", "platform.claude.com", "/v1/oauth/token", "Authorization: Bearer sk-ant-oat01-dsbx_refresh\r\n");
    assert_eq!((refused(&o, "`refresh_token` phantom").status, o.context.phantom), (400, Some(Phantom::Own)), "the token endpoint");
}

#[test]
fn only_the_claims_own_refresh_phantom_is_a_refresh_and_another_phantom_is_a_leak_as_in_a_slot() {
    let mut state = anthropic_state();
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    let more = claims(&[claim, sentry()], &["sk-ant-oat01-dsbx_foreign", OWN]);
    let mut web = state.instances["web-1"].clone();
    web.claims.push(more[1].clone());
    state.instances.insert("web-1".into(), web);
    state.instances.insert("other".into(), instance("other", vec![more[0].clone()]));
    mint_refresh(&mut state, "web-1", 0, "sk-ant-oat01-dsbx_refresh");
    mint_refresh(&mut state, "web-1", 1, "sntrys_ownrefresh");
    mint_refresh(&mut state, "other", 0, "sk-ant-oat01-dsbx_foreignrefresh");
    let holder = |token: &str| refresh_holder(&state, &caller(), "anthropic", CLAUDE_PHANTOM, "claude", token);

    assert_eq!(holder("sk-ant-oat01-dsbx_refresh"), (Some(Phantom::Own), Ok(())));

    let refused = |token: &str, phantom: Option<Phantom>, verdict: &str, wants: &str| {
        let (seen, r) = holder(token);
        let r = r.unwrap_err();
        assert_eq!((seen, r.status, r.verdict), (phantom, 400, verdict), "{token}: {r:?}");
        assert!(r.reason.contains(wants), "{wants:?} not in {:?}", r.reason);
        r
    };
    let r = refused(CLAUDE_PHANTOM, Some(Phantom::Own), "refused", "isn't its refresh phantom");
    assert_eq!((r.oauth_error, r.todo.as_deref()), (Some(exchange::INVALID_GRANT), Some("devsandbox login claude")));
    refused(OWN, Some(Phantom::OtherClaim), "leak", "the `sentry` claim's phantom was sent to the `anthropic` claim's token endpoint");
    refused("sntrys_ownrefresh", Some(Phantom::OtherClaim), "leak", "the `sentry` claim's phantom");
    let r = refused("sk-ant-oat01-dsbx_foreign", Some(Phantom::Foreign), "leak", "another instance's phantom");
    assert_eq!(r.todo, None, "a leak names no login");
    refused("sk-ant-oat01-dsbx_foreignrefresh", Some(Phantom::Foreign), "leak", "another instance's phantom");
    let real = jwt::tests::token(serde_json::json!({ "sub": "user-1" }), "cmVhbHNpZ25hdHVyZQ");
    let wrapped = |marker: &str| jwt::phantom(&real, marker, 1000, 3600).unwrap();
    refused(&wrapped(OWN), Some(Phantom::OtherClaim), "leak", "the `sentry` claim's phantom was sent to the `anthropic` claim's token endpoint");
    refused(&wrapped("sntrys_ownrefresh"), Some(Phantom::OtherClaim), "leak", "the `sentry` claim's phantom");
    refused(&wrapped("sk-ant-oat01-dsbx_foreign"), Some(Phantom::Foreign), "leak", "another instance's phantom");
    refused(&wrapped("sk-ant-oat01-dsbx_foreignrefresh"), Some(Phantom::Foreign), "leak", "another instance's phantom");
    for unknown in ["sk-ant-ort01-REAL", "sk-ant-oat01-dsbx_made_up", "sk-ant-oat01-dsbx_refreshX", "sk-ant-oat01-dsbx_refres", ""] {
        let r = refused(unknown, None, "refused", "isn't this instance's `anthropic` refresh phantom");
        assert_eq!((r.oauth_error, r.todo.as_deref()), (Some(exchange::INVALID_GRANT), Some("devsandbox login claude")), "{unknown}");
    }

    let (_, r) = refresh_holder(&anthropic_state(), &caller(), "anthropic", CLAUDE_PHANTOM, "anthropic", "sk-ant-oat01-dsbx_refresh");
    assert!(r.unwrap_err().reason.contains("isn't this instance's"), "no refresh phantom was minted");
    let gone = Caller { instance: "web-1".into(), instance_id: "a-later-web-1".into() };
    let (_, r) = refresh_holder(&state, &gone, "anthropic", CLAUDE_PHANTOM, "anthropic", "sk-ant-oat01-dsbx_refresh");
    assert!(r.unwrap_err().reason.contains("no longer holds"), "another incarnation's record");
}

#[test]
fn a_jwt_phantom_is_known_by_its_signature_segment_whatever_its_claims() {
    let real = jwt::tests::token(serde_json::json!({ "sub": "user-1", "exp": 4000 }), "cmVhbHNpZ25hdHVyZQ");
    let mint = |marker: &str, now: u64| jwt::phantom(&real, marker, now, 3600).unwrap();
    let c = Case::new();
    let o = c.get("/api/0/", &bearer(&mint(OWN, 1000)));
    let i = injected(&o);
    assert_eq!((i.credential.as_str(), o.context.phantom), ("sentry-work", Some(Phantom::Own)));
    let mut headers = parse_head(format!("GET / HTTP/1.1\r\n{}\r\n", bearer(&mint(OWN, 1000))).as_bytes()).unwrap().headers;
    inject(&mut headers, &mut "/".to_string(), &i.slot, "real");
    assert_eq!(headers[0].value, b"Bearer real");
    assert_eq!(injected(&c.get("/api/0/", &bearer(&mint(OWN, 9000)))).credential, "sentry-work", "re-minted, another exp");

    let o = c.get("/api/0/", &bearer(&mint(FOREIGN, 1000)));
    assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    let o = c.get("/api/0/", &format!("X-Api-Key: {}\r\n", mint(OTHER_CLAIM, 1000)));
    assert_eq!((refused(&o, "the `anth` claim's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let mut minted = Case::new();
    mint_refresh(&mut minted.state, "web-1", 0, "sntrys_ownrefresh");
    let o = minted.get("/api/0/", &bearer(&mint("sntrys_ownrefresh", 1000)));
    assert_eq!((refused(&o, "`refresh_token` phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Own)));

    let o = c.get("/api/0/", &bearer(&real));
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a real JWT: {:?}", o.action);
    assert_eq!(o.context.phantom, None);

    let mut state = anthropic_state();
    mint_refresh(&mut state, "web-1", 0, "sk-ant-oat01-dsbx_refresh");
    let holder = |token: &str| refresh_holder(&state, &caller(), "anthropic", CLAUDE_PHANTOM, "claude", token);
    assert_eq!(holder(&mint("sk-ant-oat01-dsbx_refresh", 1000)), (Some(Phantom::Own), Ok(())));
    assert_eq!(holder(&mint(CLAUDE_PHANTOM, 1000)).0, Some(Phantom::Own));
    assert!(holder(&mint(CLAUDE_PHANTOM, 1000)).1.is_err(), "the access phantom is no refresh phantom");
    assert_eq!(holder(&real).0, None);
}

struct ChatgptHome;

impl Sources for ChatgptHome {
    fn home(&self) -> Result<Home> {
        Ok(Home::from([("chatgpt".to_string(), Entry::new("chatgpt", None))]))
    }
    fn access(&self, _: &Instance, kind: &str) -> Result<Option<Access>> {
        assert_eq!(kind, "chatgpt");
        Ok(None)
    }
}

#[test]
fn a_rendered_codex_auth_json_injects_its_access_token_and_refreshes_with_its_refresh_token() {
    use crate::credentials::instance::{mint_phantom, tests::{NOW, chatgpt_login, codex_accepts, codex_auth_json}};
    let (rec, text) = codex_auth_json(&chatgpt_login("acct-1"), &[], NOW, mint_phantom);
    let auth = codex_accepts(&text).unwrap();
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", vec![rec.clone()]));

    let o = exchange_at(&state, &ChatgptHome, "POST", "chatgpt.com", "/backend-api/codex/responses", &bearer(&auth.access));
    let i = injected(&o);
    assert_eq!((i.credential.as_str(), o.context.phantom), ("chatgpt", Some(Phantom::Own)));
    assert_eq!(o.context.scope.as_deref(), Some("model"));
    assert_eq!(refresh_holder(&state, &caller(), "chatgpt", &rec.phantom, "chatgpt", &auth.refresh), (Some(Phantom::Own), Ok(())));
    let o = exchange_at(&state, &ChatgptHome, "POST", "chatgpt.com", "/backend-api/codex/responses", &bearer(&auth.id));
    assert_eq!((refused(&o, "`id_token` phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Own)));
}

#[test]
fn repeated_or_doubly_filled_slots() {
    let c = Case::new();
    let r = refused(&c.get("/api/0/", &format!("{}{}", bearer(OWN), bearer(OWN))), "sent more than once");
    assert_eq!(r.status, 400);

    let mut two = sentry();
    two.pinned.inject.push(Slot::Header { name: "x-api-key".into(), format: "{token}".into() });
    let mut c = Case::new();
    c.state = state_with(two.clone());
    c.src.home = home_with(&two);
    refused(&c.get("/api/0/", &format!("{}X-Api-Key: {OWN}\r\n", bearer(OWN))), "both inject slots");
    let o = c.get("/api/0/", &format!("X-Api-Key: {OWN}\r\n"));
    assert_eq!(injected(&o).slot, Slot::Header { name: "x-api-key".into(), format: "{token}".into() });
}

#[test]
fn basic_and_query_slots() {
    let mut claim = sentry();
    claim.pinned.inject = vec![Slot::Basic { username: "x".into() }, Slot::Query { param: "key".into() }];
    let mut c = Case::new();
    c.state = state_with(claim.clone());
    c.src.home = home_with(&claim);
    let basic = String::from_utf8(redact::basic_auth(b"anyone", OWN.as_bytes())).unwrap();
    let o = c.get("/api/0/", &format!("Authorization: Basic {basic}\r\n"));
    assert_eq!(injected(&o).slot, Slot::Basic { username: "x".into() });
    let o = c.get(&format!("/api/0/?a=1&key={OWN}"), "");
    assert_eq!(injected(&o).slot, Slot::Query { param: "key".into() });
    refused(&c.get(&format!("/api/0/?key={OWN}&key=x"), ""), "query parameter `key` is sent more than once");
}

#[test]
fn credential_resolution() {
    let mut c = Case::new();
    c.src.home = Home::new();
    let r = refused(&c.get("/api/0/", &bearer(OWN)), "no `sentry` credential granted to profile `work`");
    assert_eq!(r.todo.as_deref(), Some("devsandbox login sentry"));

    let mut c = Case::new();
    c.src.access = Some(Access { credential: Some("sentry-oss".into()), ..Access::default() });
    refused(&c.get("/api/0/", &bearer(OWN)), "named `sentry-oss`");

    let mut c = Case::new();
    c.src.home.insert("sentry-2".into(), Entry::new("sentry", None));
    refused(&c.get("/api/0/", &bearer(OWN)), "name one in `access.sentry.credential`");

    let mut c = Case::new();
    c.src.home.get_mut("sentry-work").unwrap().profiles = Some(vec!["personal".into()]);
    refused(&c.get("/api/0/", &bearer(OWN)), "granted to profile `work`");

    c.src.access = Some(Access { credential: Some("sentry-work".into()), ..Access::default() });
    let r = refused(&c.get("/api/0/", &bearer(OWN)), "credential `sentry-work` (`access.sentry.credential`) isn't granted to profile `work`");
    assert_eq!(r.todo.as_deref(), Some("devsandbox login sentry-work@work"));
    c.src.home.get_mut("sentry-work").unwrap().for_.insert("work".into(), home::ProfileSecret::default());
    assert_eq!(injected(&c.get("/api/0/", &bearer(OWN))).credential, "sentry-work@work", "its own secret, whatever the grant");
    c.state.instances.get_mut("web-1").unwrap().profile = None;
    refused(&c.get("/api/0/", &bearer(OWN)), "isn't granted to instances without a profile: grant it (`profiles` of [sentry-work] in credentials.toml)");
}

#[test]
fn a_call_injects_the_secret_its_profile_resolves() {
    let mut c = Case::new();
    let e = c.src.home.get_mut("sentry-work").unwrap();
    e.profiles = None;
    e.expires_at = Some(crate::inbox::rfc3339(1_700_000_000));
    e.for_.insert("work".into(), home::ProfileSecret { expires_at: Some(crate::inbox::rfc3339(1_800_000_000)), broken: None });
    let o = c.get("/api/0/", &bearer(OWN));
    let i = injected(&o);
    assert_eq!((i.credential.as_str(), i.expires_at), ("sentry-work@work", Some(1_800_000_000)));
    assert_eq!(o.context.credential.as_deref(), Some("sentry-work@work"));

    c.state.instances.get_mut("web-1").unwrap().profile = Some("oss".into());
    let o = c.get("/api/0/", &bearer(OWN));
    let i = injected(&o);
    assert_eq!((i.credential.as_str(), i.expires_at), ("sentry-work", Some(1_700_000_000)));
    assert_eq!(o.context.credential.as_deref(), Some("sentry-work"));
}

#[test]
fn version_must_be_approved_and_the_homes_copy_rules() {
    let mut c = Case::new();
    c.src.home.get_mut("sentry-work").unwrap().approved.clear();
    let o = c.get("/api/0/", &bearer(OWN));
    let r = refused(&o, "isn't approved for credential `sentry-work`");
    assert_eq!(r.todo.as_deref(), Some("devsandbox access approve sentry-work"));
    assert_eq!(r.credential.as_deref(), Some("sentry-work"));

    let mut c = Case::new();
    let mut narrower = sentry();
    narrower.pinned.scopes.remove("releases.read");
    let entry = c.src.home.get_mut("sentry-work").unwrap();
    entry.approved[0].claim = narrower.canonical();
    let o = c.get("/api/0/organizations/acme/releases/", &bearer(OWN));
    asked(&o, "other", None);

    let mut c = Case::new();
    let mut moved = sentry();
    moved.pinned.upstreams.retain(|u| u.host != "sentry.io");
    c.src.home.get_mut("sentry-work").unwrap().approved[0].claim = moved.canonical();
    refused(&c.get("/api/0/", &bearer(OWN)), "`sentry.io` isn't an upstream of the approved");

    let mut c = Case::new();
    let mut other_slot = sentry();
    other_slot.pinned.inject = vec![Slot::Header { name: "authorization".into(), format: "token {token}".into() }];
    c.src.home.get_mut("sentry-work").unwrap().approved[0].claim = other_slot.canonical();
    refused(&c.get("/api/0/", &bearer(OWN)), "doesn't inject where the phantom is");
}

#[test]
fn scopes_never_other_ask_and_defaults() {
    let c = Case::new();
    let o = c.run("POST", "/api/0/projects/acme/web/keys/", &bearer(OWN));
    refused(&o, "a `never` route");
    assert_eq!(o.context.scope.as_deref(), Some("never"));
    let o = c.get("/api/0/unknown/", &bearer(OWN));
    let a = asked(&o, "other", None);
    assert_eq!(
        (a.key.instance_id.as_str(), a.key.credential.as_str(), a.instance.as_str(), a.kind.as_str()),
        ("web-1-id", "sentry-work", "web-1", "sentry")
    );
    assert_eq!((a.method.as_str(), a.route.as_str(), a.hold), ("GET", "/api/0/unknown/", asks::DEFAULT_HOLD));
    assert_eq!(o.context.scope.as_deref(), Some("other"));
    let mut narrow = Case::new();
    narrow.src.access = Some(Access { scopes: vec!["org.read".into()], ..Access::default() });
    narrow.src.home.get_mut("sentry-work").unwrap().max = Some(vec!["org.read".into()]);
    asked(&narrow.get("/api/0/unknown/", &bearer(OWN)), "other", None);

    for (method, path) in
        [("GET", "/api/0/"), ("POST", "/api/0/organizations/acme/releases/"), ("GET", "/api/0/issues/42/")]
    {
        injected(&c.run(method, path, &bearer(OWN)));
    }

    let mut c = Case::new();
    c.src.access = Some(Access { scopes: vec!["org.read".into()], ..Access::default() });
    injected(&c.get("/api/0/", &bearer(OWN)));
    let r = refused(&c.get("/api/0/issues/1/", &bearer(OWN)), "scope `issues.read` isn't in `access.sentry.scopes`");
    assert!(r.todo.unwrap().contains("access.sentry.scopes"));

    let mut c = Case::new();
    c.src.access = Some(Access { ask: vec!["issues.read".into()], ..Access::default() });
    let o = c.get("/api/0/issues/1/", &bearer(OWN));
    let key = asked(&o, "issues.read", None).key.clone();
    injected(&c.get("/api/0/", &bearer(OWN)));
    let head = parse_head(format!("GET /api/0/issues/1/ HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}\r\n", c.port, bearer(OWN)).as_bytes())
        .unwrap();
    let header = ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: c.port };
    let call = Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false };
    injected(&decide(&call, &c.state, &Granted(&c.src, vec![key.clone()])));
    let wrong = AskKey { scope: "org.read".into(), ..key };
    asked(&decide(&call, &c.state, &Granted(&c.src, vec![wrong])), "issues.read", None);
    c.src.access = Some(Access { ask: vec!["issues.read".into()], scopes: vec!["org.read".into()], ..Access::default() });
    refused(&c.get("/api/0/issues/1/", &bearer(OWN)), "scope `issues.read` isn't in `access.sentry.scopes`");
    c.src.access = Some(Access { ask: vec!["issues.read".into()], ..Access::default() });
    c.src.home.get_mut("sentry-work").unwrap().max = Some(vec!["org.read".into()]);
    refused(&c.get("/api/0/issues/1/", &bearer(OWN)), "(its `max`)");
    let mut held = sentry();
    held.pinned.hold = Some(5);
    let mut c = Case::new();
    c.state = state_with(held.clone());
    c.src.home = home_with(&held);
    c.src.access = Some(Access { ask: vec!["issues.read".into()], ..Access::default() });
    assert_eq!(asked(&c.get("/api/0/issues/1/", &bearer(OWN)), "issues.read", None).hold, std::time::Duration::from_secs(5));

    let mut c = Case::new();
    c.src.home.get_mut("sentry-work").unwrap().max = Some(vec!["org.read".into()]);
    injected(&c.get("/api/0/", &bearer(OWN)));
    let r = refused(&c.get("/api/0/issues/1/", &bearer(OWN)), "isn't granted by credential `sentry-work` (its `max`)");
    assert_eq!(r.scope.as_deref(), Some("issues.read"));
}

fn through(state: &State, src: &dyn Sources, host: &str, port: u16, path: &str, extra: &str) -> Outcome {
    let head = parse_head(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, state, src)
}

#[test]
fn intercept_matches_the_claim_by_host() {
    let state = intercept_state(github());
    let src = Src { home: intercept_home(&github()), access: None };
    let token = |p: &str| format!("Authorization: token {p}\r\n");
    for host in ["api.github.com", "github.com"] {
        let o = through(&state, &src, host, 443, "/user", &token(GH));
        let i = injected(&o);
        assert_eq!((i.credential.as_str(), o.context.kind.as_deref()), ("github-work", Some("github")));
        assert_eq!(o.context.phantom, Some(Phantom::Own));
        assert!(o.context.listeners.is_empty());
    }
    assert!(matches!(through(&state, &src, "github.com", 443, "/user", "").action, Action::Uninjected { .. }));
    asked(&through(&state, &src, "api.github.com", 443, "/repos/a/b", &token(GH)), "other", None);

    for (host, port) in [("sentry.io", 443), ("example.com", 443), ("api.github.com", 8443)] {
        let o = through(&state, &src, host, port, "/user", &token(GH));
        refused(&o, &format!("`{host}:{port}` is no intercepted upstream of instance `web-1`"));
    }
    let r = admit_intercept(&state, &Caller { instance: "web-1".into(), instance_id: "x".into() }, "github.com", 443);
    assert!(r.unwrap_err().reason.contains("has no record"));
    assert_eq!(admit_intercept(&state, &caller(), "github.com", 443).unwrap().kind, "github");
}

#[test]
fn intercept_leaks_and_mode_mismatches() {
    let state = intercept_state(github());
    let src = Src { home: intercept_home(&github()), access: None };
    let o = through(&state, &src, "api.github.com", 443, "/user", &bearer(OWN));
    let r = refused(&o, "the `sentry` claim's phantom was sent to the `github` claim's `api.github.com`");
    assert_eq!((r.verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let o = through(&state, &src, "api.github.com", 443, "/user", &format!("Authorization: token {FOREIGN}\r\n"));
    assert_eq!(o.context.phantom, Some(Phantom::Foreign));

    let mut state = state;
    let listener = 29900;
    let gh = &mut state.instances.get_mut("web-1").unwrap().claims[1];
    gh.listeners.push(crate::credentials::instance::Listener { port: listener, upstream: "api.github.com".into() });
    let head = parse_head(format!("GET /user HTTP/1.1\r\nHost: 127.0.0.1:{listener}\r\nAuthorization: token {GH}\r\n\r\n").as_bytes())
        .unwrap();
    let header = ProxyHeader::BaseUrl { upstream: "api.github.com".into(), listener };
    let o = decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &state, &src);
    refused(&o, &format!("port {listener} is no broker listener for `api.github.com`"));
}

fn post_to(state: &State, src: &Src, host: &str, path: &str, extra: &str) -> Outcome {
    let head = parse_head(format!("POST {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, state, src)
}

pub(crate) fn with_auth_host(mut claim: claim::Claim, host: &str) -> claim::Claim {
    claim.pinned.upstreams.iter_mut().find(|u| u.host == host).unwrap().auth = true;
    claim
}

#[test]
fn auth_hosts_refuse_every_request_in_the_oauth_shape() {
    let gh = with_auth_host(github(), "github.com");
    let state = intercept_state(gh.clone());
    let src = Src { home: intercept_home(&gh), access: None };
    for extra in ["".to_string(), format!("Authorization: token {GH}\r\n"), format!("Authorization: Bearer {GH}\r\n")] {
        let o = post_to(&state, &src, "github.com", "/v1/oauth/token", &extra);
        let r = refused(&o, "`github.com` is an auth host of the `github` claim");
        assert_eq!((r.status, r.todo.as_deref()), (400, Some("devsandbox login github")), "{extra}");
        assert_eq!(o.context.shape, Some(Shape::Oauth {}), "{extra}");
        assert_eq!((o.context.phantom, o.context.credential.as_deref()), (None, None), "{extra}");
        let (_, body) = r.body(o.context.shape.as_ref());
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "unauthorized_client");
        assert!(body["error_description"].as_str().unwrap().contains("(devsandbox login github)"), "{body}");
    }
    for (extra, marker) in [
        (format!("Authorization: token {FOREIGN}\r\n"), Phantom::Foreign),
        (bearer(OWN), Phantom::OtherClaim),
    ] {
        let o = post_to(&state, &src, "github.com", "/v1/oauth/token", &extra);
        let r = refused(&o, "phantom");
        assert_eq!((r.status, r.verdict), (400, "leak"), "{extra}");
        assert_eq!((o.context.phantom, o.context.shape.clone()), (Some(marker), Some(Shape::Oauth {})), "{extra}");
    }
    let o = through(&state, &src, "github.com", 443, "/o/r/info/refs?service=git-upload-pack", "");
    assert_eq!(o.context.shape, Some(Shape::Oauth {}), "an auth host's refusal is OAuth's, git's request too");
    refused(&through(&state, &src, "github.com", 443, "/a/../b", ""), "an auth host");

    assert!(matches!(through(&state, &src, "api.github.com", 443, "/user", "").action, Action::Uninjected { private: false }));
    injected(&through(&state, &src, "api.github.com", 443, "/user", &format!("Authorization: token {GH}\r\n")));
}

#[test]
fn an_auth_hosts_pass_routes_go_uninjected_and_only_without_the_phantom() {
    let mut gh = with_auth_host(github(), "github.com");
    gh.pinned.upstreams.iter_mut().find(|u| u.host == "github.com").unwrap().pass =
        vec![claim::Route::parse("GET /v1/oauth/hello").unwrap()];
    let state = intercept_state(gh.clone());
    let src = Src { home: intercept_home(&gh), access: None };
    for extra in ["", "Authorization: Bearer sk-ant-users-own\r\n"] {
        let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", extra);
        assert!(matches!(o.action, Action::Uninjected { private: false }), "{extra}: {:?}", o.action);
        assert_eq!((o.context.phantom, o.context.credential.as_deref()), (None, None));
    }
    assert!(matches!(through(&state, &src, "github.com", 443, "/v1/oauth/hello", "Content-Length: 0\r\n").action, Action::Uninjected { .. }));
    for (path, extra) in [
        ("/v1/oauth/hello?code=c", ""),
        ("/v1/oauth/hello?", ""),
        ("/v1/oauth/hello", "Content-Length: 5\r\n"),
        ("/v1/oauth/hello", "Transfer-Encoding: chunked\r\n"),
    ] {
        let o = through(&state, &src, "github.com", 443, path, extra);
        let r = refused(&o, "is an auth host");
        assert_eq!((r.status, o.context.shape.clone()), (400, Some(Shape::Oauth {})), "{path} {extra}");
    }

    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", &format!("Authorization: token {GH}\r\n"));
    let r = refused(&o, "phantom was sent to `github.com`, an auth host");
    assert_eq!((r.status, r.verdict, o.context.phantom), (400, "leak", Some(Phantom::Own)));
    assert_eq!(o.context.shape, Some(Shape::Oauth {}));
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", &format!("Authorization: token {FOREIGN}\r\n"));
    assert_eq!((refused(&o, "phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    let real = jwt::tests::token(serde_json::json!({ "sub": "user-1" }), "cmVhbHNpZ25hdHVyZQ");
    let wrapped = |marker: &str| format!("Authorization: token {}\r\n", jwt::phantom(&real, marker, 1000, 3600).unwrap());
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", &wrapped(GH));
    let r = refused(&o, "phantom was sent to `github.com`, an auth host");
    assert_eq!((r.status, r.verdict, o.context.phantom), (400, "leak", Some(Phantom::Own)), "a JWT phantom");
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", &wrapped(FOREIGN));
    assert_eq!((refused(&o, "phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/hello", &format!("Authorization: token {real}\r\n"));
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a real JWT: {:?}", o.action);

    for (method, path) in [("POST", "/v1/oauth/hello"), ("GET", "/v1/oauth/hello/x"), ("GET", "/v1/oauth/token")] {
        let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: github.com\r\n\r\n").as_bytes()).unwrap();
        let header = ProxyHeader::Intercept { host: "github.com".into(), port: 443 };
        let o = decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &state, &src);
        refused(&o, "is an auth host");
    }
    let o = through(&state, &src, "github.com", 443, "/v1/oauth/../oauth/hello", "");
    assert_eq!(refused(&o, "").status, 400);
    assert!(!matches!(o.action, Action::Uninjected { .. }));
}

const CLAUDE_PHANTOM: &str = "sk-ant-oat01-dsbx_own";

struct Logins(Home, Option<Access>);

impl Sources for Logins {
    fn home(&self) -> Result<Home> {
        Ok(self.0.clone())
    }
    fn access(&self, _: &Instance, kind: &str) -> Result<Option<Access>> {
        assert_eq!(kind, "anthropic");
        Ok(self.1.clone())
    }
}

fn anthropic_state() -> State {
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    let mut state = State::default();
    state.instances.insert("web-1".into(), instance("web-1", claims(&[claim], &[CLAUDE_PHANTOM])));
    state
}

fn claude(profiles: Option<Vec<String>>) -> Entry {
    Entry::new("anthropic", profiles)
}

fn exchange_at(state: &State, src: &dyn Sources, method: &str, host: &str, path: &str, extra: &str) -> Outcome {
    let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, state, src)
}

#[track_caller]
fn exchanged(o: &Outcome) -> &Exchange {
    match &o.action {
        Action::Exchange(x) => x,
        other => panic!("want the exchange, got {other:?}"),
    }
}

#[test]
fn a_brokered_claims_token_endpoint_is_the_exchange_with_its_target_resolved() {
    let state = anthropic_state();
    let shipped = crate::credentials::builtin::by_kind("anthropic").unwrap();
    let token = |src: &Logins| exchange_at(&state, src, "POST", "platform.claude.com", "/v1/oauth/token", "Content-Length: 2\r\n");

    let existing = Logins(Home::from([("claude".to_string(), claude(Some(vec!["work".into()])))]), None);
    let o = token(&existing);
    let x = exchanged(&o);
    assert_eq!((x.credential.as_str(), x.refresh.as_deref(), x.expect, &x.profiles), ("claude", Some("claude"), home::Expect::Replace, &None));
    assert_eq!(x.brokered, shipped.pinned.brokered.clone().unwrap());
    assert_eq!(x.endpoint, claim::Endpoint::Token);
    assert_eq!(x.builtin.as_deref(), Some(shipped.canonical().as_str()));
    assert_eq!((x.phantom.as_str(), x.sandbox.as_str()), (CLAUDE_PHANTOM, "web"));
    assert!(x.note.as_deref().is_some_and(|n| n.contains("only in Claude Code")), "{:?}", x.note);
    assert_eq!((o.context.credential.as_deref(), o.context.scope.as_deref()), (Some("claude"), Some("login")));
    assert_eq!(o.context.shape, Some(Shape::Oauth {}));

    let new = Logins(Home::new(), None);
    let o = token(&new);
    let x = exchanged(&o);
    assert_eq!((x.credential.as_str(), x.refresh.as_deref(), x.expect, &x.profiles), ("anthropic", None, home::Expect::New, &Some(vec!["work".to_string()])));
    let named = Logins(Home::new(), Some(Access { credential: Some("claude-work".into()), ..Access::default() }));
    assert_eq!(exchanged(&token(&named)).credential, "claude-work");
    let mut no_profile = anthropic_state();
    no_profile.instances.get_mut("web-1").unwrap().profile = None;
    let o = exchange_at(&no_profile, &new, "POST", "platform.claude.com", "/v1/oauth/token", "");
    assert_eq!(exchanged(&o).profiles, None);

    let other_kind = Logins(Home::from([("anthropic".to_string(), Entry::new("sentry", None))]), None);
    let o = token(&other_kind);
    let r = refused(&o, "a `anthropic` login or refresh is for credential `anthropic`, which is a `sentry` credential: or name another in `access.anthropic.credential`");
    assert_eq!((r.credential.as_deref(), o.context.shape.clone()), (Some("anthropic"), Some(Shape::Oauth {})));
    let ungranted = Logins(Home::from([("anthropic".to_string(), claude(Some(vec!["personal".into()])))]), None);
    let o = token(&ungranted);
    let x = exchanged(&o);
    assert_eq!((x.credential.as_str(), x.refresh.as_deref(), x.expect, &x.profiles), ("anthropic@work", None, home::Expect::Add, &None), "exists, not granted: `work`'s secret added");
    let o = exchange_at(&no_profile, &ungranted, "POST", "platform.claude.com", "/v1/oauth/token", "");
    refused(&o, "exists and isn't granted to instances without a profile: grant it (`profiles` of [anthropic] in credentials.toml)");
    let both = Logins(Home::from([("a".to_string(), claude(None)), ("b".to_string(), claude(None))]), None);
    let o = token(&both);
    refused(&o, "name one in `access.anthropic.credential`");
    assert_eq!(o.context.shape, Some(Shape::Oauth {}));
    let named_other = Logins(Home::from([("gh".to_string(), Entry::new("github", None))]), Some(Access { credential: Some("gh".into()), ..Access::default() }));
    refused(&token(&named_other), "a `github` credential");
}

#[test]
fn an_exchange_refreshes_what_its_profile_resolves_and_logs_into_the_secret_only_it_uses() {
    let mut state = anthropic_state();
    state.instances.get_mut("web-1").unwrap().profile = Some("personal".into());
    let token = |state: &State, src: &Stored| exchanged(&exchange_at(state, src, "POST", "platform.claude.com", "/v1/oauth/token", "")).clone_targets();
    let stored = |home: Home| Stored(Logins(home, None), Ok(None));

    let shared = || Home::from([("claude".to_string(), claude(None))]);
    assert_eq!(
        token(&state, &stored(shared())),
        ("claude".into(), Some("claude".into()), home::Expect::Replace, Some("nothing stored".into())),
        "a single-profile host: the shared secret granted to all is replaced in place"
    );
    let beside = |profile: Option<&str>| {
        let mut beside = anthropic_state();
        let web = state.instances["web-1"].clone();
        beside.instances.insert("web-1".into(), web.clone());
        beside.instances.insert("web-2".into(), Instance { instance_id: "web-2".into(), profile: profile.map(String::from), ..web });
        beside
    };
    assert_eq!(
        token(&beside(Some("work")), &stored(shared())),
        ("claude@personal".into(), Some("claude".into()), home::Expect::Add, None),
        "`work` uses the shared secret too: `personal`'s added, the refresh renews the shared one"
    );
    assert_eq!(
        token(&beside(None), &stored(shared())),
        ("claude@personal".into(), Some("claude".into()), home::Expect::Add, None),
        "a profile-less instance uses the shared secret too"
    );
    let mut work_owns = claude(None);
    work_owns.for_.insert("work".into(), Default::default());
    assert_eq!(
        token(&beside(Some("work")), &stored(Home::from([("claude".to_string(), work_owns)]))),
        ("claude".into(), Some("claude".into()), home::Expect::Replace, Some("nothing stored".into())),
        "`work` holds its own: only `personal` uses the shared secret"
    );
    let mut own = claude(None);
    own.for_.insert("personal".into(), Default::default());
    let own = Home::from([("claude".to_string(), own)]);
    assert_eq!(
        token(&state, &stored(own)),
        ("claude@personal".into(), Some("claude@personal".into()), home::Expect::Replace, Some("nothing stored".into()))
    );
    let mut work = anthropic_state();
    work.instances.get_mut("web-1").unwrap().profile = Some("work".into());
    let single = Home::from([("claude".to_string(), claude(Some(vec!["work".into()])))]);
    assert_eq!(token(&work, &stored(single.clone())), ("claude".into(), Some("claude".into()), home::Expect::Replace, Some("nothing stored".into())), "only `work` uses it");
    assert_eq!(token(&state, &stored(single)), ("anthropic".into(), None, home::Expect::New, None), "not granted, not the kind's name: a new credential");
    let kinds = Home::from([("anthropic".to_string(), claude(Some(vec!["work".into()])))]);
    assert_eq!(token(&state, &stored(kinds)), ("anthropic@personal".into(), None, home::Expect::Add, None), "not granted to `personal`: nothing to refresh");
    let mut bare = anthropic_state();
    bare.instances.get_mut("web-1").unwrap().profile = None;
    assert_eq!(token(&bare, &stored(shared())), ("claude".into(), Some("claude".into()), home::Expect::Replace, Some("nothing stored".into())), "profile-less: today's");
}

struct Declaring(Stored, Vec<String>);

impl Sources for Declaring {
    fn home(&self) -> Result<Home> {
        self.0.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.0.access(inst, kind)
    }
    fn declared_profiles(&self, _: &Instance) -> Vec<String> {
        self.1.clone()
    }
    fn secret(&self, name: &str) -> Result<Option<Record>> {
        self.0.secret(name)
    }
}

#[test]
fn a_profile_the_config_declares_or_one_picked_before_keeps_the_shared_secret_from_a_login_on_another() {
    let mut state = anthropic_state();
    state.instances.get_mut("web-1").unwrap().profile = Some("personal".into());
    let shared = || Stored(Logins(Home::from([("claude".to_string(), claude(None))]), None), Ok(None));
    let token = |state: &State, src: &dyn Sources| {
        exchanged(&exchange_at(state, src, "POST", "platform.claude.com", "/v1/oauth/token", "")).clone_targets()
    };
    let replaced = ("claude".to_string(), Some("claude".to_string()), home::Expect::Replace, Some("nothing stored".to_string()));
    let added = ("claude@personal".to_string(), Some("claude".to_string()), home::Expect::Add, None);

    assert_eq!(token(&state, &shared()), replaced, "nothing says another profile exists");
    let declared = Declaring(shared(), vec!["personal".into(), "work".into()]);
    assert_eq!(token(&state, &declared), added, "the config declares `work`, with no instance of it here");
    assert_eq!(token(&state, &Declaring(shared(), vec!["personal".into()])), replaced);

    state.last_profile.insert("proj".into(), std::collections::BTreeMap::from([("api".to_string(), "work".to_string())]));
    assert_eq!(token(&state, &shared()), added, "`work` was picked for a sandbox before");
}

impl Exchange {
    fn clone_targets(&self) -> (String, Option<String>, home::Expect, Option<String>) {
        (self.credential.clone(), self.refresh.clone(), self.expect, self.replaces.clone())
    }
}

struct Stored(Logins, Result<Option<Record>, String>);

impl Sources for Stored {
    fn home(&self) -> Result<Home> {
        self.0.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.0.access(inst, kind)
    }
    fn secret(&self, name: &str) -> Result<Option<Record>> {
        assert!(name == "claude" || name == "claude@personal", "{name}");
        self.1.clone().map_err(|e| anyhow::anyhow!(e))
    }
}

#[test]
fn an_exchange_onto_a_credential_says_what_its_store_holds() {
    let state = anthropic_state();
    let replaces = |src: &Stored| {
        exchanged(&exchange_at(&state, src, "POST", "platform.claude.com", "/v1/oauth/token", "")).replaces.clone()
    };
    let at = Instance::now() + 365 * 86_400;
    let entry = Entry { expires_at: Some(crate::inbox::rfc3339(at)), ..claude(Some(vec!["work".into()])) };
    let existing = || Logins(Home::from([("claude".to_string(), entry.clone())]), None);
    let pasted = Record::token(crate::credentials::store::Secret::new("sk-ant-oat01-x".into()));
    let says = format!("a pasted token, expires {}", crate::inbox::rfc3339(at));
    assert_eq!(replaces(&Stored(existing(), Ok(Some(pasted)))), Some(says));
    assert_eq!(replaces(&Stored(existing(), Ok(None))).as_deref(), Some("nothing stored"));
    let unread = replaces(&Stored(existing(), Err("mode 0644".into())));
    assert_eq!(unread.as_deref(), Some("unknown (cannot read the store: mode 0644)"));
    let o = exchange_at(&state, &Stored(Logins(Home::new(), None), Ok(None)), "POST", "platform.claude.com", "/v1/oauth/token", "");
    assert_eq!(exchanged(&o).replaces, None, "a new credential replaces nothing");
}

#[test]
fn an_exchange_runs_on_the_approved_copy_and_an_unshipped_version_needs_its_record() {
    let mut state = anthropic_state();
    let mut older = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    older.pinned.scopes.remove("client.read");
    let rec = &mut state.instances.get_mut("web-1").unwrap().claims[0];
    (rec.version, rec.claim) = (older.version(), older.canonical());
    let token = |src: &Logins| exchange_at(&state, src, "POST", "platform.claude.com", "/v1/oauth/token", "");
    let o = token(&Logins(Home::new(), None));
    let r = refused(&o, "runs version");
    assert_eq!((r.todo.as_deref(), o.context.shape.clone()), (Some("devsandbox rebuild web-1"), Some(Shape::Oauth {})));

    let mut entry = claude(None);
    entry.approve(Version::of(&older));
    let x = exchanged(&token(&Logins(Home::from([("claude".to_string(), entry.clone())]), None))).builtin.clone();
    assert_eq!(x, None, "an older built-in's copy is recorded already; nothing new to record");

    let mut moved = older.clone();
    moved.pinned.brokered.as_mut().unwrap().token = "https://platform.claude.com/v2/oauth/token".into();
    entry.approved[0].claim = moved.canonical();
    refused(&token(&Logins(Home::from([("claude".to_string(), entry)]), None)), "no login endpoint the approved `anthropic` claim brokers");
}

#[test]
fn everything_else_on_a_brokered_claims_auth_hosts_is_still_refused() {
    let state = anthropic_state();
    let src = Logins(Home::from([("claude".to_string(), claude(None))]), None);
    for (method, host, path) in [
        ("GET", "platform.claude.com", "/v1/oauth/token"),
        ("POST", "platform.claude.com", "/v1/oauth/token?x=1"),
        ("POST", "platform.claude.com", "/v1/oauth/token?"),
        ("POST", "platform.claude.com", "/v1/oauth/token/"),
        ("POST", "platform.claude.com", "/v1/oauth/token/revoke"),
        ("POST", "platform.claude.com", "/v1/oauth//token"),
        ("POST", "claude.ai", "/v1/oauth/token"),
        ("POST", "claude.com", "/v1/oauth/token"),
    ] {
        let o = exchange_at(&state, &src, method, host, path, "");
        let r = refused(&o, "is an auth host of the `anthropic` claim");
        assert_eq!((r.status, o.context.shape.clone()), (400, Some(Shape::Oauth {})), "{method} {host}{path}");
    }
    let foreign = format!("Authorization: Bearer {FOREIGN}\r\n");
    let mut with_other = anthropic_state();
    with_other.instances.insert("other".into(), instance("other", claims(&[sentry()], &[FOREIGN])));
    let o = exchange_at(&with_other, &src, "POST", "platform.claude.com", "/v1/oauth/token", &foreign);
    assert_eq!(refused(&o, "phantom").verdict, "leak", "the leak check comes first");
}

#[test]
fn other_deny_refuses_unscoped_routes_in_the_claims_shape() {
    let mut deny = sentry();
    deny.pinned.other = claim::Other::Deny;
    let mut c = Case::new();
    c.state = state_with(deny.clone());
    c.src.home = home_with(&deny);
    let o = c.get("/api/0/unknown/", &bearer(OWN));
    let r = refused(
        &o,
        "`GET /api/0/unknown/` is in no scope of the `sentry` claim (scope `other`), and the claim denies every route it doesn't name",
    );
    assert_eq!((r.status, r.credential.as_deref()), (403, Some("sentry-work")));
    assert_eq!(o.context.shape, Some(Shape::Json { field: "detail".into() }));
    assert_eq!(o.context.scope.as_deref(), Some("other"));
    injected(&c.get("/api/0/", &bearer(OWN)));
    assert!(matches!(c.get("/api/0/unknown/", "").action, Action::Uninjected { private: false }), "no phantom: uninjected");
    asked(&Case::new().get("/api/0/unknown/", &bearer(OWN)), "other", None);

    let mut c = Case::new();
    c.src.home.get_mut("sentry-work").unwrap().approved[0].claim = deny.canonical();
    refused(&c.get("/api/0/unknown/", &bearer(OWN)), "denies every route it doesn't name");

    let state = fenced_state();
    let delete = serde_json::json!({ "query": "mutation { deleteRepository(input: {}) { a } }" });
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    open.pinned.other = claim::Other::Deny;
    let mut src = gql_src(None);
    src.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    let o = gql(&state, &src, delete);
    refused(&o, "`graphql mutation deleteRepository` is in no scope of the `github` claim (scope `other`), and the claim denies");
    assert_eq!(o.context.scope.as_deref(), Some("other"));
}

pub(crate) fn fenced_state() -> State {
    let mut state = intercept_state(crate::credentials::home::tests::github());
    state.instances.get_mut("web-1").unwrap().github_repos = vec!["o/r".into()];
    state
}

pub(crate) fn fenced_src(access: Option<Access>) -> Src {
    Src { home: intercept_home(&crate::credentials::home::tests::github()), access }
}

pub(crate) fn git_basic(p: &str) -> String {
    let b = String::from_utf8(redact::basic_auth(b"x-access-token", p.as_bytes())).unwrap();
    format!("Authorization: Basic {b}\r\n")
}

fn fenced(src: &Src, method: &str, host: &str, path: &str, extra: &str) -> Outcome {
    let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    let body = pull_body(method, path);
    let push = (method == "POST" && path.ends_with("/git-receive-pack")).then_some(&[][..]);
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: body.as_ref(), push, revocation: false }, &fenced_state(), src)
}

fn pull_body(method: &str, path: &str) -> Option<serde_json::Value> {
    (method == "POST" && path.ends_with("/pulls")).then(|| serde_json::json!({}))
}

const UPLOAD_REFS: &str = "/o/r.git/info/refs?service=git-upload-pack";

#[test]
fn fence_admits_its_repos_with_either_slot() {
    let src = fenced_src(None);
    let o = fenced(&src, "GET", "github.com", UPLOAD_REFS, &git_basic(GH));
    let i = injected(&o);
    assert_eq!(i.slot, Slot::Basic { username: "x-access-token".into() });
    assert_eq!((o.context.scope.as_deref(), o.context.outside.as_deref()), (Some("repo.read"), None));
    assert_eq!(o.context.shape, Some(Shape::Git {}), "git's shape for smart HTTP");
    injected(&fenced(&src, "GET", "github.com", "/O/R.wiki.git/info/refs?service=git-upload-pack", &git_basic(GH)));
    injected(&fenced(&src, "POST", "github.com", "/o/r.git/git-upload-pack", &git_basic(GH)));
    let o = fenced(&src, "POST", "api.github.com", "/repos/o/R/pulls", &format!("Authorization: token {GH}\r\n"));
    assert_eq!(injected(&o).slot, Slot::Header { name: "authorization".into(), format: "token {token}".into() });
    assert_eq!(o.context.shape, Some(Shape::Json { field: "message".into() }));
}

#[test]
fn outside_the_fence_reads_go_stripped_and_writes_are_refused() {
    let src = fenced_src(None);
    let o = fenced(&src, "GET", "github.com", "/x/y.git/info/refs?service=git-upload-pack", &git_basic(GH));
    assert!(
        matches!(&o.action, Action::Outside { slot: Slot::Basic { .. }, private: false }),
        "{:?}",
        o.action
    );
    assert_eq!(o.context.outside.as_deref(), Some("x/y"));
    assert!(matches!(fenced(&src, "POST", "github.com", "/x/y/git-upload-pack", &git_basic(GH)).action, Action::Outside { .. }));
    let token = format!("Authorization: token {GH}\r\n");
    assert!(matches!(fenced(&src, "GET", "api.github.com", "/repos/x/y", &token).action, Action::Outside { .. }));

    for (method, host, path) in [
        ("POST", "api.github.com", "/repos/x/y/pulls"),
        ("GET", "github.com", "/x/y.git/info/refs?service=git-receive-pack"),
        ("POST", "github.com", "/x/y.git/git-receive-pack"),
    ] {
        let auth = if host == "github.com" { git_basic(GH) } else { token.clone() };
        let o = fenced(&src, method, host, path, &auth);
        let r = refused(&o, "`x/y` is outside the instance's repo fence: no credential writes to it");
        assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"), "{path}");
    }
    refused(&fenced(&src, "GET", "api.github.com", "/repos/x/y/keys", &token), "a `never` route");
}

#[test]
fn review_comment_replies_and_edits_are_pr_writes_in_the_fence() {
    let src = fenced_src(None);
    let token = format!("Authorization: token {GH}\r\n");
    for (method, path) in [
        ("POST", "/pulls/12/comments/34/replies"),
        ("PATCH", "/pulls/comments/34"),
        ("DELETE", "/pulls/comments/34"),
    ] {
        let o = fenced(&src, method, "api.github.com", &format!("/repos/o/r{path}"), &token);
        assert_eq!(o.context.scope.as_deref(), Some("pr.write"), "{method} {path}");
        injected(&o);
        refused(
            &fenced(&src, method, "api.github.com", &format!("/repos/x/y{path}"), &token),
            "`x/y` is outside the instance's repo fence: no credential writes to it",
        );
    }
}

#[test]
fn config_repos_widen_the_fence() {
    let src = fenced_src(Some(Access { repos: vec!["X/Y.git".into(), "https://github.com/a/b".into(), "junk".into()], ..Access::default() }));
    injected(&fenced(&src, "POST", "github.com", "/x/y.git/git-receive-pack", &git_basic(GH)));
    injected(&fenced(&src, "GET", "github.com", "/a/b/info/refs?service=git-upload-pack", &git_basic(GH)));
    injected(&fenced(&src, "GET", "github.com", UPLOAD_REFS, &git_basic(GH)));
    assert_eq!(
        fence_of(&fenced_state().instances["web-1"], &src.access.clone().unwrap()),
        ["a/b", "o/r", "x/y"].map(String::from).into()
    );
}

#[test]
fn a_push_in_the_fence_still_needs_its_scope() {
    let src = fenced_src(Some(Access { scopes: vec!["repo.read".into()], ..Access::default() }));
    injected(&fenced(&src, "GET", "github.com", UPLOAD_REFS, &git_basic(GH)));
    let o = fenced(&src, "GET", "github.com", "/o/r.git/info/refs?service=git-receive-pack", &git_basic(GH));
    let r = refused(&o, "scope `git.push` isn't in `access.github.scopes`");
    assert_eq!(r.scope.as_deref(), Some("git.push"));
    assert_eq!(o.context.shape, Some(Shape::Git {}));
}

pub(crate) const LFS_PORT: u16 = 29005;

pub(crate) fn with_lfs(inst: &mut Instance) {
    inst.intercept = Some(crate::credentials::instance::Intercept {
        port: 29003,
        hosts: vec!["api.github.com".into()],
        caches: Vec::new(),
        git: None,
        lfs: Some(LFS_PORT),
        proxy_env: Vec::new(),
        bundle: "/b".into(),
        installed: None,
        secret: None,
    });
}

fn batch(state: &State, src: &Src, path: &str, op: Option<route::LfsOp>) -> Outcome {
    let head = parse_head(format!("POST {path} HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: 2\r\n\r\n", git_basic(GH)).as_bytes())
        .unwrap();
    let header = ProxyHeader::Intercept { host: "github.com".into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: op, graphql: None, body: None, push: None, revocation: false }, state, src)
}

#[test]
fn lfs_batches_read_or_write_by_their_operation() {
    use route::LfsOp::{Download, Upload};
    let mut state = fenced_state();
    with_lfs(state.instances.get_mut("web-1").unwrap());
    let src = fenced_src(None);
    let inside = "/o/r.git/info/lfs/objects/batch";
    let o = batch(&state, &src, inside, Some(Download));
    assert_eq!((injected(&o).lfs, o.context.scope.as_deref()), (Some(LFS_PORT), Some("repo.read")));
    let o = batch(&state, &src, inside, Some(Upload));
    assert_eq!((injected(&o).lfs, o.context.scope.as_deref()), (Some(LFS_PORT), Some("git.push")));
    let read_only = fenced_src(Some(Access { scopes: vec!["repo.read".into()], ..Access::default() }));
    injected(&batch(&state, &read_only, inside, Some(Download)));
    let r = refused(&batch(&state, &read_only, inside, Some(Upload)), "scope `git.push` isn't in `access.github.scopes`");
    assert_eq!(r.scope.as_deref(), Some("git.push"));

    let outside = "/x/y.git/info/lfs/objects/batch";
    let o = batch(&state, &src, outside, Some(Download));
    assert!(matches!(o.action, Action::Outside { .. }), "{:?}", o.action);
    refused(&batch(&state, &src, outside, Some(Upload)), "`x/y` is outside the instance's repo fence: no credential writes");
    refused(&batch(&state, &src, outside, None), "no credential writes");

    let o = batch(&fenced_state(), &src, inside, Some(Download));
    refused(&o, "an LFS batch through the `github` claim needs the sandbox's LFS listener to keep its actions' credentials, and the instance was recorded without one: rebuild it");
    let o = batch(&fenced_state(), &src, outside, Some(Download));
    assert!(matches!(o.action, Action::Outside { .. }), "outside the fence it carries no credential: {:?}", o.action);
    let mut plain = crate::credentials::home::tests::github();
    plain.pinned.lfs = None;
    let mut home = fenced_src(None).home;
    home.get_mut("github-work").unwrap().approved[0].claim = plain.canonical();
    let o = batch(&state, &Src { home, access: None }, inside, Some(Upload));
    assert_eq!((injected(&o).lfs, o.context.scope.as_deref()), (None, Some("repo.read")));
}

#[test]
fn lfs_locks_list_as_reads_and_verify_as_writes() {
    let src = fenced_src(None);
    let o = fenced(&src, "GET", "github.com", "/o/r.git/info/lfs/locks?path=a", &git_basic(GH));
    assert_eq!((injected(&o).lfs, o.context.scope.as_deref()), (None, Some("repo.read")));
    for path in ["/o/r.git/info/lfs/locks/verify", "/o/r.git/info/lfs/locks", "/o/r.git/info/lfs/locks/12/unlock"] {
        assert_eq!(fenced(&src, "POST", "github.com", path, &git_basic(GH)).context.scope.as_deref(), Some("git.push"), "{path}");
    }
    assert!(matches!(fenced(&src, "GET", "github.com", "/x/y.git/info/lfs/locks", &git_basic(GH)).action, Action::Outside { .. }));
    refused(&fenced(&src, "POST", "github.com", "/x/y.git/info/lfs/locks/verify", &git_basic(GH)), "no credential writes");
}

#[test]
fn repo_less_and_unplaced_routes() {
    let token = format!("Authorization: token {GH}\r\n");
    let o = fenced(&fenced_src(None), "GET", "api.github.com", "/user", &token);
    assert_eq!(o.context.outside, None);
    injected(&o);
    let ask = fenced_src(Some(Access { ask: vec!["user.read".into(), "repo.read".into()], ..Access::default() }));
    refused(&fenced(&ask, "GET", "api.github.com", "/user", &token), "names no repo, so it's never asked");
    asked(&fenced(&ask, "GET", "api.github.com", "/repos/O/R", &token), "repo.read", Some("o/r"));
    asked(&fenced(&ask, "GET", "github.com", UPLOAD_REFS, &git_basic(GH)), "repo.read", Some("o/r"));

    let mut body = crate::credentials::home::tests::github();
    let pulls = claim::Route::parse("POST /repos/{repo}/pulls").unwrap();
    body.pinned.fence.insert(pulls, vec!["{repo}".into(), "head".into()]);
    let mut src = fenced_src(None);
    src.home.get_mut("github-work").unwrap().approved[0].claim = body.canonical();
    let o = fenced(&src, "POST", "api.github.com", "/repos/o/r/pulls", &token);
    refused(&o, "`POST /repos/o/r/pulls` names its repo by `head`, which the broker can't resolve yet");
    let o = fenced(&fenced_src(None), "GET", "api.github.com", "/repos/o/r/hooks", &token);
    refused(&o, "`GET /repos/o/r/hooks` is in no scope of the `github` claim (scope `other`), and a repo-fenced claim never asks for one");
    assert_eq!(o.context.scope.as_deref(), Some("other"));
    let o = fenced(&fenced_src(None), "GET", "api.github.com", "/repos/o/r/contents/a%2F..%2Fb", &token);
    assert_eq!(refused(&o, "dot-segment past the repo").status, 400);
    for path in ["/users/alice%2Fevents", "/users/alice%2freceived_events", "/gists/abc%2Fcomments", "/users/a%5Cb"] {
        let o = fenced(&fenced_src(None), "GET", "api.github.com", path, &token);
        assert_eq!(refused(&o, "an encoded `/` or `\\`").status, 400, "{path}");
    }
    injected(&fenced(&fenced_src(None), "GET", "api.github.com", "/users/alice", &token));
}

#[test]
fn a_fork_goes_only_into_the_credentials_own_account() {
    let src = gql_src(None);
    let fork = |path: &str, body: Option<serde_json::Value>| rest(&src, "POST", path, body);
    for body in [
        serde_json::json!({}),
        serde_json::json!({ "organization": null }),
        serde_json::json!({ "name": "x", "default_branch_only": true }),
    ] {
        let o = fork("/repos/o/r/forks", Some(body.clone()));
        injected(&o);
        assert_eq!((o.context.scope.as_deref(), o.context.outside.as_deref()), (Some("git.push"), None), "{body}");
    }
    let r = refused(&fork("/repos/o/r/forks", Some(serde_json::json!({ "organization": "acme" }))), "forks into the organization `acme`");
    assert_eq!(r.status, 403);
    for (bad, why) in [
        (serde_json::json!([]), "a fork's body that isn't a JSON object"),
        (serde_json::json!({ "organization": 7 }), "a fork's `organization` that isn't a string"),
    ] {
        assert_eq!(refused(&fork("/repos/o/r/forks", Some(bad)), why).status, 400, "{why}");
    }
    assert_eq!(refused(&fork("/repos/o/r/forks", None), "its body unread").status, 500);
    let r = refused(&fork("/repos/x/y/forks", Some(serde_json::json!({}))), "`x/y` is outside the instance's repo fence: no credential writes to it");
    assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"));
}

#[test]
fn a_compare_against_another_fork_is_refused() {
    let token = format!("Authorization: token {GH}\r\n");
    for basehead in ["main...alice:main", "main...alice:repo:main", "a..b%3Ac", "alice%3amain...main"] {
        let o = fenced(&fenced_src(None), "GET", "api.github.com", &format!("/repos/o/r/compare/{basehead}"), &token);
        refused(&o, "compares against another fork of the repo's network");
    }
    for basehead in ["v1.2.2...HEAD", "main...feature", "a..b"] {
        injected(&fenced(&fenced_src(None), "GET", "api.github.com", &format!("/repos/o/r/compare/{basehead}"), &token));
    }
}

fn acme() -> Option<Access> {
    Some(Access { repos: vec!["acme/lib".into()], ..Access::default() })
}

#[test]
fn a_pull_requests_head_names_the_repos_or_a_fence_owners_fork() {
    let src = gql_src(acme());
    let create = |body: serde_json::Value| rest(&src, "POST", "/repos/o/r/pulls", Some(body));
    for head in ["b", "o:b", "O:b", "acme:b", "ACME:feature:x"] {
        injected(&create(serde_json::json!({ "head": head, "base": "main" })));
    }
    for head in ["alice:b", ":b", "o/r:b"] {
        let r = refused(&create(serde_json::json!({ "head": head, "base": "main" })), &format!("the pull request's `head` `{head}` names a branch of"));
        assert_eq!(r.status, 403, "{head}");
    }
    injected(&create(serde_json::json!({ "head": "b", "head_repo": "Acme/Lib" })));
    injected(&create(serde_json::json!({ "head": "b", "head_repo": "o/r" })));
    let r = refused(&create(serde_json::json!({ "head": "b", "head_repo": "alice/r" })), "the pull request's `head_repo` names `alice/r`, outside the instance's repo fence");
    assert_eq!(r.todo.as_deref(), Some("add `alice/r` to `access.github.repos` in the sandbox's config"));
    for (bad, why) in [
        (serde_json::json!([]), "a pull request's body that isn't a JSON object"),
        (serde_json::json!({ "head": 7 }), "a pull request's `head` that isn't a string"),
        (serde_json::json!({ "head": null }), "a pull request's `head` that isn't a string"),
        (serde_json::json!({ "head_repo": ["o/r"] }), "a pull request's `head_repo` that isn't a string"),
        (serde_json::json!({ "head_repo": "r" }), "the pull request's `head_repo` holds `r`, not an `owner/name`"),
    ] {
        assert_eq!(refused(&create(bad), why).status, 400, "{why}");
    }
    assert_eq!(refused(&rest(&src, "POST", "/repos/o/r/pulls", None), "its body unread").status, 500);
    refused(&rest(&gql_src(None), "POST", "/repos/o/r/pulls", Some(serde_json::json!({ "head": "acme:b" }))), "names a branch of `acme`'s fork");

    use github::tests::{Fake, repo};
    let src = Resolving { src: fenced_src(None), fake: Fake::default().with(repo(42, "N/R"), &["o/r", "n/r"]) };
    let o = rest(&src, "POST", "/repos/o/r/pulls", Some(serde_json::json!({ "head": "n:b" })));
    assert_eq!(injected(&o).path.as_deref(), Some("/repos/N/R/pulls"));
}

#[test]
fn a_graphql_pull_requests_head_names_the_repos_or_a_fence_owners_fork() {
    let state = fenced_state();
    let src = gql_src(acme());
    let pr = |input: serde_json::Value| gql(&state, &src, serde_json::json!({ "query": CREATE_PR, "variables": { "input": input } }));
    for head in ["b", "o:b", "acme:b"] {
        injected(&pr(serde_json::json!({ "repositoryId": "R_42", "headRefName": head })));
    }
    let o = pr(serde_json::json!({ "repositoryId": "R_42", "headRefName": "alice:b" }));
    assert_eq!(refused(&o, "`createPullRequest`'s `input.headRefName` `alice:b` names a branch of `alice`'s fork").status, 403);
    let o = pr(serde_json::json!({ "repositoryId": "R_42", "headRepositoryId": "R_42", "headRefName": "alice:b" }));
    refused(&o, "names a branch of `alice`'s fork");
    assert_eq!(refused(&pr(serde_json::json!({ "repositoryId": "R_42", "headRefName": 7 })), "isn't a string").status, 400);

    let literal = |head: &str| serde_json::json!({ "query": format!("mutation {{ createPullRequest(input: {{repositoryId: \"R_42\", headRefName: \"{head}\"}}) {{ x }} }}") });
    injected(&gql(&state, &src, literal("o:b")));
    refused(&gql(&state, &src, literal("alice:b")), "names a branch of `alice`'s fork");
    let var = |head: &str| serde_json::json!({ "query": "mutation($h: String!) { createPullRequest(input: {repositoryId: \"R_42\", headRefName: $h}) { x } }", "variables": { "h": head } });
    injected(&gql(&state, &src, var("acme:b")));
    refused(&gql(&state, &src, var("alice:b")), "names a branch of `alice`'s fork");
    let aliased = serde_json::json!({ "query": "mutation { a: createPullRequest(input: {repositoryId: \"R_42\", headRefName: \"o:b\"}) { x } b: createPullRequest(input: {repositoryId: \"R_42\", headRefName: \"alice:b\"}) { x } }" });
    refused(&gql(&state, &src, aliased), "names a branch of `alice`'s fork");
}

#[test]
fn stripping_removes_only_the_slot() {
    let mut headers =
        parse_head(format!("GET / HTTP/1.1\r\nAuthorization: token {GH}\r\nGit-Protocol: version=2\r\n\r\n").as_bytes())
            .unwrap()
            .headers;
    let mut path = format!("/x?a=1&key={GH}");
    strip(&mut headers, &mut path, &Slot::Basic { username: "u".into() });
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].name, "Git-Protocol");
    strip(&mut headers, &mut path, &Slot::Query { param: "key".into() });
    assert_eq!(path, "/x?a=1");
    strip(&mut headers, &mut path, &Slot::Query { param: "a".into() });
    assert_eq!(path, "/x");
}

#[test]
fn injection_rewrites_only_the_slot() {
    let mut headers = parse_head(
        format!("GET /x?key={OWN}&b=2 HTTP/1.1\r\nAuthorization: Bearer {OWN}\r\nX-Note: {OWN}\r\n\r\n").as_bytes(),
    )
    .unwrap()
    .headers;
    let mut path = format!("/x?key={OWN}&b=2");
    let bearer = Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() };
    inject(&mut headers, &mut path, &bearer, "real");
    assert_eq!(headers[0].value, b"Bearer real");
    assert_eq!(headers[1].value, format!("X-Note: {OWN}").split_once(": ").unwrap().1.as_bytes());
    assert_eq!(path, format!("/x?key={OWN}&b=2"));

    inject(&mut headers, &mut path, &Slot::Query { param: "key".into() }, "a b/c");
    assert_eq!(path, "/x?key=a%20b%2Fc&b=2");
    inject(&mut headers, &mut path, &Slot::Basic { username: "u".into() }, "pw");
    assert_eq!(headers[0].value, b"Basic dTpwdw==");
}

#[test]
fn secrets_cover_basic_and_query_forms() {
    let mut claim = sentry().pinned;
    claim.inject.push(Slot::Basic { username: "x-access-token".into() });
    let s = secrets(&claim, "t/k");
    let mut body = b"t/k t%2Fk ".to_vec();
    body.extend(redact::basic_auth(b"x-access-token", b"t/k"));
    assert!(s.mask(&mut body));
    assert!(body.iter().all(|&b| b == b'*' || b == b' '), "{}", String::from_utf8_lossy(&body));
}

struct Resolving {
    src: Src,
    fake: github::tests::Fake,
}

impl Sources for Resolving {
    fn home(&self) -> Result<Home> {
        self.src.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.src.access(inst, kind)
    }
    fn github(&self) -> Option<&dyn github::Lookup> {
        Some(&self.fake)
    }
}

fn resolving(state: &State, src: &Resolving, method: &str, host: &str, path: &str) -> Outcome {
    let auth = if host == "github.com" { git_basic(GH) } else { format!("Authorization: token {GH}\r\n") };
    let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{auth}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    let body = pull_body(method, path);
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: body.as_ref(), push: None, revocation: false }, state, src)
}

#[test]
fn repository_ids_are_placed_by_the_fences_pins() {
    use github::tests::{Fake, repo};
    let src = Resolving {
        src: fenced_src(None),
        fake: Fake::default().with(repo(42, "o/r"), &["o/r"]).with(repo(7, "x/y"), &["x/y"]),
    };
    let state = fenced_state();
    let o = resolving(&state, &src, "GET", "api.github.com", "/repositories/42");
    assert_eq!((injected(&o).path.as_deref(), o.context.scope.as_deref()), (None, Some("repo.read")));
    assert_eq!(*src.fake.pins.borrow(), [("o/r".to_string(), 42)], "pinned at its first resolution");

    let o = resolving(&state, &src, "GET", "api.github.com", "/repositories/7");
    assert!(matches!(o.action, Action::Outside { .. }), "{:?}", o.action);
    assert_eq!(o.context.outside.as_deref(), Some("x/y"));
    let o = resolving(&state, &src, "GET", "api.github.com", "/repositories/8");
    assert_eq!(o.context.outside.as_deref(), Some("repository 8"));
    for bad in ["/repositories/4x2", "/repositories/99999999999999999999999"] {
        assert_eq!(refused(&resolving(&state, &src, "GET", "api.github.com", bad), "names no repository id").status, 400);
    }

    let o = fenced(&fenced_src(None), "GET", "api.github.com", "/repositories/42", &format!("Authorization: token {GH}\r\n"));
    assert_eq!(o.context.outside.as_deref(), Some("repository 42"));
    let mut pinned = fenced_state();
    pinned.github_ids.insert("o/r".into(), crate::state::GithubPin { id: 42, node_id: "R_42".into(), pinned_at: 1 });
    let o = decide(
        &Call {
            caller: &caller(),
            header: &ProxyHeader::Intercept { host: "api.github.com".into(), port: 443 },
            head: &parse_head(format!("GET /repositories/42 HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token {GH}\r\n\r\n").as_bytes())
                .unwrap(),
            lfs: None,
            graphql: None,
            body: None,
            push: None,
            revocation: false,
        },
        &pinned,
        &fenced_src(None),
    );
    injected(&o);
}

#[test]
fn a_renamed_repo_is_reached_by_either_name_at_its_current_one() {
    use github::tests::{Fake, repo};
    let src = Resolving { src: fenced_src(None), fake: Fake::default().with(repo(42, "N/R"), &["o/r", "n/r"]) };
    let state = fenced_state();
    let o = resolving(&state, &src, "POST", "api.github.com", "/repos/o/r/pulls");
    assert_eq!(injected(&o).path.as_deref(), Some("/repos/N/R/pulls"));
    let o = resolving(&state, &src, "GET", "github.com", UPLOAD_REFS);
    assert_eq!(injected(&o).path.as_deref(), Some("/N/R.git/info/refs?service=git-upload-pack"));
    let o = resolving(&state, &src, "POST", "api.github.com", "/repos/n/r/pulls");
    assert_eq!((injected(&o).path.as_deref(), o.context.outside.as_deref()), (None, None));
    let r = refused(&resolving(&state, &src, "POST", "api.github.com", "/repos/x/y/pulls"), "outside the instance's repo fence");
    assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"));
}

#[test]
fn a_graphql_input_naming_a_renamed_repo_by_its_old_name_is_refused_not_swapped() {
    use github::tests::{Fake, repo};
    let src = Resolving { src: fenced_src(None), fake: Fake::default().with(repo(42, "N/R"), &["o/r", "n/r"]) };
    let commit = |nwo: &str| {
        serde_json::json!({ "query": "mutation($b: CommittableBranch!) { createCommitOnBranch(input: {branch: $b, message: {headline: \"h\"}, expectedHeadOid: \"0\"}) { commit { oid } } }", "variables": { "b": { "repositoryNameWithOwner": nwo, "branchName": "main" } } })
    };
    let state = fenced_state();
    refused(&gql(&state, &src, commit("o/r")), "name it by its current name");
    injected(&gql(&state, &src, commit("n/r")));
}

#[test]
fn a_re_registered_old_name_never_gets_the_credential() {
    use github::tests::{Fake, repo};
    let fake = Fake::default().with(repo(42, "n/r"), &["n/r"]).with(repo(99, "o/r"), &["o/r"]);
    let src = Resolving { src: fenced_src(None), fake };
    let mut state = fenced_state();
    state.github_ids.insert("o/r".into(), crate::state::GithubPin { id: 42, node_id: "R_42".into(), pinned_at: 1 });
    let o = resolving(&state, &src, "POST", "api.github.com", "/repos/o/r/pulls");
    assert_eq!(injected(&o).path.as_deref(), Some("/repos/n/r/pulls"), "sent to the pinned repository");
    assert!(matches!(resolving(&state, &src, "GET", "api.github.com", "/repositories/99").action, Action::Outside { .. }));
    injected(&resolving(&state, &src, "GET", "api.github.com", "/repositories/42"));
    assert!(src.fake.pins.borrow().is_empty());
}

#[test]
fn a_claim_without_api_github_com_matches_names_only() {
    use github::tests::{Fake, repo};
    let mut plain = crate::credentials::home::tests::github();
    plain.pinned.upstreams.retain(|u| u.host != github::API);
    let mut src = Resolving { src: fenced_src(None), fake: Fake::default().with(repo(42, "N/R"), &["o/r"]) };
    src.src.home.get_mut("github-work").unwrap().approved[0].claim = plain.canonical();
    let o = resolving(&fenced_state(), &src, "GET", "github.com", UPLOAD_REFS);
    assert_eq!(injected(&o).path, None);
    assert!(src.fake.calls.borrow().is_empty());
}

fn gql(state: &State, src: &dyn Sources, body: serde_json::Value) -> Outcome {
    gql_to(state, src, "api.github.com", "/graphql", body)
}

fn gql_to(state: &State, src: &dyn Sources, host: &str, target: &str, body: serde_json::Value) -> Outcome {
    let op = graphql::parse(body.to_string().as_bytes()).unwrap();
    let head = parse_head(
        format!("POST {target} HTTP/1.1\r\nHost: {host}\r\nAuthorization: token {GH}\r\nContent-Length: 2\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: Some(&op), body: None, push: None, revocation: false }, state, src)
}

fn gql_src(access: Option<Access>) -> Resolving {
    use github::tests::{Fake, repo};
    let mut fake = Fake::default().with(repo(42, "o/r"), &["o/r"]).with(repo(7, "x/y"), &["x/y"]);
    fake.nodes.insert("I_in".into(), repo(42, "o/r"));
    fake.nodes.insert("I_out".into(), repo(7, "x/y"));
    Resolving { src: fenced_src(access), fake }
}

const CREATE_PR: &str = "mutation($input: CreatePullRequestInput!) { createPullRequest(input: $input) { pullRequest { url } } }";

#[test]
fn graphql_queries_are_repo_less_reads() {
    let state = fenced_state();
    let viewer = serde_json::json!({ "query": "query { viewer { login } }" });
    let o = gql(&state, &gql_src(None), viewer.clone());
    assert_eq!(injected(&o).read_fence, Some([42].into()), "the fence's pinned ids, for the prune");
    assert_eq!((o.context.scope.as_deref(), o.context.outside.as_deref()), (Some("api.read"), None));
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    assert_eq!(injected(&gql(&state, &osrc, viewer.clone())).read_fence, None, "no repo fence, no read fence");
    let ask = gql_src(Some(Access { ask: vec!["api.read".into()], ..Access::default() }));
    refused(&gql(&state, &ask, viewer.clone()), "scope `api.read` is in `access.github.ask`, but `POST /graphql` names no repo, so it's never asked");

    let mut no_query = crate::credentials::home::tests::github();
    no_query.pinned.scopes.get_mut("api.read").unwrap().routes.retain(|r| *r != claim::Route::GraphqlQuery);
    let mut src = gql_src(None);
    src.src.home.get_mut("github-work").unwrap().approved[0].claim = no_query.canonical();
    let o = gql(&state, &src, viewer);
    refused(&o, "`graphql query` is in no scope of the `github` claim (scope `other`)");
    assert_eq!(o.context.scope.as_deref(), Some("other"));

    let head = parse_head(format!("POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token {GH}\r\n\r\n").as_bytes())
        .unwrap();
    let header = ProxyHeader::Intercept { host: "api.github.com".into(), port: 443 };
    let o = decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &state, &gql_src(None));
    assert_eq!(refused(&o, "its document unread").status, 500);
}

#[test]
fn graphql_mutations_are_placed_by_their_fence_inputs() {
    let state = fenced_state();
    let pr = |input: serde_json::Value| serde_json::json!({ "query": CREATE_PR, "variables": { "input": input } });

    let src = gql_src(None);
    let o = gql(&state, &src, pr(serde_json::json!({ "repositoryId": "R_42", "headRepositoryId": "R_42", "title": "t" })));
    assert_eq!((injected(&o).path.as_deref(), o.context.scope.as_deref()), (None, Some("pr.write")));
    assert!(!src.fake.calls.borrow().iter().any(|c| c.starts_with("node")), "{:?}", src.fake.calls.borrow());

    let comment = |id: &str| serde_json::json!({ "query": format!("mutation {{ addComment(input: {{subjectId: \"{id}\", body: \"b\"}}) {{ clientMutationId }} }}") });
    let o = gql(&state, &src, comment("I_in"));
    assert_eq!(o.context.scope.as_deref(), Some("issues.write"));
    injected(&o);
    assert!(src.fake.calls.borrow().contains(&"node I_in".to_string()));

    let o = gql(&state, &src, pr(serde_json::json!({ "repositoryId": "R_42", "headRepositoryId": "R_7" })));
    let r = refused(&o, "`createPullRequest`'s `input.headRepositoryId` names `x/y`, outside the instance's repo fence");
    assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"));
    refused(&gql(&state, &src, comment("I_out")), "names `x/y`, outside");
    let o = gql(&state, &src, comment("I_nothing"));
    refused(&o, "`addComment`'s `input.subjectId` holds `I_nothing`, which doesn't resolve to a repository (scope `other`)");
    assert_eq!(o.context.scope.as_deref(), Some("other"));

    let commit = |nwo: &str| {
        serde_json::json!({ "query": "mutation($b: CommittableBranch!) { createCommitOnBranch(input: {branch: $b, message: {headline: \"h\"}, expectedHeadOid: \"0\"}) { commit { oid } } }", "variables": { "b": { "repositoryNameWithOwner": nwo, "branchName": "main" } } })
    };
    let o = gql(&state, &src, commit("O/R"));
    assert_eq!(o.context.scope.as_deref(), Some("git.push"));
    injected(&o);
    refused(&gql(&state, &src, commit("x/y")), "names `x/y`, outside");
    assert_eq!(refused(&gql(&state, &src, commit("o/r/x")), "not an `owner/name`").status, 400);

    let delete = serde_json::json!({ "query": "mutation { deleteRepository(input: {}) { a } }" });
    refused(&gql(&state, &src, delete.clone()), "`graphql mutation deleteRepository` is in no scope");
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    asked(&gql(&state, &osrc, delete), "other", None);
    let mut never = crate::credentials::home::tests::github();
    never.pinned.never.push(claim::Route::GraphqlMutation("addDeployKey".into()));
    let mut nsrc = gql_src(None);
    nsrc.src.home.get_mut("github-work").unwrap().approved[0].claim = never.canonical();
    refused(&gql(&state, &nsrc, serde_json::json!({ "query": "mutation { addDeployKey(input: {}) { a } }" })), "a `never` route");
}

#[test]
fn review_thread_mutations_are_placed_by_their_thread_or_comment() {
    let state = fenced_state();
    let mut src = gql_src(None);
    src.fake.nodes.insert("PRRT_in".into(), github::tests::repo(42, "o/r"));
    src.fake.nodes.insert("PRRT_out".into(), github::tests::repo(7, "x/y"));
    let call = |m: &str, input: &str| serde_json::json!({ "query": format!("mutation {{ {m}(input: {{{input}}}) {{ clientMutationId }} }}") });
    for (m, input) in [
        ("addPullRequestReviewThreadReply", "pullRequestReviewThreadId: \"PRRT_in\", body: \"b\""),
        ("resolveReviewThread", "threadId: \"PRRT_in\""),
        ("unresolveReviewThread", "threadId: \"PRRT_in\""),
        ("updatePullRequestReviewComment", "pullRequestReviewCommentId: \"I_in\", body: \"b\""),
        ("deletePullRequestReviewComment", "id: \"I_in\""),
    ] {
        let o = gql(&state, &src, call(m, input));
        assert_eq!(o.context.scope.as_deref(), Some("pr.write"), "{m}");
        injected(&o);
        let out = input.replace("_in", "_out");
        refused(&gql(&state, &src, call(m, &out)), "names `x/y`, outside");
    }
}

#[test]
fn every_graphql_mutation_field_needs_its_scope() {
    let state = fenced_state();
    let both = serde_json::json!({ "query": "mutation($r: ID!) { a: createPullRequest(input: {repositoryId: $r}) { x } addComment(input: {subjectId: \"I_in\"}) { x } }", "variables": { "r": "R_42" } });
    let o = gql(&state, &gql_src(None), both.clone());
    injected(&o);
    assert_eq!(o.context.scope.as_deref(), Some("pr.write,issues.write"));
    let only_pr = gql_src(Some(Access { scopes: vec!["pr.write".into()], ..Access::default() }));
    refused(&gql(&state, &only_pr, both.clone()), "scope `issues.write` isn't in `access.github.scopes`");
    let mixed = serde_json::json!({ "query": "mutation { createPullRequest(input: {repositoryId: \"R_42\"}) { x } addComment(input: {subjectId: \"I_out\"}) { x } }" });
    refused(&gql(&state, &gql_src(None), mixed), "outside the instance's repo fence");

    let ask = gql_src(Some(Access { ask: vec!["pr.write".into(), "issues.write".into()], ..Access::default() }));
    let key = asked(&gql(&state, &ask, both.clone()), "pr.write", Some("o/r")).key.clone();
    let next = gql(&state, &Granted(&ask, vec![key.clone()]), both.clone());
    let issues = asked(&next, "issues.write", Some("o/r")).key.clone();
    injected(&gql(&state, &Granted(&ask, vec![key, issues]), both));
    let bare = serde_json::json!({ "query": "mutation { createPullRequest(input: {title: \"t\", repositoryId: null}) { x } }" });
    refused(
        &gql(&state, &gql_src(None), bare),
        "`createPullRequest` names no repository the broker can place in the `github` claim's repo fence: none of `input.headRepositoryId`, `input.repositoryId` is set",
    );
    let one = serde_json::json!({ "query": "mutation { createPullRequest(input: {title: \"t\", repositoryId: \"R_42\", headRepositoryId: null}) { x } }" });
    injected(&gql(&state, &gql_src(None), one));
    let commit = serde_json::json!({ "query": "mutation { createCommitOnBranch(input: {branch: {branchName: \"main\"}, message: {headline: \"h\"}, expectedHeadOid: \"0\"}) { x } }" });
    refused(&gql(&state, &gql_src(None), commit), "`createCommitOnBranch` names no repository");
    let mut no_fence = crate::credentials::home::tests::github();
    no_fence.pinned.fence.remove(&claim::Route::GraphqlMutation("createPullRequest".into()));
    let mut nf = gql_src(None);
    nf.src.home.get_mut("github-work").unwrap().approved[0].claim = no_fence.canonical();
    let bare = serde_json::json!({ "query": "mutation { createPullRequest(input: {title: \"t\"}) { x } }" });
    injected(&gql(&state, &nf, bare.clone()));
    let mut nf_ask = gql_src(Some(Access { ask: vec!["pr.write".into()], ..Access::default() }));
    nf_ask.src.home.get_mut("github-work").unwrap().approved[0].claim = no_fence.canonical();
    refused(&gql(&state, &nf_ask, bare), "names no repo, so it's never asked");
}

#[test]
fn sub_issues_are_placed_by_id_and_refused_by_url() {
    let state = fenced_state();
    let src = gql_src(None);
    let add = |input: &str| serde_json::json!({ "query": format!("mutation {{ addSubIssue(input: {{issueId: \"I_in\", {input}}}) {{ clientMutationId }} }}") });
    let o = gql(&state, &src, add("subIssueId: \"I_in\""));
    assert_eq!(o.context.scope.as_deref(), Some("issues.write"));
    injected(&o);
    refused(&gql(&state, &src, add("subIssueId: \"I_out\"")), "`addSubIssue`'s `input.subIssueId` names `x/y`, outside");
    refused(
        &gql(&state, &src, add("subIssueUrl: \"https://github.com/x/y/issues/1\", replaceParent: true")),
        "`addSubIssue`'s `input.subIssueUrl` names its object by URL, which the broker can't place in the `github` claim's repo fence",
    );
    injected(&gql(&state, &src, add("subIssueId: \"I_in\", subIssueUrl: null")));
}

#[test]
fn merge_queue_mutations_take_pr_merge_on_their_pull_requests_repo() {
    let state = fenced_state();
    let enqueue = |id: &str| serde_json::json!({ "query": "mutation($id: ID!) { enqueuePullRequest(input: {pullRequestId: $id}) { mergeQueueEntry { id } } }", "variables": { "id": id } });
    let dequeue = |id: &str| serde_json::json!({ "query": format!("mutation {{ dequeuePullRequest(input: {{id: \"{id}\"}}) {{ mergeQueueEntry {{ id }} }} }}") });
    let src = gql_src(None);
    for body in [enqueue("I_in"), dequeue("I_in")] {
        let o = gql(&state, &src, body);
        injected(&o);
        assert_eq!(o.context.scope.as_deref(), Some("pr.merge"));
    }
    refused(&gql(&state, &src, enqueue("I_out")), "`enqueuePullRequest`'s `input.pullRequestId` names `x/y`, outside");
    refused(&gql(&state, &src, dequeue("I_out")), "`dequeuePullRequest`'s `input.id` names `x/y`, outside");
    let ask = gql_src(Some(Access { ask: vec!["pr.merge".into()], ..Access::default() }));
    asked(&gql(&state, &ask, enqueue("I_in")), "pr.merge", Some("o/r"));
}

#[test]
fn a_pull_request_branch_update_needs_its_head_in_the_fence() {
    let state = fenced_state();
    let update = |id: &str| serde_json::json!({ "query": "mutation($id: ID!) { updatePullRequestBranch(input: {pullRequestId: $id}) { pullRequest { id } } }", "variables": { "id": id } });
    let mut src = gql_src(None);
    for (pr, head) in [("PR_same", Some(42)), ("PR_fork", Some(7)), ("PR_unknown", Some(8)), ("PR_deleted", None)] {
        src.fake.nodes.insert(pr.into(), github::tests::repo(42, "o/r"));
        src.fake.pulls.insert(pr.into(), head);
    }
    src.fake.nodes.insert("PR_unresolved".into(), github::tests::repo(42, "o/r"));
    let o = gql(&state, &src, update("PR_same"));
    injected(&o);
    assert_eq!(o.context.scope.as_deref(), Some("git.push"));
    assert!(src.fake.calls.borrow().contains(&"pull PR_same".to_string()));

    let at = "`updatePullRequestBranch`'s `input.pullRequestId` names a pull request whose head";
    let r = refused(&gql(&state, &src, update("PR_fork")), &format!("{at} is `x/y`, outside the instance's repo fence"));
    assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"));
    refused(&gql(&state, &src, update("PR_unknown")), &format!("{at} is repository 8, outside"));
    refused(&gql(&state, &src, update("PR_deleted")), &format!("{at} has no repository (a deleted fork)"));
    refused(&gql(&state, &src, update("PR_unresolved")), &format!("{at} doesn't resolve"));
    refused(&gql(&state, &src, update("I_out")), "`input.pullRequestId` names `x/y`, outside");
    assert!(!src.fake.calls.borrow().contains(&"pull I_out".to_string()));

    let n = src.fake.calls.borrow().iter().filter(|c| c.starts_with("pull ")).count();
    injected(&gql(&state, &src, serde_json::json!({ "query": "mutation { enqueuePullRequest(input: {pullRequestId: \"PR_fork\"}) { x } }" })));
    assert_eq!(src.fake.calls.borrow().iter().filter(|c| c.starts_with("pull ")).count(), n);

    let token = format!("Authorization: token {GH}\r\n");
    refused(&fenced(&fenced_src(None), "PUT", "api.github.com", "/repos/o/r/pulls/3/update-branch", &token), "in no scope");
}

#[test]
fn merge_upstream_needs_the_forks_parent_in_the_fence_or_public() {
    use github::tests::{Fake, repo};
    let state = fenced_state();
    let mut fake = Fake::default()
        .with(repo(42, "o/r"), &["o/r"])
        .with(repo(43, "o/s"), &["o/s"])
        .with(repo(7, "x/y"), &["x/y"]);
    let mut src = Resolving { src: fenced_src(Some(Access { repos: vec!["o/s".into()], ..Access::default() })), fake: Fake::default() };
    let at = "`POST /repos/o/r/merge-upstream` merges from the fork's parent";
    let merge = |src: &Resolving| resolving(&state, src, "POST", "api.github.com", "/repos/o/r/merge-upstream");

    for (parent, why) in [(Some((43, false)), "a pinned parent"), (Some((7, true)), "a public one"), (None, "not a fork")] {
        fake.parents.insert(42, parent);
        src.fake = std::mem::take(&mut fake);
        let o = merge(&src);
        injected(&o);
        assert_eq!(o.context.scope.as_deref(), Some("git.push"), "{why}");
        assert!(src.fake.calls.borrow().contains(&"parent 42".to_string()), "{why}");
        fake = std::mem::take(&mut src.fake);
    }
    fake.parents.insert(42, Some((7, false)));
    src.fake = std::mem::take(&mut fake);
    let r = refused(&merge(&src), &format!("{at}, `x/y`, which isn't public and is outside the instance's repo fence"));
    assert_eq!(r.todo.as_deref(), Some("add `x/y` to `access.github.repos` in the sandbox's config"));
    src.fake.parents.insert(42, Some((8, false)));
    refused(&merge(&src), &format!("{at}, repository 8, which isn't public"));
    src.fake.parents.remove(&42);
    refused(&merge(&src), &format!("{at}, which doesn't resolve"));

    let mut renamed = Resolving { src: fenced_src(None), fake: Fake::default().with(repo(42, "N/R"), &["o/r", "n/r"]) };
    renamed.fake.parents.insert(42, None);
    let o = resolving(&state, &renamed, "POST", "api.github.com", "/repos/n/r/merge-upstream");
    injected(&o);
    assert!(renamed.fake.calls.borrow().contains(&"parent 42".to_string()));
    let n = renamed.fake.calls.borrow().len();
    injected(&resolving(&state, &renamed, "POST", "api.github.com", "/repos/o/r/pulls"));
    assert!(!renamed.fake.calls.borrow()[n..].iter().any(|c| c.starts_with("parent")));
    refused(&resolving(&state, &renamed, "POST", "api.github.com", "/repos/x/y/merge-upstream"), "no credential writes");
    assert!(!renamed.fake.calls.borrow().contains(&"parent 7".to_string()));
}

#[test]
fn stacks_and_async_merges_are_placed_on_their_repo() {
    let token = format!("Authorization: token {GH}\r\n");
    let src = fenced_src(None);
    for (method, path, scope) in [
        ("GET", "/repos/o/r/stacks?pull_request=3", "repo.read"),
        ("GET", "/repos/o/r/stacks/7", "repo.read"),
        ("POST", "/repos/o/r/stacks", "pr.write"),
        ("POST", "/repos/o/r/stacks/7/add", "pr.write"),
        ("POST", "/repos/o/r/stacks/7/unstack", "pr.write"),
        ("PUT", "/repos/o/r/pulls/3/merge-async", "pr.merge"),
        ("GET", "/repos/o/r/pulls/3/merge-async/0b7c", "pr.merge"),
    ] {
        let o = fenced(&src, method, "api.github.com", path, &token);
        injected(&o);
        assert_eq!(o.context.scope.as_deref(), Some(scope), "{method} {path}");
    }
    refused(&fenced(&src, "POST", "api.github.com", "/repos/x/y/stacks/7/unstack", &token), "no credential writes");
}

#[test]
fn graphql_ids_without_a_lookup_match_pins_only() {
    let mut state = fenced_state();
    state.github_ids.insert("o/r".into(), crate::state::GithubPin { id: 42, node_id: "R_42".into(), pinned_at: 1 });
    let pr = |id: &str| serde_json::json!({ "query": format!("mutation {{ createPullRequest(input: {{repositoryId: \"{id}\"}}) {{ x }} }}") });
    assert_eq!(injected(&gql(&state, &fenced_src(None), pr("R_42"))).read_fence, Some([42].into()));
    refused(&gql(&state, &fenced_src(None), pr("R_7")), "doesn't resolve to a repository");
}

#[test]
fn a_fenced_claims_graphql_and_repo_less_calls_go_to_the_api_host_only() {
    let state = fenced_state();
    let src = gql_src(None);
    let viewer = serde_json::json!({ "query": "query { viewer { login } }" });
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    for host in ["uploads.github.com", "github.com"] {
        let o = gql_to(&state, &src, host, "/graphql", viewer.clone());
        refused(&o, &format!("GraphQL to `{host}` isn't served under the `github` claim's repo fence: only `api.github.com` serves it"));
        let o = resolving(&state, &src, "GET", host, "/search/issues?q=is:private");
        let r = refused(&o, &format!("`GET /search/issues` to `{host}` isn't served under the `github` claim's repo fence"));
        assert_eq!((r.status, o.context.scope.as_deref()), (403, Some("search.read")));
        refused(&resolving(&state, &src, "GET", host, "/user"), "only `api.github.com` serves it");

        assert_eq!(injected(&gql_to(&state, &osrc, host, "/graphql", viewer.clone())).read_fence, None);
        injected(&resolving(&state, &osrc, "GET", host, "/search/issues?q=x"));
    }
    injected(&resolving(&state, &src, "POST", "uploads.github.com", "/repos/o/r/releases/1/assets?name=a"));
}

#[test]
fn a_graphql_query_string_is_refused_under_the_read_fence() {
    let state = fenced_state();
    let viewer = serde_json::json!({ "query": "query { viewer { login } }" });
    for target in ["/graphql?query=%7Bviewer%7Blogin%7D%7D", "/graphql?"] {
        let o = gql_to(&state, &gql_src(None), "api.github.com", target, viewer.clone());
        assert_eq!(refused(&o, "a GraphQL call with a query string, under the repo fence").status, 400, "{target}");
    }
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    injected(&gql_to(&state, &osrc, "api.github.com", "/graphql?x", viewer));
}

#[test]
fn jsonp_is_refused_under_the_read_fence() {
    let state = fenced_state();
    let src = gql_src(None);
    let why = "a JSONP call (a `callback` query parameter), under the repo fence";
    for query in ["callback=x", "CallBack=x", "%63allback=x", "%63ALLBACK", "a=1&callback=x", "a=1;callback=x", "callback=", "callback"] {
        for route in ["/repos/o/r/issues/1/timeline", "/repos/x/y/issues", "/user/repos", "/repositories/42/issues"] {
            let o = resolving(&state, &src, "GET", "api.github.com", &format!("{route}?{query}"));
            assert_eq!(refused(&o, why).status, 400, "{route}?{query}");
        }
    }
    for query in ["callbacks=x", "x=callback", "a=%63allback", "%2563allback=x"] {
        injected(&resolving(&state, &src, "GET", "api.github.com", &format!("/repos/o/r/issues?{query}")));
    }
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    injected(&resolving(&state, &osrc, "GET", "api.github.com", "/repos/x/y/issues?callback=x"));
}

#[test]
fn a_repo_less_list_route_hands_serve_the_fence() {
    let src = gql_src(None);
    let state = fenced_state();
    let o = resolving(&state, &src, "GET", "api.github.com", "/search/issues?q=repo:o/r+is:private");
    let want = RepoList { list: github::lists::List::SearchIssues, ids: [42].into(), names: ["o/r".to_string()].into() };
    assert_eq!(injected(&o).repo_list, Some(want));
    for path in ["/user", "/repos/o/r/issues", "/gists/1"] {
        assert_eq!(injected(&resolving(&state, &src, "GET", "api.github.com", path)).repo_list, None, "{path}");
    }
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    let o = resolving(&state, &osrc, "GET", "api.github.com", "/notifications");
    assert_eq!(injected(&o).repo_list, None, "no repo fence, nothing to cut to");
}

#[test]
fn a_fenced_rest_call_to_the_api_hands_serve_the_scrub() {
    let src = gql_src(None);
    let state = fenced_state();
    for path in ["/repos/o/r/issues/1/timeline", "/search/issues?q=repo:o/r", "/user"] {
        assert_eq!(injected(&resolving(&state, &src, "GET", "api.github.com", path)).scrub, Some([42].into()), "{path}");
    }
    let viewer = serde_json::json!({ "query": "query { viewer { login } }" });
    let gql = gql_to(&state, &src, "api.github.com", "/graphql", viewer);
    assert_eq!(injected(&gql).scrub, None, "GraphQL is pruned instead");
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    let o = resolving(&state, &osrc, "GET", "api.github.com", "/repos/o/r/issues/1/timeline");
    assert_eq!(injected(&o).scrub, None, "no repo fence, nothing to scrub against");
}

#[test]
fn a_search_goes_with_the_credential_scoped_to_the_fence_or_public_only() {
    let src = gql_src(None);
    let state = fenced_state();
    let get = |path: &str| resolving(&state, &src, "GET", "api.github.com", path);
    let outside = |o: &Outcome, what: &str| {
        assert!(matches!(o.action, Action::Outside { private: false, .. }), "{what}: {:?}", o.action);
        assert_eq!((o.context.search, o.context.outside.as_deref()), (true, None), "{what}");
        assert_eq!(o.context.scope.as_deref(), Some("search.read"), "{what}");
    };
    for route in ["/search/repositories", "/search/issues", "/search/code", "/search/commits"] {
        for q in ["repo:o/r+the", "repo%3Ao%2Fr%20the", "the+repo:O/R+is:private"] {
            let o = get(&format!("{route}?q={q}&per_page=1"));
            let inj = injected(&o);
            assert!(inj.repo_list.is_some() && inj.scrub.is_some(), "{route}?q={q}");
            assert_eq!((inj.path.as_deref(), o.context.public_only), (None, false), "scoped, as sent: {route}?q={q}");
        }
        for q in ["repo:o/r+OR+is:private", "repo:o/r+-repo:x/y", "repo:o/r;q=the", "is:private+the", "the+-is:public"] {
            outside(&get(&format!("{route}?q={q}")), &format!("{route}?q={q}"));
        }
        for (query, why) in [
            ("q=repo:o/r&q=the", "a search with more than one `q` query parameter, under the repo fence"),
            ("per_page=1", "a search with no `q` query parameter, under the repo fence"),
            ("q[]=repo:o/r", "a search with a `q[…]` query parameter, under the repo fence"),
        ] {
            assert_eq!(refused(&get(&format!("{route}?{query}")), why).status, 400, "{route}?{query}");
        }
    }
    for route in ["/search/repositories", "/search/issues", "/search/commits"] {
        for (query, sent) in [
            ("q=the", "q=the%20is%3Apublic"),
            ("per_page=1&q=org%3Ax+the&sort=updated", "per_page=1&q=org%3Ax%20the%20is%3Apublic&sort=updated"),
            ("Q=repo:x/y+a%26b&page=2", "Q=repo%3Ax%2Fy%20a%26b%20is%3Apublic&page=2"),
        ] {
            let o = get(&format!("{route}?{query}"));
            let inj = injected(&o);
            assert_eq!(inj.path.as_deref(), Some(format!("{route}?{sent}").as_str()), "{route}?{query}");
            assert!(o.context.public_only && !o.context.search, "{route}?{query}");
            assert!(inj.repo_list.is_some() && inj.scrub.is_some(), "{route}?{query}");
        }
    }
    for q in ["the", "org:x+the", "repo:o/r+org:x"] {
        outside(&get(&format!("/search/code?q={q}")), q);
    }

    let code = |visible: &[(&str, u64, bool)], q: &str| {
        let mut src = gql_src(None);
        for (name, id, public) in visible {
            src.fake.visible.insert(name.to_string(), github::lists::Visible { id: *id, public: *public });
        }
        let o = resolving(&state, &src, "GET", "api.github.com", &format!("/search/code?q={q}"));
        let asked = src.fake.calls.borrow().iter().filter(|c| c.starts_with("visibility ")).cloned().collect::<Vec<_>>();
        (o, asked)
    };
    let (o, asked) = code(&[("x/y", 7, true)], "repo:x/y+repo:o/r+the");
    assert_eq!((injected(&o).path.as_deref(), o.context.public_only), (None, false));
    assert_eq!(asked, ["visibility x/y"], "the fence's own entry isn't asked");
    let (o, _) = code(&[("x/y", 7, true), ("a/b", 42, false)], "repo:x/y+repo:a/b");
    injected(&o);
    let (o, _) = code(&[("x/y", 7, true), ("a/b", 8, false)], "repo:x/y+repo:a/b");
    outside(&o, "a private one");
    let (o, _) = code(&[("x/y", 7, true)], "repo:x/y+repo:a/b");
    outside(&o, "an unresolved one");
    let (o, _) = code(&[], "repo:x/y");
    outside(&o, "a failed lookup");

    injected(&get("/repos/o/r/issues?q=the"));
    assert!(injected(&get("/repos/o/r/issues")).repo_list.is_none());

    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    for path in ["/search/code?q=the", "/search/issues?q=a&q=b", "/search/issues"] {
        let o = resolving(&state, &osrc, "GET", "api.github.com", path);
        assert!(injected(&o).repo_list.is_none() && !o.context.search, "no repo fence: {path}");
    }
}

#[test]
fn a_graphql_call_hands_serve_the_fences_names() {
    let state = fenced_state();
    let q = serde_json::json!({ "query": "query { search(query: \"x\", type: ISSUE) { issueCount } }" });
    assert_eq!(injected(&gql(&state, &gql_src(None), q.clone())).fence_names, Some(["o/r".to_string()].into()));
    let mut open = crate::credentials::home::tests::github();
    open.pinned.fence.clear();
    let mut osrc = gql_src(None);
    osrc.src.home.get_mut("github-work").unwrap().approved[0].claim = open.canonical();
    assert_eq!(injected(&gql(&state, &osrc, q)).fence_names, None);
}

#[test]
fn every_repo_less_get_is_a_list_or_holds_no_repo_data() {
    use github::lists::{LISTS, NO_REPO_DATA};
    let c = crate::credentials::home::tests::github().pinned;
    let known: Vec<&str> = LISTS.iter().map(|(r, _)| *r).chain(NO_REPO_DATA.iter().flat_map(|(rs, _)| rs.iter().copied())).collect();
    let mut seen = Vec::new();
    for r in c.scopes.values().flat_map(|s| &s.routes) {
        let claim::Route::Http { method: claim::Method::Get, path: rp } = r else { continue };
        let path: Vec<String> = rp
            .split('/')
            .map(|s| match s {
                route::REPO => "o/r".to_string(),
                s if s.starts_with('{') => "x".to_string(),
                s => s.to_string(),
            })
            .collect();
        let path = path.join("/");
        let matched = route::scope_of(&c, "GET", &path).unwrap();
        if !matches!(attribute(&c, &matched, &path, false), Placed::RepoLess) {
            continue;
        }
        let name = r.to_string();
        assert!(known.contains(&name.as_str()), "`{name}` is repo-less: put it in `lists::LISTS` or `lists::NO_REPO_DATA`");
        seen.push(name);
    }
    for k in &known {
        assert!(seen.iter().any(|s| s == k), "`{k}` is no repo-less `GET` of the claim");
    }
}

pub(crate) fn org_fenced() -> claim::Claim {
    let mut c = sentry();
    let get = |path: &str| claim::Route::Http { method: claim::Method::Get, path: path.into() };
    c.pinned.orgs = Some(claim::Orgs {
        var: "{org}".into(),
        resolve: get("/api/0/organizations/{org}/"),
        id: "id".into(),
        lists: [(get("/api/0/organizations/"), vec!["id".to_string(), "slug".to_string()])].into(),
    });
    c
}

struct OrgSrc {
    src: Src,
    ids: Vec<(&'static str, &'static str)>,
    asked: std::cell::RefCell<Vec<(String, String)>>,
}

impl OrgSrc {
    fn new(orgs: &[&str], config: &[&str], ids: &[(&'static str, &'static str)]) -> OrgSrc {
        let mut home = home_with(&org_fenced());
        home.get_mut("sentry-work").unwrap().orgs = orgs.iter().map(|s| s.to_string()).collect();
        let access = Access { orgs: config.iter().map(|s| s.to_string()).collect(), ..Access::default() };
        OrgSrc { src: Src { home, access: Some(access) }, ids: ids.to_vec(), asked: Default::default() }
    }
}

impl Sources for OrgSrc {
    fn home(&self) -> Result<Home> {
        self.src.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.src.access(inst, kind)
    }
    fn orgs(&self) -> Option<&dyn orgs::Lookup> {
        Some(self)
    }
}

impl orgs::Lookup for OrgSrc {
    fn id_of(&self, via: &orgs::Via<'_>, fence: &claim::Orgs, slug: &str) -> Option<String> {
        assert_eq!((via.credential, fence.id.as_str()), ("sentry-work", "id"));
        self.asked.borrow_mut().push((via.upstream.to_string(), slug.to_string()));
        self.ids.iter().find(|(s, _)| *s == slug).map(|(_, id)| id.to_string())
    }
}

fn org_call(src: &dyn Sources, method: &str, path: &str) -> Outcome {
    let state = state_with(org_fenced());
    let port = port(&state, "us.sentry.io");
    let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}\r\n", bearer(OWN)).as_bytes())
        .unwrap();
    let header = ProxyHeader::BaseUrl { upstream: "us.sentry.io".into(), listener: port };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &state, src)
}

#[test]
fn the_org_fence_takes_the_credentials_slugs_in_any_case() {
    let src = OrgSrc::new(&["acme"], &[], &[]);
    let o = org_call(&src, "GET", "/api/0/organizations/AcMe/releases/");
    assert_eq!((injected(&o).orgs.as_ref(), o.context.scope.as_deref()), (None, Some("releases.read")));
    injected(&org_call(&src, "GET", "/api/0/projects/acme/web/issues/"));
    for (method, path) in [("GET", "/api/0/organizations/other/releases/"), ("POST", "/api/0/organizations/other/releases/")] {
        let r = refused(&org_call(&src, method, path), "org `other` is outside the orgs credential `sentry-work` may reach");
        assert_eq!(r.todo.as_deref(), Some("add `other` to `orgs` of [sentry-work] in credentials.toml"));
        assert_eq!((r.status, r.credential.as_deref(), r.scope.is_some()), (403, Some("sentry-work"), true));
    }
    refused(&org_call(&src, "GET", "/api/0/organizations/ac%6De/releases/"), "org `ac%6De` is outside");
    assert!(src.asked.borrow().is_empty(), "slugs need no lookup");
    injected(&org_call(&src, "GET", "/api/0/issues/1/"));
}

#[test]
fn the_config_narrows_the_credentials_orgs() {
    let src = OrgSrc::new(&["acme", "Beta"], &["ACME"], &[]);
    injected(&org_call(&src, "GET", "/api/0/organizations/acme/releases/"));
    let r = refused(&org_call(&src, "GET", "/api/0/organizations/beta/releases/"), "org `Beta` isn't in `access.sentry.orgs`");
    assert_eq!(r.todo.as_deref(), Some("add `Beta` to `access.sentry.orgs` in the sandbox's config"));
    let r = refused(&org_call(&src, "GET", "/api/0/organizations/gamma/"), "outside the orgs credential");
    assert_eq!(r.todo.as_deref(), Some("add `gamma` to `orgs` of [sentry-work] in credentials.toml"));
    let src = OrgSrc::new(&["acme"], &["gamma"], &[]);
    refused(&org_call(&src, "GET", "/api/0/organizations/gamma/"), "outside the orgs credential");
    refused(&org_call(&src, "GET", "/api/0/organizations/acme/"), "org `acme` isn't in `access.sentry.orgs`");
}

#[test]
fn a_credential_naming_no_orgs_reaches_none() {
    let src = OrgSrc::new(&[], &["acme"], &[]);
    let r = refused(
        &org_call(&src, "GET", "/api/0/organizations/acme/releases/"),
        "`GET /api/0/organizations/acme/releases/` names an org, and credential `sentry-work` names no orgs",
    );
    assert_eq!(r.todo.as_deref(), Some("add the orgs it may reach to `orgs` of [sentry-work] in credentials.toml"));
    injected(&org_call(&src, "GET", "/api/0/"));
    let c = Case::new();
    injected(&c.get("/api/0/organizations/anything/releases/", &bearer(OWN)));
}

#[test]
fn an_org_named_by_id_is_placed_by_its_resolved_slug() {
    let src = OrgSrc::new(&["acme", "beta"], &["acme"], &[("acme", "11"), ("beta", "22")]);
    injected(&org_call(&src, "GET", "/api/0/organizations/11/releases/"));
    assert_eq!(*src.asked.borrow(), [("us.sentry.io".to_string(), "acme".to_string())], "the call's upstream");
    let r = refused(&org_call(&src, "GET", "/api/0/organizations/22/releases/"), "org `beta` isn't in `access.sentry.orgs`");
    assert_eq!(r.todo.as_deref(), Some("add `beta` to `access.sentry.orgs` in the sandbox's config"));
    let r = refused(
        &org_call(&src, "GET", "/api/0/organizations/33/releases/"),
        "org id `33` is none of the orgs credential `sentry-work` may reach",
    );
    assert_eq!(r.todo.as_deref(), Some("add the org's slug to `orgs` of [sentry-work] in credentials.toml"));
    let failing = OrgSrc::new(&["acme"], &[], &[]);
    refused(&org_call(&failing, "GET", "/api/0/organizations/11/releases/"), "org id `11` is none");
    let mut bare = Src { home: failing.src.home.clone(), access: None };
    refused(&org_call(&bare, "GET", "/api/0/organizations/11/releases/"), "org id `11` is none");
    bare.home.get_mut("sentry-work").unwrap().orgs = vec!["acme".into()];
    injected(&org_call(&bare, "GET", "/api/0/organizations/acme/releases/"));
}

#[test]
fn an_org_list_route_hands_serve_the_fence() {
    let src = OrgSrc::new(&["acme", "beta"], &["beta"], &[]);
    let o = org_call(&src, "GET", "/api/0/organizations/");
    let want = OrgList { fields: vec!["id".into(), "slug".into()], allowed: vec!["beta".into()] };
    assert_eq!(injected(&o).orgs.as_ref(), Some(&want));
    assert_eq!(injected(&org_call(&src, "GET", "/api/0/users/me/regions/")).orgs, None);
    let none = OrgSrc::new(&[], &[], &[]);
    assert_eq!(injected(&org_call(&none, "GET", "/api/0/organizations/")).orgs.as_ref().unwrap().allowed, Vec::<String>::new());
}

struct Kept<'a>(&'a dyn Sources, Vec<Remembered>);

impl Sources for Kept<'_> {
    fn home(&self) -> Result<Home> {
        self.0.home()
    }
    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        self.0.access(inst, kind)
    }
    fn github(&self) -> Option<&dyn github::Lookup> {
        self.0.github()
    }
    fn granted(&self, key: &AskKey) -> bool {
        self.0.granted(key)
    }
    fn remembered(&self, key: &AskKey) -> Result<Option<Remembered>> {
        let kept = crate::credentials::answers::Answers { answers: self.1.clone() };
        Ok(crate::credentials::answers::lookup(&kept, key).cloned())
    }
}

fn kept(id: &str, key: &AskKey, answer: Kind) -> Remembered {
    Remembered {
        id: id.into(),
        instance_id: key.instance_id.clone(),
        instance: "web-1".into(),
        credential: key.credential.clone(),
        scope: key.scope.clone(),
        repo: key.repo.clone(),
        presence: key.presence.clone(),
        answer,
        at: "2026-11-23T10:00:00Z".into(),
    }
}

fn rule(scope: &str, repo: Option<&str>, sandbox: Option<&str>, profile: Option<&str>) -> home::Rule {
    home::Rule {
        scope: scope.into(),
        repo: repo.map(String::from),
        sandbox: sandbox.map(String::from),
        profile: profile.map(String::from),
        id: None,
    }
}

const DENIED: &str = "R-0123456789AB";

#[test]
fn rules_and_kept_answers_let_asked_calls_through_and_a_kept_deny_refuses() {
    let token = format!("Authorization: token {GH}\r\n");
    let ask = || fenced_src(Some(Access { ask: vec!["repo.read".into()], ..Access::default() }));
    let call = |src: &dyn Sources| {
        let head = parse_head(format!("GET /repos/O/R HTTP/1.1\r\nHost: api.github.com\r\n{token}\r\n").as_bytes()).unwrap();
        let header = ProxyHeader::Intercept { host: "api.github.com".into(), port: 443 };
        decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation: false }, &fenced_state(), src)
    };
    let key = asked(&call(&ask()), "repo.read", Some("o/r")).key.clone();
    assert_eq!(asked(&call(&ask()), "repo.read", Some("o/r")).sandbox, "web");

    for (r, through) in [
        (rule("repo.read", None, None, None), true),
        (rule("repo.read", Some("O/R"), Some("web"), Some("work")), true),
        (rule("repo.read", Some("o/s"), None, None), false),
        (rule("repo.read", None, Some("api"), None), false),
        (rule("repo.read", None, None, Some("home")), false),
        (rule("pr.write", None, None, None), false),
    ] {
        let mut src = ask();
        src.home.get_mut("github-work").unwrap().rules = vec![r.clone()];
        if through {
            injected(&call(&src));
        } else {
            asked(&call(&src), "repo.read", Some("o/r"));
        }
    }

    let src = ask();
    injected(&call(&Kept(&src, vec![kept("R-AAAAAAAAAAAA", &key, Kind::Instance)])));
    let elsewhere = AskKey { instance_id: "other-id".into(), ..key.clone() };
    asked(&call(&Kept(&src, vec![kept("R-AAAAAAAAAAAA", &elsewhere, Kind::Instance)])), "repo.read", Some("o/r"));

    let mut src = ask();
    src.home.get_mut("github-work").unwrap().rules = vec![rule("repo.read", None, None, None)];
    let o = call(&Kept(&src, vec![kept(DENIED, &key, Kind::Deny)]));
    let r = refused(&o, &format!("denied for this instance (request {DENIED})"));
    assert_eq!((r.status, r.verdict, r.request.as_deref()), (403, "denied", Some(DENIED)));
    assert_eq!(r.todo.as_deref(), Some(format!("devsandbox access revoke {DENIED}").as_str()));
    assert_eq!((r.credential.as_deref(), r.scope.as_deref()), (Some("github-work"), Some("repo.read")));
    injected(&call(&Kept(&src, vec![kept(DENIED, &elsewhere, Kind::Deny)])));
}

#[test]
fn a_kept_deny_refuses_before_another_scope_is_asked() {
    let state = fenced_state();
    let both = serde_json::json!({ "query": "mutation($r: ID!) { a: createPullRequest(input: {repositoryId: $r}) { x } addComment(input: {subjectId: \"I_in\"}) { x } }", "variables": { "r": "R_42" } });
    let ask = gql_src(Some(Access { ask: vec!["pr.write".into(), "issues.write".into()], ..Access::default() }));
    let first = asked(&gql(&state, &ask, both.clone()), "pr.write", Some("o/r")).key.clone();
    let issues = AskKey { scope: "issues.write".into(), ..first };
    let o = gql(&state, &Kept(&ask, vec![kept(DENIED, &issues, Kind::Deny)]), both);
    refused(&o, "denied for this instance");
}

fn presence_src(access: Option<Access>) -> Resolving {
    let mut src = gql_src(access);
    src.fake.releases.insert("/repos/o/r/releases/5".into(), "v1.2".into());
    src.fake.refs.insert("REF_1".into(), "refs/tags/v1".into());
    src.fake.nodes.insert("REF_1".into(), github::tests::repo(42, "o/r"));
    src.fake.nodes.insert("REF_2".into(), github::tests::repo(42, "o/r"));
    src
}

fn rest(src: &dyn Sources, method: &str, path: &str, body: Option<serde_json::Value>) -> Outcome {
    let head = parse_head(format!("{method} {path} HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token {GH}\r\n\r\n").as_bytes())
        .unwrap();
    let header = ProxyHeader::Intercept { host: "api.github.com".into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: body.as_ref(), push: None, revocation: false }, &fenced_state(), src)
}

#[track_caller]
fn presence_asked(o: &Outcome, scope: &str, route: &str, target: &str) -> AskKey {
    let a = asked(o, scope, Some("o/r"));
    assert_eq!(a.key.presence, Some(PresenceAt { route: route.into(), target: target.into() }), "{a:?}");
    a.key.clone()
}

const TAG_V1: &str = "/repos/o/r/git/refs/tags/v1";

#[test]
fn presence_is_asked_even_when_the_scope_allows_the_call() {
    use serde_json::json;
    let src = presence_src(None);
    let key = presence_asked(&rest(&src, "DELETE", TAG_V1, None), "git.push", &format!("DELETE {TAG_V1}"), "refs/tags/v1");
    injected(&rest(&Granted(&src, vec![key.clone()]), "DELETE", TAG_V1, None));
    let v2 = rest(&Granted(&src, vec![key]), "DELETE", "/repos/o/r/git/refs/tags/v2", None);
    presence_asked(&v2, "git.push", "DELETE /repos/o/r/git/refs/tags/v2", "refs/tags/v2");
    injected(&rest(&src, "PATCH", "/repos/o/r/git/refs/heads/main", None));

    let refs = rest(&src, "POST", "/repos/o/r/git/refs", Some(json!({ "ref": "refs/tags/v1", "sha": "0" })));
    presence_asked(&refs, "git.push", "POST /repos/o/r/git/refs", "refs/tags/v1");
    let r = refused(&rest(&src, "POST", "/repos/o/r/git/refs", Some(json!({ "sha": "0" }))), "can't name its target");
    assert_eq!(
        (r.status, r.reason.as_str()),
        (403, "`POST /repos/o/r/git/refs` is a presence call (always asked), and the broker can't name its target (`ref`: the call holds none)")
    );
    assert_eq!(refused(&rest(&src, "POST", "/repos/o/r/git/refs", None), "its body unread").status, 500);

    let create = |body: serde_json::Value| rest(&src, "POST", "/repos/o/r/releases", Some(body));
    presence_asked(&create(json!({ "tag_name": "v1" })), "releases.write", "POST /repos/o/r/releases", "v1");
    injected(&create(json!({ "tag_name": "v1", "draft": true })));
    let publish = rest(&src, "PATCH", "/repos/o/r/releases/5", Some(json!({ "draft": false })));
    presence_asked(&publish, "releases.write", "PATCH /repos/o/r/releases/5", "v1.2");
    assert!(src.fake.calls.borrow().contains(&"release /repos/o/r/releases/5".to_string()));
    injected(&rest(&src, "PATCH", "/repos/o/r/releases/5", Some(json!({ "name": "notes" }))));
    let r = refused(&rest(&src, "PATCH", "/repos/o/r/releases/6", Some(json!({ "draft": false }))), "can't name its target");
    assert!(r.reason.ends_with("(`{release_id}`: the release doesn't resolve to its `tag_name`)"), "{}", r.reason);
    refused(&rest(&fenced_src(None), "PATCH", "/repos/o/r/releases/5", Some(json!({ "draft": false }))), "doesn't resolve");
}

#[test]
fn presence_mutations_name_their_ref_resolved_by_the_home() {
    let state = fenced_state();
    let src = presence_src(None);
    let create = serde_json::json!({ "query": "mutation($i: CreateRefInput!) { createRef(input: $i) { ref { id } } }", "variables": { "i": { "repositoryId": "R_42", "name": "refs/tags/v1", "oid": "0" } } });
    presence_asked(&gql(&state, &src, create), "git.push", "graphql mutation createRef", "refs/tags/v1");
    let delete = |id: &str| serde_json::json!({ "query": format!("mutation {{ deleteRef(input: {{refId: \"{id}\"}}) {{ clientMutationId }} }}") });
    let key = presence_asked(&gql(&state, &src, delete("REF_1")), "git.push", "graphql mutation deleteRef", "refs/tags/v1");
    assert!(src.fake.calls.borrow().contains(&"ref REF_1".to_string()));
    injected(&gql(&state, &Granted(&src, vec![key]), delete("REF_1")));
    let r = refused(&gql(&state, &src, delete("REF_2")), "can't name its target");
    assert!(r.reason.ends_with("(`input.refId`: the ref doesn't resolve to its name)"), "{}", r.reason);
}

#[test]
fn presence_takes_no_rule_and_a_kept_answer_only_for_its_target() {
    let mut src = presence_src(None);
    src.src.home.get_mut("github-work").unwrap().rules = vec![rule("git.push", None, None, None)];
    let key = presence_asked(&rest(&src, "DELETE", TAG_V1, None), "git.push", &format!("DELETE {TAG_V1}"), "refs/tags/v1");

    injected(&rest(&Kept(&src, vec![kept("R-AAAAAAAAAAAA", &key, Kind::Instance)]), "DELETE", TAG_V1, None));
    let v2 = rest(&Kept(&src, vec![kept("R-AAAAAAAAAAAA", &key, Kind::Instance)]), "DELETE", "/repos/o/r/git/refs/tags/v2", None);
    presence_asked(&v2, "git.push", "DELETE /repos/o/r/git/refs/tags/v2", "refs/tags/v2");
    let scope_only = AskKey { presence: None, ..key.clone() };
    asked(&rest(&Kept(&src, vec![kept("R-AAAAAAAAAAAA", &scope_only, Kind::Instance)]), "DELETE", TAG_V1, None), "git.push", Some("o/r"));
    refused(&rest(&Kept(&src, vec![kept(DENIED, &key, Kind::Deny)]), "DELETE", TAG_V1, None), "denied for this instance");
}

#[test]
fn an_asked_scope_comes_before_its_presence() {
    let src = presence_src(Some(Access { ask: vec!["git.push".into()], ..Access::default() }));
    let scope = asked(&rest(&src, "DELETE", TAG_V1, None), "git.push", Some("o/r")).key.clone();
    assert_eq!(scope.presence, None);
    let next = rest(&Granted(&src, vec![scope.clone()]), "DELETE", TAG_V1, None);
    let presence = presence_asked(&next, "git.push", &format!("DELETE {TAG_V1}"), "refs/tags/v1");
    injected(&rest(&Granted(&src, vec![scope, presence]), "DELETE", TAG_V1, None));
    let deny = AskKey { presence: Some(PresenceAt { route: format!("DELETE {TAG_V1}"), target: "refs/tags/v1".into() }), ..asked(&rest(&src, "DELETE", TAG_V1, None), "git.push", Some("o/r")).key.clone() };
    refused(&rest(&Kept(&src, vec![kept(DENIED, &deny, Kind::Deny)]), "DELETE", TAG_V1, None), "denied for this instance");
}

#[test]
fn ref_targets_are_asked_only_for_tags_and_deletions() {
    use serde_json::json;
    let state = fenced_state();
    let mut src = presence_src(None);
    src.fake.refs.insert("REF_B".into(), "refs/heads/x".into());
    src.fake.nodes.insert("REF_B".into(), github::tests::repo(42, "o/r"));

    let refs = |r: &str| rest(&src, "POST", "/repos/o/r/git/refs", Some(json!({ "ref": r, "sha": "0" })));
    injected(&refs("refs/heads/x"));
    presence_asked(&refs("refs/tags/v1"), "git.push", "POST /repos/o/r/git/refs", "refs/tags/v1");
    refused(&refs("tags/v1"), "isn't a full ref");

    let create = |name: &str| {
        let q = "mutation($i: CreateRefInput!) { createRef(input: $i) { ref { id } } }";
        gql(&state, &src, json!({ "query": q, "variables": { "i": { "repositoryId": "R_42", "name": name, "oid": "0" } } }))
    };
    injected(&create("refs/heads/x"));
    presence_asked(&create("refs/tags/v1"), "git.push", "graphql mutation createRef", "refs/tags/v1");

    let by_id = |m: &str, id: &str| {
        gql(&state, &src, json!({ "query": format!("mutation {{ {m}(input: {{refId: \"{id}\", oid: \"0\"}}) {{ clientMutationId }} }}") }))
    };
    injected(&by_id("updateRef", "REF_B"));
    presence_asked(&by_id("updateRef", "REF_1"), "git.push", "graphql mutation updateRef", "refs/tags/v1");
    presence_asked(&by_id("deleteRef", "REF_B"), "git.push", "graphql mutation deleteRef", "refs/heads/x");
    refused(&by_id("updateRef", "REF_2"), "the ref doesn't resolve to its name");

    let o = rest(&src, "DELETE", "/repos/o/r/git/refs/heads/a/x", None);
    presence_asked(&o, "git.push", "DELETE /repos/o/r/git/refs/heads/a/x", "refs/heads/a/x");
    injected(&rest(&src, "PATCH", "/repos/o/r/git/refs/heads/a/x", None));
}

fn pushed(src: &dyn Sources, commands: Option<&[receive_pack::Command]>) -> Outcome {
    let head = format!("POST /o/r.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: 4\r\n\r\n", git_basic(GH));
    let head = parse_head(head.as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: "github.com".into(), port: 443 };
    let call = Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: commands, revocation: false };
    decide(&call, &fenced_state(), src)
}

#[test]
fn a_pushs_tags_and_deletions_are_asked_each_by_its_ref() {
    let src = presence_src(None);
    let (zero, one) = ("0".repeat(40), "1".repeat(40));
    let command = |old: &str, new: &str, name: &str| receive_pack::Command { old: old.into(), new: new.into(), name: name.into() };
    let route = "POST /o/r.git/git-receive-pack";
    injected(&pushed(&src, Some(&[command(&one, &one, "refs/heads/main"), command(&zero, &one, "refs/heads/new")])));
    injected(&pushed(&src, Some(&[])));

    let moved = [command(&zero, &one, "refs/tags/v1"), command(&one, &one, "refs/heads/main"), command(&one, &zero, "refs/heads/gone")];
    let tag = presence_asked(&pushed(&src, Some(&moved)), "git.push", route, "refs/tags/v1");
    let deletion = presence_asked(&pushed(&Granted(&src, vec![tag.clone()]), Some(&moved)), "git.push", route, "refs/heads/gone");
    injected(&pushed(&Granted(&src, vec![tag.clone(), deletion]), Some(&moved)));
    refused(&pushed(&Kept(&src, vec![kept(DENIED, &tag, Kind::Deny)]), Some(&moved)), "denied for this instance");
    assert_eq!(refused(&pushed(&src, None), "its commands unread").status, 500);
}

fn to_mcp(state: &State, src: &dyn Sources, method: &str, path: &str, extra: &str) -> Outcome {
    exchange_at(state, src, method, MCP_HOST, path, extra)
}

#[test]
fn a_bare_call_on_a_bare_route_is_injected_as_if_it_carried_the_phantom() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let src = Src { home: mcp_home(&claim), access: None };
    let header = Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() };
    for (method, path) in [("POST", "/mcp"), ("GET", "/mcp"), ("POST", "/mcp?session=1")] {
        let o = to_mcp(&state, &src, method, path, "");
        let i = injected(&o);
        assert_eq!((i.credential.as_str(), &i.slot), ("mcp-example-work", &header), "{method} {path}");
        assert_eq!((o.context.phantom, o.context.scope.as_deref()), (Some(Phantom::Bare), Some("mcp")), "{method} {path}");
    }
    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(OWN));
    assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-example-work", Some(Phantom::Own)));

    let o = to_mcp(&state, &src, "GET", "/.well-known/oauth-protected-resource/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "not a bare route: {:?}", o.action);
    assert_eq!(o.context.phantom, None);
    for extra in [bearer("a-real-token-of-the-users"), "Authorization: Basic dTpw\r\n".into()] {
        let o = to_mcp(&state, &src, "POST", "/mcp", &extra);
        assert_eq!(o.context.phantom, Some(Phantom::Replaced), "a sent slot isn't bare: {extra}");
    }

    let o = to_mcp(&state, &src, "DELETE", "/mcp", "");
    refused(&o, "`DELETE /mcp` is in no scope of the `mcp:example` claim (scope `other`), and the claim denies");
    assert_eq!(o.context.phantom, Some(Phantom::Bare));

    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(OTHER_CLAIM));
    assert_eq!((refused(&o, "the `anth` claim's phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let o = to_mcp(&state, &src, "POST", "/mcp", &format!("X-Api-Key: {OTHER_CLAIM}\r\n"));
    assert_eq!((refused(&o, "the `anth` claim's phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(FOREIGN));
    assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
}

#[test]
fn a_bare_call_with_no_credential_goes_uninjected_and_the_other_refusals_apply() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let none = Src { home: Home::default(), access: None };
    let o = to_mcp(&state, &none, "POST", "/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);
    assert_eq!((o.context.phantom, o.context.credential.as_deref()), (Some(Phantom::Bare), None));
    refused(&to_mcp(&state, &none, "POST", "/mcp", &bearer(OWN)), "no `mcp:example` credential granted to profile `work`");

    let mut private = claim.clone();
    private.pinned.upstreams[0].private = true;
    let o = to_mcp(&state_with(private), &none, "POST", "/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: true }), "{:?}", o.action);

    let unapproved = Src { home: Home::from([("mcp-example-work".to_string(), Entry::new("mcp:example", Some(vec!["work".into()])))]), access: None };
    refused(&to_mcp(&state, &unapproved, "POST", "/mcp", ""), "isn't approved for credential `mcp-example-work`");
    let narrowed = Src { home: mcp_home(&claim), access: Some(Access { scopes: vec!["other.x".into()], ..Access::default() }) };
    let r = refused(&to_mcp(&state, &narrowed, "POST", "/mcp", ""), "scope `mcp` isn't in `access.\"mcp:example\".scopes`");
    assert_eq!(r.todo.as_deref(), Some("add `mcp` to `access.\"mcp:example\".scopes` in the sandbox's config"));
}

#[test]
fn a_placed_claims_bare_call_goes_to_its_placer_when_granted_and_uninjected_when_not() {
    use crate::credentials::instance::ClaimState;
    let placed = |s: ClaimState| {
        let mut state = state_with(mcp());
        state.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(s));
        state
    };
    let o = to_mcp(&placed(ClaimState::Granted), &NoHome, "POST", "/mcp", "");
    assert!(matches!(o.action, Action::Relay), "{:?}", o.action);
    assert_eq!(o.context.phantom, Some(Phantom::Bare));
    let o = to_mcp(&placed(ClaimState::None), &NoHome, "POST", "/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);
    assert_eq!(o.context.phantom, Some(Phantom::Bare));
    let o = to_mcp(&placed(ClaimState::None), &NoHome, "GET", "/.well-known/oauth-protected-resource/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);

    let mut unanswered = state_with(mcp());
    unanswered.instances.get_mut("web-1").unwrap().placement = Some("P-0123456789AB".into());
    let o = to_mcp(&unanswered, &NoHome, "POST", "/mcp", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "no state yet: {:?}", o.action);
}

#[test]
fn a_foreign_token_on_a_bare_route_is_replaced_by_the_granted_credential() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let src = Src { home: mcp_home(&claim), access: None };
    let header = Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() };
    for extra in [bearer("sandbox-own-token"), "Authorization: Basic dTpw\r\n".into()] {
        let o = to_mcp(&state, &src, "POST", "/mcp", &extra);
        let i = injected(&o);
        assert_eq!((i.credential.as_str(), &i.slot), ("mcp-example-work", &header), "{extra}");
        assert_eq!((o.context.phantom, o.context.scope.as_deref()), (Some(Phantom::Replaced), Some("mcp")), "{extra}");
    }
    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(OWN));
    assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-example-work", Some(Phantom::Own)));

    let none = Src { home: Home::default(), access: None };
    let o = to_mcp(&state, &none, "POST", "/mcp", &bearer("sandbox-own-token"));
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);
    assert_eq!((o.context.phantom, o.context.credential.as_deref()), (Some(Phantom::Replaced), None));

    let o = to_mcp(&state, &src, "GET", "/.well-known/oauth-protected-resource/mcp", &bearer("sandbox-own-token"));
    assert!(matches!(o.action, Action::Uninjected { private: false }), "not a bare route: {:?}", o.action);
    assert_eq!(o.context.phantom, None);

    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(OTHER_CLAIM));
    assert_eq!((refused(&o, "the `anth` claim's phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
    let o = to_mcp(&state, &src, "POST", "/mcp", &bearer(FOREIGN));
    assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    let twice = format!("{}{}", bearer("sandbox-own-token"), bearer("another"));
    assert_eq!(refused(&to_mcp(&state, &src, "POST", "/mcp", &twice), "sent more than once").status, 400);

    let mut minted = state_with(claim.clone());
    let own = &mut minted.instances.get_mut("web-1").unwrap().claims[0];
    own.minted.insert(crate::credentials::instance::REFRESH_TOKEN.into(), "dsbx_mcp_refresh".into());
    let o = to_mcp(&minted, &src, "POST", "/mcp", &bearer("dsbx_mcp_refresh"));
    assert_eq!((refused(&o, "`refresh_token` phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::Own)));
}

#[test]
fn a_placed_claims_replaced_call_goes_to_its_placer_when_granted_and_uninjected_when_not() {
    use crate::credentials::instance::ClaimState;
    let placed = |s: ClaimState| {
        let mut state = state_with(mcp());
        state.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(s));
        state
    };
    let extra = bearer("sandbox-own-token");
    let o = to_mcp(&placed(ClaimState::Granted), &NoHome, "POST", "/mcp", &extra);
    assert!(matches!(o.action, Action::Relay), "{:?}", o.action);
    assert_eq!(o.context.phantom, Some(Phantom::Replaced));
    let o = to_mcp(&placed(ClaimState::None), &NoHome, "POST", "/mcp", &extra);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);
    assert_eq!(o.context.phantom, Some(Phantom::Replaced));

    let mut unanswered = state_with(mcp());
    unanswered.instances.get_mut("web-1").unwrap().placement = Some("P-0123456789AB".into());
    let o = to_mcp(&unanswered, &NoHome, "POST", "/mcp", &extra);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "no state yet: {:?}", o.action);
}

struct UnreadableHome;

impl Sources for UnreadableHome {
    fn home(&self) -> Result<Home> {
        anyhow::bail!("cannot read credentials.toml: denied")
    }
    fn access(&self, _: &Instance, _: &str) -> Result<Option<Access>> {
        Ok(None)
    }
}

struct UnreadableConfig(Home);

impl Sources for UnreadableConfig {
    fn home(&self) -> Result<Home> {
        Ok(self.0.clone())
    }
    fn access(&self, _: &Instance, _: &str) -> Result<Option<Access>> {
        anyhow::bail!("devsandboxes.toml: denied")
    }
}

#[track_caller]
fn auth_route_refused(o: &Outcome, wants: &str) -> Refusal {
    let r = refused(o, wants);
    assert_eq!((r.status, &o.context.shape), (400, &Some(Shape::Oauth {})), "{r:?}");
    r
}

#[test]
fn an_auth_route_of_a_resource_host_is_refused_while_a_credential_is_granted_or_unresolved() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let src = Src { home: mcp_home(&claim), access: None };
    for (method, path) in [("POST", "/token"), ("GET", "/authorize?x=1"), ("POST", "/register")] {
        let o = to_mcp(&state, &src, method, path, "Content-Length: 2\r\n");
        let r = auth_route_refused(&o, &format!("`{method} {}` on `{MCP_HOST}` is an auth route of the `mcp:example` claim", route::path_only(path)));
        assert_eq!((r.verdict, r.todo.as_deref()), ("refused", Some("devsandbox login mcp:example")), "{method} {path}");
        assert_eq!((o.context.phantom, o.context.credential.as_deref()), (None, Some("mcp-example-work")), "{method} {path}");
    }

    let unrecorded = Home::from([("mcp-example-work".to_string(), Entry::new("mcp:example", Some(vec!["work".into()])))]);
    let o = to_mcp(&state, &Src { home: unrecorded, access: None }, "POST", "/token", "");
    auth_route_refused(&o, "while a credential is granted");

    let o = to_mcp(&state, &UnreadableHome, "POST", "/token", "");
    let r = refused(&o, "refused while its credential can't be resolved: cannot read credentials.toml: denied");
    assert_eq!((r.status, &o.context.shape), (503, &Some(Shape::Oauth {})), "{r:?}");
    for home in [mcp_home(&claim), Home::default()] {
        let o = to_mcp(&state, &UnreadableConfig(home), "POST", "/token", "");
        let r = refused(&o, "refused while its credential can't be resolved: cannot read the instance's config: devsandboxes.toml: denied");
        assert_eq!((r.status, &o.context.shape), (503, &Some(Shape::Oauth {})), "{r:?}");
    }

    let mut two = mcp_home(&claim);
    two.insert("mcp-example-play".into(), two["mcp-example-work"].clone());
    let o = to_mcp(&state, &Src { home: two, access: None }, "POST", "/token", "");
    auth_route_refused(&o, "refused while its credential can't be resolved");
}

#[test]
fn an_auth_route_of_a_resource_host_goes_as_it_came_with_no_credential_granted() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let mut play = Entry::new("mcp:example", Some(vec!["play".into()]));
    play.approve(Version::of(&claim));
    let elsewhere = Home::from([("mcp-example-play".to_string(), play)]);
    for src in [Src { home: Home::default(), access: None }, Src { home: elsewhere, access: None }] {
        for (method, path) in [("POST", "/token"), ("GET", "/authorize?client_id=c&state=s"), ("POST", "/register")] {
            let o = to_mcp(&state, &src, method, path, "Content-Length: 2\r\n");
            assert!(matches!(o.action, Action::Uninjected { private: false }), "{method} {path}: {:?}", o.action);
            assert_eq!((o.context.phantom, o.context.credential.as_deref()), (None, None));
        }
        let o = to_mcp(&state, &src, "POST", "/token", &bearer("sandbox-own-token"));
        assert!(matches!(o.action, Action::Uninjected { private: false }), "a token not the phantom: {:?}", o.action);
    }
    let none = Src { home: Home::default(), access: None };
    let mut private = claim.clone();
    private.pinned.upstreams[0].private = true;
    let o = to_mcp(&state_with(private), &none, "POST", "/token", "");
    assert!(matches!(o.action, Action::Uninjected { private: true }), "{:?}", o.action);

    let o = to_mcp(&state, &none, "POST", "/register/abc", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a `{{var}}` auth route: {:?}", o.action);
    for (path, why) in [("/register/a%2Fb", "encoded"), ("/register/..", "dot-segment"), ("/register/%2e%2e", "encoded dot")] {
        auth_route_refused(&to_mcp(&state, &none, "POST", path, ""), why);
    }
    let src = Src { home: mcp_home(&claim), access: None };
    auth_route_refused(&to_mcp(&state, &src, "POST", "/register/abc", ""), "while a credential is granted");
}

#[test]
fn the_phantom_on_an_auth_route_is_a_leak_whatever_the_grant() {
    let claim = mcp();
    let state = state_with(claim.clone());
    for src in [Src { home: mcp_home(&claim), access: None }, Src { home: Home::default(), access: None }] {
        let o = to_mcp(&state, &src, "POST", "/register", &bearer(OWN));
        let r = auth_route_refused(&o, "the `mcp:example` claim's phantom was sent to `POST /register` on `mcp.example.com`, an auth route");
        assert_eq!((r.verdict, o.context.phantom), ("leak", Some(Phantom::Own)));
        let o = to_mcp(&state, &src, "POST", "/token", &bearer(OTHER_CLAIM));
        assert_eq!((auth_route_refused(&o, "the `anth` claim's phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
        let o = to_mcp(&state, &src, "POST", "/token", &bearer(FOREIGN));
        assert_eq!((auth_route_refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)));
    }
}

#[test]
fn a_placed_claims_auth_route_is_refused_when_granted_and_goes_as_it_came_when_not() {
    use crate::credentials::instance::ClaimState;
    let placed = |s: ClaimState| {
        let mut state = state_with(mcp());
        state.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(s));
        state
    };
    let o = to_mcp(&placed(ClaimState::Granted), &NoHome, "POST", "/token", "");
    let r = auth_route_refused(&o, "while a credential is granted");
    assert_eq!(r.todo.as_deref(), Some("devsandbox login mcp:example on the member that placed this sandbox"));
    let o = to_mcp(&placed(ClaimState::None), &NoHome, "POST", "/token", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "{:?}", o.action);
    let o = to_mcp(&placed(ClaimState::None), &NoHome, "POST", "/register", &bearer(OWN));
    assert_eq!(auth_route_refused(&o, "an auth route").verdict, "leak");

    let mut unanswered = state_with(mcp());
    unanswered.instances.get_mut("web-1").unwrap().placement = Some("P-0123456789AB".into());
    let o = to_mcp(&unanswered, &NoHome, "POST", "/token", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "no state yet: {:?}", o.action);
}

#[test]
fn off_its_auth_routes_a_resource_host_is_decided_as_before() {
    let claim = mcp();
    let state = state_with(claim.clone());
    let src = Src { home: mcp_home(&claim), access: None };
    let o = to_mcp(&state, &src, "POST", "/mcp", "");
    assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-example-work", Some(Phantom::Bare)));
    for path in ["/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-authorization-server"] {
        let o = to_mcp(&state, &src, "GET", path, "");
        assert!(matches!(o.action, Action::Uninjected { private: false }), "{path}: {:?}", o.action);
        assert_eq!(o.context.shape, claim.pinned.refusal, "{path}: the claim's shape, not OAuth's");
    }
    let o = to_mcp(&state, &src, "GET", "/token", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "another method: {:?}", o.action);
}

#[test]
fn the_shipped_mcp_claims_inject_bare_calls_capture_an_agents_login_and_pass_their_metadata() {
    use crate::credentials::instance::CLIENT_ID;
    let linear: &[(&str, &str)] = &[
        ("POST", "/mcp"),
        ("GET", "/mcp"),
        ("DELETE", "/mcp"),
        ("POST", "/mcp/readonly"),
        ("GET", "/mcp/readonly"),
        ("DELETE", "/mcp/readonly"),
    ];
    let notion: &[(&str, &str)] =
        &[("POST", "/mcp"), ("GET", "/mcp"), ("DELETE", "/mcp"), ("GET", "/sse"), ("POST", "/sse/message?sessionId=x")];
    let sentry: &[(&str, &str)] = &[
        ("POST", "/mcp"),
        ("GET", "/mcp"),
        ("DELETE", "/mcp"),
        ("POST", "/mcp/acme"),
        ("GET", "/mcp/acme"),
        ("DELETE", "/mcp/acme"),
        ("POST", "/mcp/acme/web"),
        ("GET", "/mcp/acme/web"),
        ("DELETE", "/mcp/acme/web"),
    ];
    let cloudflare: &[(&str, &str)] = &[("POST", "/mcp"), ("GET", "/mcp"), ("DELETE", "/mcp"), ("POST", "/mcp?codemode=false")];
    let intercom: &[(&str, &str)] =
        &[("POST", "/mcp"), ("GET", "/mcp"), ("DELETE", "/mcp"), ("GET", "/sse"), ("POST", "/sse/message?sessionId=x")];
    let paypal: &[(&str, &str)] =
        &[("POST", "/mcp"), ("GET", "/mcp"), ("DELETE", "/mcp"), ("GET", "/sse"), ("POST", "/sse/message?sessionId=6268ee51-7628-4c87-86d6-f64b98cafc71")];
    let stripe: &[(&str, &str)] = &[("POST", "/"), ("GET", "/")];
    let on_mcp = |host: &'static str, auth: &'static str, resource| {
        let metadata = ["/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-authorization-server"];
        (host, (host, auth), format!("https://{host}/mcp"), "/token", metadata.map(|p| (host, p)), resource)
    };
    for (kind, (host, (at, auth), resource_url, revoke, metadata, resource)) in [
        ("mcp:linear", on_mcp("mcp.linear.app", "", linear)),
        ("mcp:notion", on_mcp("mcp.notion.com", "", notion)),
        ("mcp:sentry", on_mcp("mcp.sentry.dev", "/oauth", sentry)),
        ("mcp:cloudflare", on_mcp("mcp.cloudflare.com", "", cloudflare)),
        ("mcp:intercom", on_mcp("mcp.intercom.com", "", intercom)),
        ("mcp:intercom-eu", on_mcp("mcp.eu.intercom.com", "", intercom)),
        ("mcp:paypal", on_mcp("mcp.paypal.com", "", paypal)),
        (
            "mcp:stripe",
            (
                "mcp.stripe.com",
                ("access.stripe.com", "/mcp/oauth2"),
                "https://mcp.stripe.com".to_string(),
                "/revoke",
                [("mcp.stripe.com", "/.well-known/oauth-protected-resource"), ("access.stripe.com", "/.well-known/oauth-authorization-server/mcp")],
                stripe,
            ),
        ),
    ] {
        let claim = crate::credentials::builtin::by_kind(kind).unwrap().clone();
        let name = format!("{}-work", kind.replace(':', "-"));
        let mut e = Entry::new(kind, Some(vec!["work".into()]));
        e.approve(Version::of(&claim));
        let granted = Src { home: Home::from([(name.clone(), e)]), access: None };
        let none = Src { home: Home::default(), access: None };
        let state = state_with(claim.clone());
        let uninjected = |o: &Outcome, what: &str| assert!(matches!(o.action, Action::Uninjected { private: false }), "{kind}: {what}: {:?}", o.action);

        for &(method, path) in resource {
            let o = exchange_at(&state, &granted, method, host, path, "");
            assert_eq!((injected(&o).credential.as_str(), o.context.phantom), (name.as_str(), Some(Phantom::Bare)), "{kind}: {method} {path}");
            assert_eq!(o.context.scope.as_deref(), Some("mcp"));
            uninjected(&exchange_at(&state, &none, method, host, path, ""), path);
            let o = exchange_at(&state, &granted, method, host, path, &bearer("sandbox-own-token"));
            assert_eq!((injected(&o).credential.as_str(), o.context.phantom), (name.as_str(), Some(Phantom::Replaced)), "{kind}: {method} {path}");
        }
        let (authorize, register, token) = (format!("{auth}/authorize?client_id=c"), format!("{auth}/register"), format!("{auth}/token"));
        let o = exchange_at(&state, &granted, "GET", at, &authorize, "");
        let r = auth_route_refused(&o, &format!("`GET {auth}/authorize` on `{at}` is an auth route of the `{kind}` claim"));
        assert_eq!(r.todo, Some(format!("devsandbox login {kind}")), "{kind}: the authorize URL is the opener's, never a call");
        uninjected(&exchange_at(&state, &none, "GET", at, &authorize, ""), "authorize");

        let mut minted = state_with(claim.clone());
        let client = format!("dsbx_{}_ownclient", kind.replace(':', "_"));
        minted.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), client.clone());
        for (src, what) in [(&granted, "granted"), (&none, "none granted")] {
            let o = exchange_at(&state, src, "POST", at, &register, REGISTRATION);
            assert_eq!(registered(&o).phantom, OWN, "{kind}: {what}: the agent's registration gets a phantom client");
            let o = exchange_at(&state, src, "POST", at, &token, REGISTRATION);
            assert!(exchanged(&o).clients.is_empty(), "{kind}: {what}: no phantom client, as Codex's client metadata document login has");
        }
        let o = exchange_at(&minted, &granted, "POST", at, &token, REGISTRATION);
        let x = exchanged(&o);
        assert_eq!((x.credential.as_str(), x.expect, x.clients.clone(), x.endpoint), (name.as_str(), home::Expect::Replace, vec![client.clone()], claim::Endpoint::Token), "{kind}");
        assert_eq!((x.brokered.resource.as_deref(), x.builtin.is_some()), (Some(resource_url.as_str()), true), "{kind}");
        let o = exchange_at(&minted, &none, "POST", at, &token, REGISTRATION);
        let x = exchanged(&o);
        assert_eq!((x.credential.as_str(), x.expect, x.profiles.clone()), (kind, home::Expect::New, Some(vec!["work".to_string()])), "{kind}: a new credential, granted to the profile");

        let hint = claim.pinned.revoke.clone().unwrap();
        let logout = format!("an agent's logout doesn't revoke the host's `{kind}` login: revoke it at the provider ({hint}), or remove the credential on the host");
        for (state, src, todo) in [(&minted, &granted, name.as_str()), (&state, &granted, name.as_str()), (&minted, &none, "<credential>")] {
            let o = revoking_at(state, src, at, &format!("{auth}{revoke}"), revoke == "/token");
            let r = auth_route_refused(&o, &logout);
            assert_eq!((r.oauth_error, r.todo), (Some("unsupported_token_type"), Some(format!("devsandbox access revoke {todo}"))), "{kind}");
        }
        for (on, path) in metadata {
            uninjected(&exchange_at(&state, &granted, "GET", on, path, ""), path);
            uninjected(&exchange_at(&state, &none, "GET", on, path, ""), path);
        }
        for on in [host, at] {
            uninjected(&exchange_at(&state, &granted, "GET", on, "/elsewhere", ""), "a path off the list");
            refused(&exchange_at(&state, &granted, "GET", on, "/elsewhere", &bearer(OWN)), "and the claim denies");
        }
        let o = exchange_at(&state, &granted, "POST", at, &token, &bearer(OWN));
        assert_eq!(auth_route_refused(&o, "an auth route").verdict, "leak", "{kind}");
    }
}

#[test]
fn mcp_stripes_auth_server_holds_its_auth_routes_and_like_every_upstream_the_claims_resource_routes() {
    let claim = crate::credentials::builtin::by_kind("mcp:stripe").unwrap().clone();
    let mut e = Entry::new("mcp:stripe", Some(vec!["work".into()]));
    e.approve(Version::of(&claim));
    let granted = Src { home: Home::from([("mcp-stripe-work".to_string(), e)]), access: None };
    let state = state_with(claim.clone());
    let o = exchange_at(&state, &granted, "POST", "access.stripe.com", "/mcp/oauth2/token", &bearer(OWN));
    let r = auth_route_refused(&o, "the `mcp:stripe` claim's phantom was sent to `POST /mcp/oauth2/token` on `access.stripe.com`, an auth route");
    assert_eq!((r.verdict, o.context.phantom), ("leak", Some(Phantom::Own)));
    let o = revoking_at(&state, &granted, "access.stripe.com", "/mcp/oauth2/revoke", false);
    assert_eq!((auth_route_refused(&o, "an agent's logout").oauth_error, o.context.scope.as_deref()), (Some("unsupported_token_type"), Some("login")));
    for path in ["/mcp/oauth2/register", "/mcp/oauth2/token", "/mcp/oauth2/revoke"] {
        let o = exchange_at(&state, &granted, "POST", "mcp.stripe.com", path, "");
        assert!(matches!(o.action, Action::Uninjected { private: false }), "not an auth route on the resource host: {path}: {:?}", o.action);
    }
    let o = exchange_at(&state, &granted, "GET", "access.stripe.com", "/mcp/oauth2/authorize?client_id=c", "");
    auth_route_refused(&o, "while a credential is granted");
    let o = exchange_at(&state, &granted, "GET", "access.stripe.com", "/", "");
    assert_eq!(
        (injected(&o).credential.as_str(), o.context.phantom),
        ("mcp-stripe-work", Some(Phantom::Bare)),
        "a claim's routes hold on each of its upstreams, so `/` on the auth server is a resource route too"
    );
}

#[test]
fn mcp_atlassian_injects_bare_calls_on_its_v2_path_and_holds_no_auth_route_to_refuse_or_capture() {
    const HOST: &str = "mcp.atlassian.com";
    let claim = crate::credentials::builtin::by_kind("mcp:atlassian").unwrap().clone();
    let mut e = Entry::new("mcp:atlassian", Some(vec!["work".into()]));
    e.approve(Version::of(&claim));
    let granted = Src { home: Home::from([("mcp-atlassian-work".to_string(), e)]), access: None };
    let none = Src { home: Home::default(), access: None };
    let state = state_with(claim.clone());
    let uninjected = |o: &Outcome, what: &str| assert!(matches!(o.action, Action::Uninjected { private: false }), "{what}: {:?}", o.action);
    for method in ["POST", "GET", "DELETE"] {
        let o = exchange_at(&state, &granted, method, HOST, "/v2/mcp", "");
        assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-atlassian-work", Some(Phantom::Bare)), "{method}");
        assert_eq!(o.context.scope.as_deref(), Some("mcp"));
        uninjected(&exchange_at(&state, &none, method, HOST, "/v2/mcp", ""), method);
        let o = exchange_at(&state, &granted, method, HOST, "/v2/mcp", &bearer("sandbox-own-token"));
        assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-atlassian-work", Some(Phantom::Replaced)), "{method}");
        let o = exchange_at(&state, &none, method, HOST, "/v2/mcp", &bearer("sandbox-own-token"));
        uninjected(&o, &format!("none granted: {method}: a sandbox's own token goes as it came"));
    }
    let off_route = [
        ("GET", "/v1/authorize?client_id=c"),
        ("POST", "/v1/register"),
        ("POST", "/v1/token"),
        ("POST", "/v1/mcp"),
        ("GET", "/v1/sse"),
        ("GET", "/.well-known/oauth-protected-resource/v2/mcp"),
        ("GET", "/.well-known/oauth-authorization-server"),
    ];
    for (method, path) in off_route {
        for (src, what) in [(&granted, "granted"), (&none, "none granted")] {
            uninjected(&exchange_at(&state, src, method, HOST, path, ""), &format!("{what}: {method} {path}"));
        }
        let o = exchange_at(&state, &granted, method, HOST, path, &bearer(OWN));
        refused(&o, "and the claim denies");
        assert_eq!(o.context.shape, claim.pinned.refusal, "{method} {path}: the claim's shape, never an auth route's");
    }
    for (src, what) in [(&granted, "granted"), (&none, "none granted")] {
        let o = revoking_at(&state, src, HOST, "/v1/token", true);
        uninjected(&o, &format!("{what}: a logout at the legacy OAuth server is no auth route's"));
    }
}

#[track_caller]
fn registered(o: &Outcome) -> &Register {
    match &o.action {
        Action::Register(r) => r,
        other => panic!("want the registration, got {other:?}"),
    }
}

const REGISTRATION: &str = "Content-Type: application/json\r\nContent-Length: 2\r\n";

#[test]
fn a_registration_on_a_registered_client_claim_is_the_brokers_whether_or_not_a_credential_is_granted() {
    let claim = mcp_registered();
    let state = state_with(claim.clone());
    let granted = Src { home: mcp_home(&claim), access: None };
    for src in [&granted as &dyn Sources, &Src { home: Home::default(), access: None }, &UnreadableHome] {
        let o = to_mcp(&state, src, "POST", "/register", REGISTRATION);
        let r = registered(&o);
        assert_eq!((r.phantom.as_str(), r.prefix.as_deref()), (OWN, None));
        assert_eq!((&o.context.shape, o.context.scope.as_deref()), (&Some(Shape::Oauth {}), Some("login")));
        assert_eq!((o.context.phantom, o.context.credential.as_deref()), (None, None), "the home is never read");
    }
    for (method, path) in [("POST", "/register/abc"), ("GET", "/authorize?client_id=c")] {
        let o = to_mcp(&state, &granted, method, path, REGISTRATION);
        auth_route_refused(&o, "while a credential is granted");
    }
    let o = to_mcp(&state, &granted, "GET", "/register", "");
    assert!(matches!(o.action, Action::Uninjected { private: false }), "no auth route: {:?}", o.action);

    let unregistered = state_with(mcp());
    let o = to_mcp(&unregistered, &granted, "POST", "/register", REGISTRATION);
    auth_route_refused(&o, "`POST /register` on `mcp.example.com` is an auth route of the `mcp:example` claim");
    let o = to_mcp(&unregistered, &Src { home: Home::default(), access: None }, "POST", "/register", REGISTRATION);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a claim without a registered client: {:?}", o.action);
}

#[test]
fn a_phantom_on_a_registration_is_a_leak_and_a_phantom_client_counts_as_a_phantom() {
    use crate::credentials::instance::CLIENT_ID;
    let claim = mcp_registered();
    let mut state = state_with(claim.clone());
    let (client, theirs) = ("dsbx_mcp_example_ownclient", "dsbx_mcp_example_theirclient");
    state.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), client.into());
    state.instances.get_mut("other").unwrap().claims[0].minted.insert(CLIENT_ID.into(), theirs.into());
    for src in [Src { home: mcp_home(&claim), access: None }, Src { home: Home::default(), access: None }] {
        let o = to_mcp(&state, &src, "POST", "/register", &format!("{REGISTRATION}{}", bearer(OWN)));
        let r = auth_route_refused(&o, "the `mcp:example` claim's phantom was sent to `POST /register` on `mcp.example.com`, an auth route");
        assert_eq!((r.verdict, o.context.phantom), ("leak", Some(Phantom::Own)));
        let o = to_mcp(&state, &src, "POST", "/register", &bearer(OTHER_CLAIM));
        assert_eq!((auth_route_refused(&o, "the `anth` claim's phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::OtherClaim)));
        for path in ["/register", "/mcp"] {
            let o = to_mcp(&state, &src, "POST", path, &bearer(client));
            assert_eq!((refused(&o, "claim's `client_id` phantom was sent").verdict, o.context.phantom), ("leak", Some(Phantom::Own)), "{path}");
            let o = to_mcp(&state, &src, "POST", path, &bearer(theirs));
            assert_eq!((refused(&o, "another instance's phantom").verdict, o.context.phantom), ("leak", Some(Phantom::Foreign)), "{path}");
        }
    }
}

const CIMD_CLIENT: &str = "https://chatgpt.com/oauth/codex/client.json";

#[test]
fn an_agent_client_a_login_named_is_no_phantom_and_no_leak_in_a_slot() {
    let claim = mcp_registered();
    let mut state = state_with(claim.clone());
    state.instances.get_mut("web-1").unwrap().claims[0].agent_clients = vec![CIMD_CLIENT.into()];
    state.instances.get_mut("other").unwrap().claims[0].agent_clients = vec![CIMD_CLIENT.into()];
    assert!(!state.instances["web-1"].claims[0].phantoms().any(|p| p == CIMD_CLIENT));
    let o = to_mcp(&state, &Src { home: mcp_home(&claim), access: None }, "POST", "/mcp", &bearer(CIMD_CLIENT));
    assert_eq!((injected(&o).credential.as_str(), o.context.phantom), ("mcp-example-work", Some(Phantom::Replaced)), "a foreign token, replaced");
}

#[test]
fn a_placed_claims_registration_reaching_this_hosts_policy_is_refused_never_answered_here() {
    use crate::credentials::instance::ClaimState;
    for s in [ClaimState::Granted, ClaimState::None] {
        let mut state = state_with(mcp_registered());
        state.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(s));
        let o = to_mcp(&state, &NoHome, "POST", "/register", REGISTRATION);
        let r = refused(&o, "a `mcp:example` client registration of a placed instance reached this host");
        assert_eq!((r.status, &o.context.shape), (500, &Some(Shape::Oauth {})), "{s:?}");
    }
}

#[test]
fn a_registered_client_claims_token_endpoint_is_the_exchange_for_the_phantom_client_whether_or_not_a_credential_is_granted() {
    use crate::credentials::instance::CLIENT_ID;
    let claim = mcp_registered();
    let mut state = state_with(claim.clone());
    let client = "dsbx_mcp_example_ownclient";
    state.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), client.into());
    let token = |state: &State, src: &dyn Sources, method: &str, path: &str, extra: &str| to_mcp(state, src, method, path, extra);

    let o = token(&state, &Src { home: mcp_home(&claim), access: None }, "POST", "/token", REGISTRATION);
    let x = exchanged(&o);
    assert_eq!((x.credential.as_str(), x.expect, x.clients.clone(), x.endpoint), ("mcp-example-work", home::Expect::Replace, vec![client.to_string()], claim::Endpoint::Token));
    assert_eq!((x.phantom.as_str(), x.brokered.token.as_str()), (OWN, "https://mcp.example.com/token"));
    assert_eq!((&o.context.shape, o.context.scope.as_deref(), o.context.credential.as_deref()), (&Some(Shape::Oauth {}), Some("login"), Some("mcp-example-work")));
    let o = token(&state, &Src { home: Home::default(), access: None }, "POST", "/token", REGISTRATION);
    refused(&o, "isn't approved for credential `mcp:example`");
    assert_eq!((o.context.scope.as_deref(), o.context.credential.as_deref()), (Some("login"), Some("mcp:example")), "decided as a new login, none granted");

    state.instances.get_mut("web-1").unwrap().claims[0].agent_clients = vec![CIMD_CLIENT.into()];
    let o = token(&state, &Src { home: mcp_home(&claim), access: None }, "POST", "/token", REGISTRATION);
    assert_eq!(exchanged(&o).clients, [client, CIMD_CLIENT], "the phantom client and the agent clients its logins named");
    let unregistered = state_with(claim.clone());
    let o = token(&unregistered, &Src { home: mcp_home(&claim), access: None }, "POST", "/token", REGISTRATION);
    assert!(exchanged(&o).clients.is_empty(), "no phantom client: the exchange checks the flow's agent client");

    let granted = Src { home: mcp_home(&claim), access: None };
    auth_route_refused(&token(&state, &granted, "GET", "/authorize?client_id=c", REGISTRATION), "while a credential is granted");
    let o = token(&state, &granted, "POST", "/token", &format!("{REGISTRATION}{}", bearer(OWN)));
    assert_eq!(auth_route_refused(&o, "an auth route").verdict, "leak", "the leak checks come first");
    let o = token(&state, &granted, "POST", "/token", &bearer(client));
    assert_eq!(refused(&o, "claim's `client_id` phantom was sent").verdict, "leak");

    let pinned = state_with(mcp());
    auth_route_refused(&token(&pinned, &granted, "POST", "/token", REGISTRATION), "while a credential is granted");
}

#[test]
fn a_placed_claims_token_exchange_reaching_this_hosts_policy_is_refused_never_decided_here() {
    use crate::credentials::instance::ClaimState;
    for s in [ClaimState::Granted, ClaimState::None] {
        let mut state = state_with(mcp_registered());
        state.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(s));
        let o = to_mcp(&state, &NoHome, "POST", "/token", REGISTRATION);
        let r = refused(&o, "a placed instance reached this host's home");
        assert_eq!((r.status, &o.context.shape), (500, &Some(Shape::Oauth {})), "{s:?}");
    }
}

#[test]
fn a_query_on_a_registered_client_claims_registration_or_token_endpoint_is_refused_whatever_the_grant() {
    use crate::credentials::instance::CLIENT_ID;
    let claim = mcp_registered();
    let mut state = state_with(claim.clone());
    state.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), "dsbx_mcp_example_ownclient".into());
    let granted = Src { home: mcp_home(&claim), access: None };
    let none = Src { home: Home::default(), access: None };
    for src in [&granted as &dyn Sources, &none, &UnreadableHome] {
        for path in ["/token?x=1", "/token?", "/register?x=1", "/register?"] {
            let o = to_mcp(&state, src, "POST", path, REGISTRATION);
            let r = auth_route_refused(&o, "with a query: the `mcp:example` claim's registration and token endpoints take none");
            assert_eq!(o.context.credential, None, "{path}: decided before the home");
            assert!(r.reason.contains(&format!("`POST {}`", route::path_only(path))), "{r:?}");
        }
    }
    let o = to_mcp(&state_with(mcp()), &none, "POST", "/token?x=1", REGISTRATION);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a claim without a registered client: as before: {:?}", o.action);
}

fn revoking_at(state: &State, src: &dyn Sources, host: &str, path: &str, revocation: bool) -> Outcome {
    let head = parse_head(format!("POST {path} HTTP/1.1\r\nHost: {host}\r\n{REGISTRATION}\r\n").as_bytes()).unwrap();
    let header = ProxyHeader::Intercept { host: host.into(), port: 443 };
    decide(&Call { caller: &caller(), header: &header, head: &head, lfs: None, graphql: None, body: None, push: None, revocation }, state, src)
}

const LOGOUT: &str = "an agent's logout doesn't revoke the host's `mcp:example` login: revoke it in the provider's connected apps, or remove the credential on the host";

#[track_caller]
fn logout_refused(o: &Outcome, todo: &str) {
    let r = auth_route_refused(o, LOGOUT);
    assert_eq!((r.verdict, r.oauth_error, r.todo.as_deref()), ("refused", Some("unsupported_token_type"), Some(todo)), "{r:?}");
    assert_eq!(o.context.scope.as_deref(), Some("login"));
}

#[test]
fn a_revocation_on_a_registered_client_claims_token_endpoint_is_refused_whatever_the_grant_or_client() {
    use crate::credentials::instance::CLIENT_ID;
    let mut two = mcp_home(&mcp_registered());
    two.insert("mcp-example-play".into(), two["mcp-example-work"].clone());
    let mut not_granted = Entry::new("mcp:example", Some(vec!["play".into()]));
    not_granted.approve(Version::of(&mcp_registered()));
    for claim in [mcp_registered(), mcp_revoking("/token"), mcp_revoking("/revoke")] {
        let granted = Src { home: mcp_home(&claim), access: None };
        let elsewhere = Src { home: Home::from([("mcp:example".to_string(), not_granted.clone())]), access: None };
        let unresolved = Src { home: two.clone(), access: None };
        for minted in [true, false] {
            let mut state = state_with(claim.clone());
            if minted {
                state.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), "dsbx_mcp_example_ownclient".into());
            }
            let o = revoking_at(&state, &granted, MCP_HOST, "/token", true);
            logout_refused(&o, "devsandbox access revoke mcp-example-work");
            assert_eq!(o.context.credential.as_deref(), Some("mcp-example-work"));
            let none = Src { home: Home::default(), access: None };
            for src in [&none as &dyn Sources, &elsewhere, &unresolved, &UnreadableHome, &UnreadableConfig(mcp_home(&claim))] {
                let o = revoking_at(&state, src, MCP_HOST, "/token", true);
                logout_refused(&o, "devsandbox access revoke <credential>");
                assert_eq!(o.context.credential, None);
            }
        }
        let mut state = state_with(claim.clone());
        state.instances.get_mut("web-1").unwrap().claims[0].minted.insert(CLIENT_ID.into(), "dsbx_mcp_example_ownclient".into());
        let o = revoking_at(&state, &granted, MCP_HOST, "/token", false);
        let x = exchanged(&o);
        assert_eq!((x.credential.as_str(), x.clients.clone()), ("mcp-example-work", vec!["dsbx_mcp_example_ownclient".to_string()]), "a code exchange or refresh: as before");
        assert_eq!(registered(&revoking_at(&state, &Src { home: Home::default(), access: None }, MCP_HOST, "/register", false)).phantom, OWN);
        let o = revoking_at(&state, &granted, MCP_HOST, "/token?x=1", true);
        auth_route_refused(&o, "with a query");
    }
    let o = revoking_at(&state_with(mcp()), &Src { home: Home::default(), access: None }, MCP_HOST, "/token", true);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a claim without a registered client: as before: {:?}", o.action);
}

#[test]
fn any_post_to_a_registered_client_claims_own_revocation_endpoint_is_refused_whatever_the_grant() {
    let claim = mcp_revoking("/revoke");
    let state = state_with(claim.clone());
    let granted = Src { home: mcp_home(&claim), access: None };
    let none = Src { home: Home::default(), access: None };
    for path in ["/revoke", "/revoke?x=1"] {
        logout_refused(&revoking_at(&state, &granted, MCP_HOST, path, false), "devsandbox access revoke mcp-example-work");
        logout_refused(&revoking_at(&state, &none, MCP_HOST, path, false), "devsandbox access revoke <credential>");
        logout_refused(&revoking_at(&state, &none, MCP_HOST, path, true), "devsandbox access revoke <credential>");
    }
    let mut own = mcp_home(&claim);
    own.get_mut("mcp-example-work").unwrap().for_.insert("work".into(), crate::credentials::home::ProfileSecret::default());
    let o = revoking_at(&state, &Src { home: own, access: None }, MCP_HOST, "/revoke", false);
    logout_refused(&o, "devsandbox access revoke mcp-example-work@work");
    assert_eq!(o.context.credential.as_deref(), Some("mcp-example-work@work"), "the profile's own secret");
    let o = to_mcp(&state, &none, "POST", "/revoke", &format!("{REGISTRATION}{}", bearer(OWN)));
    assert_eq!(auth_route_refused(&o, "an auth route").verdict, "leak", "the leak checks come first");

    let mut placed = state_with(claim.clone());
    placed.instances.get_mut("web-1").unwrap().claims.iter_mut().for_each(|c| c.state = Some(crate::credentials::instance::ClaimState::Granted));
    logout_refused(&revoking_at(&placed, &NoHome, MCP_HOST, "/revoke", false), "devsandbox access revoke <credential> on the member that placed this sandbox");

    let unregistered = {
        let mut v = mcp_value();
        v["upstreams"][0]["authRoutes"].as_array_mut().unwrap().push("POST /revoke".into());
        claim::parse_test_builtin("mcp:example", &v).unwrap()
    };
    let o = revoking_at(&state_with(unregistered), &none, MCP_HOST, "/revoke", false);
    assert!(matches!(o.action, Action::Uninjected { private: false }), "a claim without a registered client: as before: {:?}", o.action);
}

