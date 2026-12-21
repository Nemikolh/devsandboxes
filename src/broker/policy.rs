//! The broker's decision per request
//! (docs/architecture/credentials/broker.md, *Policy*): [`decide`] answers
//! each call with one [`Action`], the first refusal winning, and
//! [`admit_connect`] admits an intercepted `CONNECT` before its TLS.
//!
//! Pure over the instance records, the parsed head and [`Sources`] (the
//! home's `credentials.toml`, the instance's config `access`, the fences'
//! lookups, the kept answers), read on demand, so a config or grant edit
//! applies to the next call. It never holds a call nor writes a file: an
//! ask is returned for the caller to hold and decide again
//! ([`Action::Ask`]). Once the credential is found, the home's approved
//! copy of the claim rules, never the instance's. A placed instance's claim
//! stops at its phantom: this host's home is never read for it
//! ([`read_sources`]), its call relayed to the member that placed it
//! ([`Action::Relay`]) or refused.

use anyhow::Result;

use super::asks::{self, Ask, AskKey, PresenceAt};
use super::github::{self, Place};
use super::graphql;
use super::head::{Framing, RequestHead, header_indices};
use super::orgs;
use super::presence;
use super::receive_pack;
use super::redact;
use super::refusal::Refusal;
use super::route::{self, Scoped};
use crate::config::Access;
use crate::credentials::answers::{Kind, Remembered};
use super::exchange;
use crate::credentials::claim::{self, Brokered, BrowserRefused, Mode, Pinned, Refusal as Shape, Slot};
use crate::credentials::fence;
use crate::credentials::home::{self, Home};
use crate::credentials::instance::{self, ClaimState, InstanceClaim};
use crate::credentials::jwt;
use crate::credentials::store::Record;
use crate::credentials::{SecretKey, toml_key};
use crate::devsbd::bridge::Caller;
use crate::devsbd::proto::ProxyHeader;
use crate::state::{Instance, State};

const FENCED_OTHER: &str = "and a repo-fenced claim never asks for one";
const DENIED_OTHER: &str = "and the claim denies every route it doesn't name";

pub trait Sources {
    fn home(&self) -> Result<Home>;
    fn access(&self, instance: &Instance, kind: &str) -> Result<Option<Access>>;
    fn github(&self) -> Option<&dyn github::Lookup> {
        None
    }
    fn orgs(&self) -> Option<&dyn orgs::Lookup> {
        None
    }
    fn granted(&self, _key: &AskKey) -> bool {
        false
    }
    fn remembered(&self, _key: &AskKey) -> Result<Option<Remembered>> {
        Ok(None)
    }
    fn secret(&self, _name: &str) -> Result<Option<Record>> {
        Ok(None)
    }
    fn for_placement(&self) -> bool {
        false
    }
}

pub struct Call<'a> {
    pub caller: &'a Caller,
    pub header: &'a ProxyHeader,
    pub head: &'a RequestHead,
    pub lfs: Option<route::LfsOp>,
    pub graphql: Option<&'a graphql::Operation>,
    pub body: Option<&'a serde_json::Value>,
    pub push: Option<&'a [receive_pack::Command]>,
    pub revocation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phantom {
    Own,
    Bare,
    Replaced,
    OtherClaim,
    Foreign,
}

impl Phantom {
    pub fn marker(self) -> &'static str {
        match self {
            Phantom::Own => "own",
            Phantom::Bare => "bare",
            Phantom::Replaced => "replaced",
            Phantom::OtherClaim => "other-claim",
            Phantom::Foreign => "foreign",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Context {
    pub incarnation: Option<String>,
    pub kind: Option<String>,
    pub credential: Option<String>,
    pub scope: Option<String>,
    pub phantom: Option<Phantom>,
    pub listeners: Vec<(String, u16)>,
    pub shape: Option<Shape>,
    pub outside: Option<String>,
    pub search: bool,
    pub public_only: bool,
    pub on_placer: bool,
}

#[derive(Debug)]
pub enum Action {
    Refuse(Refusal),
    Uninjected { private: bool },
    Inject(Box<Injection>),
    Outside { slot: Slot, private: bool },
    Ask(Box<Ask>),
    Exchange(Box<Exchange>),
    Register(Box<Register>),
    Relay,
}

#[derive(Debug)]
pub struct Register {
    pub phantom: String,
    pub prefix: Option<String>,
}

#[derive(Debug)]
pub struct Exchange {
    pub credential: String,
    pub new: bool,
    pub profiles: Option<Vec<String>>,
    pub brokered: Brokered,
    pub clients: Vec<String>,
    pub endpoint: claim::Endpoint,
    pub builtin: Option<String>,
    pub note: Option<String>,
    pub phantom: String,
    pub prefix: Option<String>,
    pub replaces: Option<String>,
    pub read_at: u64,
    pub sandbox: String,
}

impl Exchange {
    pub fn pinned_client(&self) -> &str {
        self.brokered.client_id.as_deref().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Need {
    scope: String,
    repo: Option<String>,
    repo_less: bool,
    other: bool,
}

#[derive(Debug)]
pub struct Injection {
    pub credential: String,
    pub slot: Slot,
    pub claim: Pinned,
    pub private: bool,
    pub lfs: Option<u16>,
    pub expires_at: Option<u64>,
    pub path: Option<String>,
    pub orgs: Option<OrgList>,
    pub read_fence: Option<std::collections::BTreeSet<u64>>,
    pub fence_names: Option<std::collections::BTreeSet<String>>,
    pub repo_list: Option<RepoList>,
    pub scrub: Option<std::collections::BTreeSet<u64>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoList {
    pub list: github::lists::List,
    pub ids: std::collections::BTreeSet<u64>,
    pub names: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgList {
    pub fields: Vec<String>,
    pub allowed: Vec<String>,
}

#[derive(Debug)]
pub struct Outcome {
    pub context: Context,
    pub action: Action,
}

pub fn decide(call: &Call<'_>, state: &State, sources: &dyn Sources) -> Outcome {
    let mut context = Context { on_placer: sources.for_placement(), ..Context::default() };
    let action = match steps(call, state, sources, &mut context) {
        Ok(action) => action,
        Err(mut r) => {
            r.credential = context.credential.clone();
            r.scope = context.scope.clone();
            Action::Refuse(on_placer_todo(r, context.on_placer))
        }
    };
    Outcome { context, action }
}

pub const ON_PLACER: &str = "on the member that placed this sandbox";

pub fn on_placer_todo(r: Refusal, on_placer: bool) -> Refusal {
    match (on_placer, r.verdict, &r.request, r.todo) {
        (true, "pending", Some(id), Some(_)) => {
            let todo = Some(format!("devsbd access wait {id}, then retry; {ON_PLACER}: devsandbox access approve {id}"));
            Refusal { todo, ..r }
        }
        (true, _, _, Some(todo)) => Refusal { todo: Some(format!("{todo} {ON_PLACER}")), ..r },
        (_, _, _, todo) => Refusal { todo, ..r },
    }
}

pub fn placed(inst: &Instance, claim: &InstanceClaim) -> Option<ClaimState> {
    (inst.placement.is_some() || claim.state.is_some()).then(|| claim.state.unwrap_or(ClaimState::None))
}

fn internal(why: impl std::fmt::Display) -> Refusal {
    Refusal::new(500, "error", why.to_string())
}

fn record<'a>(state: &'a State, caller: &Caller) -> Result<&'a Instance, Refusal> {
    let Caller { instance: key, instance_id } = caller;
    state
        .instances
        .get(key)
        .filter(|i| i.instance_id == *instance_id)
        .ok_or_else(|| Refusal::refused(format!("instance `{key}` has no record on this host")))
}

fn known<'a>(state: &'a State, caller: &Caller) -> Result<&'a Instance, Refusal> {
    let key = &caller.instance;
    let inst = record(state, caller)?;
    if inst.claims.is_empty() {
        return Err(Refusal::refused(format!("instance `{key}` claims no credential")));
    }
    Ok(inst)
}

pub fn intercept_claim<'a>(inst: &'a Instance, host: &str, port: u16) -> Option<&'a InstanceClaim> {
    if port != 443 {
        return None;
    }
    inst.claims.iter().find(|c| {
        claim::from_canonical(&c.claim)
            .is_ok_and(|(_, p)| p.mode == Mode::Intercept && p.upstreams.iter().any(|u| u.host == host))
    })
}

pub fn admit_intercept<'a>(state: &'a State, caller: &Caller, host: &str, port: u16) -> Result<&'a InstanceClaim, Refusal> {
    let inst = known(state, caller)?;
    intercept_claim(inst, host, port).ok_or_else(|| {
        Refusal::refused(format!("`{host}:{port}` is no intercepted upstream of instance `{}`", caller.instance))
    })
}

#[derive(Debug)]
pub enum Intercepted<'a> {
    Claim(&'a InstanceClaim),
    Cache,
}

pub fn admit_connect<'a>(state: &'a State, caller: &Caller, host: &str, port: u16) -> Result<Intercepted<'a>, Refusal> {
    let refused = match admit_intercept(state, caller, host, port) {
        Ok(c) => return Ok(Intercepted::Claim(c)),
        Err(r) => r,
    };
    let inst = record(state, caller)?;
    let cached = inst.intercept.as_ref().is_some_and(|i| i.caches.iter().any(|h| h == host));
    match port == 443 && cached {
        true => Ok(Intercepted::Cache),
        false => Err(refused),
    }
}

fn steps(call: &Call<'_>, state: &State, sources: &dyn Sources, cx: &mut Context) -> Result<Action, Refusal> {
    let key = &call.caller.instance;
    let inst = known(state, call.caller)?;
    cx.incarnation = inst.incarnation.clone();

    let no_listener = |listener: &u16, upstream: &str| {
        Refusal::refused(format!("port {listener} is no broker listener for `{upstream}` on instance `{key}`"))
    };
    let (own, upstream, to) = match call.header {
        ProxyHeader::BaseUrl { upstream, listener } => match instance::by_port(&inst.claims, *listener) {
            Some((c, u)) if u == upstream => {
                cx.listeners = inst
                    .claims
                    .iter()
                    .flat_map(|c| c.listeners.iter().map(|l| (l.upstream.clone(), l.port)))
                    .collect();
                (c, u, format!("a `{}` listener", c.kind))
            }
            _ => return Err(no_listener(listener, upstream)),
        },
        ProxyHeader::Intercept { host, port } => {
            let c = admit_intercept(state, call.caller, host, *port)?;
            (c, host.as_str(), format!("the `{}` claim's `{host}`", c.kind))
        }
        ProxyHeader::Lfs { listener } => {
            return Err(Refusal::refused(format!("port {listener} is an LFS listener, not a brokered upstream")));
        }
    };
    cx.kind = Some(own.kind.clone());
    let (_, own_claim) = claim::from_canonical(&own.claim).map_err(|e| internal(format!("{e:#}")))?;
    cx.shape = own_claim.refusal.clone();
    if let ProxyHeader::BaseUrl { listener, .. } = call.header
        && own_claim.mode != Mode::BaseUrl
    {
        return Err(no_listener(listener, upstream));
    }
    if is_auth_host(&own_claim, call.header) {
        cx.shape = Some(Shape::Oauth {});
        if let Err(leak) = leaked(call.head, inst, own, &own_claim, state, &to, cx) {
            return Err(Refusal { status: 400, ..leak });
        }
        let head = call.head;
        let path = head.target.path();
        if let Some(up) = pass_route(&own_claim, upstream, head) {
            route::check_path(path).map_err(|why| Refusal::new(400, "refused", why))?;
            if own_claim.inject.iter().any(|s| slot_values(head, s).iter().any(|v| jwt::marker(v) == own.phantom)) {
                cx.phantom = Some(Phantom::Own);
                return Err(Refusal::new(
                    400,
                    "leak",
                    format!("the `{}` claim's phantom was sent to `{upstream}`, an auth host: its pass-through routes go without one", own.kind),
                ));
            }
            return Ok(Action::Uninjected { private: up.private });
        }
        let url = format!("https://{upstream}{path}");
        let brokers = |b: &Brokered| head.method == "POST" && !path.contains('?') && b.endpoint(&url).is_some();
        if own_claim.brokered.as_ref().is_some_and(brokers) {
            let device = own_claim.brokered.as_ref().and_then(|b| b.endpoint(&url)).is_some_and(|e| e != claim::Endpoint::Token);
            return exchange(inst, key, own, &url, sources, cx).map_err(|r| match device && matches!(r.status, 403 | 404) {
                true => Refusal { status: 400, ..r },
                false => r,
            });
        }
        return Err(auth_host_refusal(upstream, &own.kind, own_claim.browser_refused.as_ref()));
    }
    if let Some(matched) = auth_route(&own_claim, call.header, call.head) {
        cx.shape = Some(Shape::Oauth {});
        return on_auth_route(call.head, call.revocation, matched, upstream, key, inst, own, &own_claim, state, sources, &to, cx);
    }

    let head = call.head;
    let path = head.target.path();
    let git = route::git_service(&head.method, path).is_some();
    if git {
        cx.shape = Some(Shape::Git {});
    }
    route::check_path(path).map_err(|why| Refusal::new(400, "refused", why))?;

    let private = own_claim.upstreams.iter().any(|u| u.host == upstream && u.private);
    let slot = match phantom_slot(head, inst, own, &own_claim, state, &to, cx)? {
        Some(found) => found,
        None => match bare_slot(head, &own_claim) {
            Some((slot, phantom)) => {
                cx.phantom = Some(phantom);
                slot
            }
            None => return Ok(Action::Uninjected { private }),
        },
    };

    let kind = own.kind.as_str();
    if let Some(state) = placed(inst, own) {
        if stands_in(cx) && state == ClaimState::None {
            return Ok(Action::Uninjected { private });
        }
        return on_placer(call.header, kind, state);
    }
    let (access, home) = read_sources(sources, inst, own)?;
    let profile = inst.profile.as_deref();
    let found = match resolved(&home, kind, &access, profile)? {
        None if stands_in(cx) => return Ok(Action::Uninjected { private }),
        None => {
            let to = match (&access.credential, profile) {
                (Some(named), _) => format!("named `{named}` (`access.{}.credential`)", toml_key(kind)),
                (None, Some(p)) => format!("granted to profile `{p}`"),
                (None, None) => "granted to instances without a profile".to_string(),
            };
            return Err(Refusal::refused(format!("no `{kind}` credential {to} on this host"))
                .todo(format!("devsandbox login {kind}")));
        }
        Some(found) => found,
    };
    let (name, entry) = (found.name, found.entry);
    let secret = found.key.to_string();
    cx.credential = Some(secret.clone());

    let approved = approved_copy(own, Some(entry), name, key)?;
    if approved.refusal.is_some() && !git {
        cx.shape = approved.refusal.clone();
    }
    let Some(up) = approved.upstreams.iter().find(|u| u.host == upstream) else {
        return Err(Refusal::refused(format!("`{upstream}` isn't an upstream of the approved `{kind}` claim")));
    };
    if !approved.inject.contains(&slot) {
        return Err(Refusal::refused(format!("the approved `{kind}` claim doesn't inject where the phantom is")));
    }

    let call_route = format!("{} {}", head.method, route::path_only(path));
    let mut renamed = None;
    let mut org_list = None;
    let mut read_fence = None;
    let mut fence_names = None;
    let mut repo_list = None;
    let mut scrub = None;
    let mut presence_needs = Vec::new();
    let needed = if approved.graphql() && route::graphql(&head.method, path) {
        let Some(op) = call.graphql else {
            return Err(internal("a GraphQL request reached policy with its document unread"));
        };
        if approved.fenced() {
            if upstream != github::API && serves_api(&approved) {
                return Err(off_api(upstream, "GraphQL", kind));
            }
            if path.contains('?') {
                return Err(Refusal::new(400, "refused", "a GraphQL call with a query string, under the repo fence"));
            }
        }
        let mut fence = approved.fenced().then(|| fence_for(inst, &access, state, sources, &approved, &secret));
        let needed = graphql_scopes(&approved, op, fence.as_mut(), kind, cx, &mut presence_needs)?;
        if let Some(mut f) = fence.filter(|_| upstream == github::API) {
            read_fence = Some(f.pinned_ids());
            fence_names = Some(f.names().clone());
        }
        needed
    } else {
        if approved.fenced() && serves_api(&approved) && route::query_names(path, "callback") {
            return Err(Refusal::new(400, "refused", "a JSONP call (a `callback` query parameter), under the repo fence"));
        }
        if call.body.is_none() && presence::reads_body(&approved, &head.method, path) {
            return Err(internal("a presence call reached policy with its body unread"));
        }
        if call.body.is_none() && reads_placed_body(&approved, &head.method, path) {
            return Err(internal("a pull request's or fork's creation reached policy with its body unread"));
        }
        if call.push.is_none() && presence::reads_push(&approved, &head.method, path) {
            return Err(internal("a push reached policy with its commands unread"));
        }
        let matched = route::scope_of(&approved, &head.method, path).map_err(|why| Refusal::new(400, "refused", why))?;
        cx.scope = Some(matched.scoped.name().to_string());
        let lfs_upload = approved.lfs.as_ref().filter(|_| call.lfs == Some(route::LfsOp::Upload));
        let (scope, other) = match matched.scoped.clone() {
            Scoped::Never => {
                return Err(Refusal::refused(format!(
                    "`{call_route}` is a `never` route of the `{kind}` claim: no ask or rule opens it"
                )));
            }
            Scoped::Other if approved.fenced() => {
                return Err(Refusal::refused(format!(
                    "`{call_route}` is in no scope of the `{kind}` claim (scope `other`), {FENCED_OTHER}"
                )));
            }
            Scoped::Other if approved.other == claim::Other::Deny => {
                return Err(Refusal::refused(format!(
                    "`{call_route}` is in no scope of the `{kind}` claim (scope `other`), {DENIED_OTHER}"
                )));
            }
            Scoped::Other => (claim::OTHER_SCOPE.to_string(), true),
            Scoped::Scope(s) => match lfs_upload {
                Some(lfs) => {
                    cx.scope = Some(lfs.upload.clone());
                    (lfs.upload.clone(), false)
                }
                None => (s, false),
            },
        };
        let route_path = match &matched.route {
            Some(claim::Route::Http { path, .. }) => Some(path.as_str()),
            _ => None,
        };
        let mut repo_less = false;
        let mut repo = None;
        if approved.fenced() {
            let mut fence = fence_for(inst, &access, state, sources, &approved, &secret);
            let mut list = None;
            let outside = |repo: String, named: bool, cx: &mut Context| {
                let write = match call.lfs {
                    Some(op) => op == route::LfsOp::Upload,
                    None => route::is_write(&head.method, path),
                };
                if write {
                    let r = Refusal::refused(format!("`{repo}` is outside the instance's repo fence: no credential writes to it"));
                    return Err(if named { r.todo(repos_todo(&repo, kind)) } else { r });
                }
                cx.outside = Some(repo);
                Ok(Action::Outside { slot: slot.clone(), private: up.private })
            };
            match attribute(&approved, &matched, path, creates_fork(&approved, &head.method, path)) {
                Placed::Unplaced(inputs) => {
                    return Err(Refusal::refused(format!(
                        "`{call_route}` names its repo by {inputs}, which the broker can't resolve yet"
                    )));
                }
                Placed::BadId => {
                    return Err(Refusal::new(400, "refused", format!("`{call_route}` names no repository id")));
                }
                Placed::RepoLess => {
                    if upstream != github::API && serves_api(&approved) {
                        return Err(off_api(upstream, &format!("`{call_route}`"), kind));
                    }
                    repo_less = true;
                    list = matched.route.as_ref().and_then(github::lists::list_of);
                    if upstream == github::API && list.is_some_and(github::lists::List::is_search) {
                        let q = route::query_value(path, "q")
                            .map_err(|why| Refusal::new(400, "refused", format!("a search with {why}, under the repo fence")))?;
                        let code = route_path == Some("/search/code");
                        let search = match path.contains(';') {
                            true => github::search::Search::Anonymous,
                            false => github::search::decide(code, &q, fence.names()),
                        };
                        let credentialed = match search {
                            github::search::Search::Scoped => true,
                            github::search::Search::Public { q } => {
                                cx.public_only = true;
                                renamed = Some(route::with_query_value(path, "q", &percent_encode(&q)));
                                true
                            }
                            github::search::Search::Code { repos } => code_public(&mut fence, &repos),
                            github::search::Search::Anonymous => false,
                        };
                        if !credentialed {
                            cx.search = true;
                            return Ok(Action::Outside { slot: slot.clone(), private: up.private });
                        }
                    }
                }
                Placed::Repo(_) if route_path.is_some_and(|rp| across_forks(rp, path)) => {
                    return Err(Refusal::refused(format!(
                        "`{call_route}` compares against another fork of the repo's network (`USER:branch`), which the repo fence can't place"
                    )));
                }
                Placed::Repo(named) => match fence.place_name(&named) {
                    Place::In { current } => {
                        if let Some(body) = call.body.filter(|_| creates_pull(&approved, &head.method, path)) {
                            let base = [Some(named.as_str()), current.as_deref()];
                            check_pull_body(body, &base.into_iter().flatten().collect::<Vec<_>>(), &mut fence, kind)?;
                        }
                        if let Some(body) = call.body.filter(|_| creates_fork(&approved, &head.method, path)) {
                            check_fork_body(body, &call_route)?;
                        }
                        if merges_upstream(&head.method, path) {
                            check_parent(&mut fence, &named, kind)?;
                        }
                        renamed = current.zip(route_path).and_then(|(c, rp)| route::with_repo(rp, path, &c));
                        repo = Some(named);
                    }
                    Place::Out => return outside(named, true, cx),
                },
                Placed::Id(id) => match fence.entry_with_id(id) {
                    Some(entry) => repo = Some(entry),
                    None => {
                        return match fence.name_of(id) {
                            Some(repo) => outside(repo, true, cx),
                            None => outside(format!("repository {id}"), false, cx),
                        };
                    }
                },
            }
            if upstream == github::API {
                let ids = fence.pinned_ids();
                repo_list = list.map(|list| RepoList { list, ids: ids.clone(), names: fence.names().clone() });
                scrub = Some(ids);
            }
        }
        if let (Some(org_fence), Some(rp)) = (&approved.orgs, route_path) {
            let allowed = orgs::allowed(&entry.orgs, &access.orgs);
            match route::var_value(rp, path, &org_fence.var) {
                Some(value) => {
                    let via = orgs::Via { credential: &secret, upstream, private: up.private, slot: &slot };
                    let id_of = |slug: &str| sources.orgs().and_then(|l| l.id_of(&via, org_fence, slug));
                    check_org(&value, &entry.orgs, &allowed, &id_of, name, kind, &call_route)?;
                }
                None => {
                    org_list = matched
                        .route
                        .as_ref()
                        .and_then(|r| org_fence.lists.get(r))
                        .map(|fields| OrgList { fields: fields.clone(), allowed });
                }
            }
        }
        let mut found = presence::http(&approved, &head.method, path, call.body).map_err(|u| unnamed(&call_route, u))?;
        found.extend(call.push.map(presence::push).unwrap_or_default());
        presence_needs.extend(found.into_iter().map(|found| PresenceNeed {
            scope: scope.clone(),
            repo: repo.clone(),
            route: call_route.clone(),
            found,
        }));
        vec![Need { scope, repo, repo_less, other }]
    };
    for Need { scope, .. } in needed.iter().filter(|n| !n.other) {
        if entry.max.as_ref().is_some_and(|max| !max.contains(scope)) {
            return Err(Refusal::refused(format!("scope `{scope}` isn't granted by credential `{name}` (its `max`)"))
                .todo(format!("add `{scope}` to `max` of [{}] in credentials.toml", toml_key(name))));
        }
        if !access.scopes.is_empty() && !access.scopes.contains(scope) {
            let key = toml_key(kind);
            return Err(Refusal::refused(format!("scope `{scope}` isn't in `access.{key}.scopes`"))
                .todo(format!("add `{scope}` to `access.{key}.scopes` in the sandbox's config")));
        }
    }
    let lfs = match (call.header, &approved.lfs) {
        (ProxyHeader::Intercept { host, .. }, Some(lfs)) if call.lfs.is_some() && lfs.hosts.contains(host) => {
            match inst.intercept.as_ref().and_then(|i| i.lfs) {
                Some(port) => Some(port),
                None => return Err(no_lfs_listener(kind, sources.for_placement())),
            }
        }
        _ => None,
    };
    let asked = |n: &Need| n.other || access.ask.contains(&n.scope);
    if let Some(Need { scope, .. }) = needed.iter().find(|n| asked(n) && n.repo_less && !n.other) {
        return Err(Refusal::refused(format!(
            "scope `{scope}` is in `access.{}.ask`, but `{call_route}` names no repo, so it's never asked",
            toml_key(kind)
        )));
    }
    let key_of = |scope: &str, repo: &Option<String>, presence: Option<PresenceAt>| AskKey {
        instance_id: inst.instance_id.clone(),
        credential: secret.clone(),
        scope: scope.to_string(),
        repo: repo.clone(),
        presence,
    };
    let mut keys: Vec<AskKey> = needed.iter().filter(|n| asked(n)).map(|n| key_of(&n.scope, &n.repo, None)).collect();
    let api = approved.upstreams.iter().find(|u| u.host == github::API);
    let lookup = sources.github().zip(api).map(|(l, u)| (l, github::Via { credential: &secret, private: u.private }));
    let own_path = route::path_only(renamed.as_deref().unwrap_or(path));
    for p in presence_needs {
        let target = match &p.found.named {
            presence::Named::Target(s) => Ok(s.clone()),
            presence::Named::Release => {
                lookup.and_then(|(l, via)| l.release_tag(&via, own_path)).ok_or("the release doesn't resolve to its `tag_name`")
            }
            presence::Named::RefNode(id) => {
                lookup.and_then(|(l, via)| l.ref_name(&via, id)).ok_or("the ref doesn't resolve to its name")
            }
        };
        let target = target.map_err(|why| unnamed(&p.route, presence::Unnamed { field: p.found.field, why: why.into() }))?;
        if p.found.ref_op.is_some_and(|op| !presence::ref_asked(&approved, &target, op)) {
            continue;
        }
        let key = key_of(&p.scope, &p.repo, Some(PresenceAt { route: p.route, target }));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut open = Vec::new();
    for ask_key in keys {
        let kept = sources
            .remembered(&ask_key)
            .map_err(|e| Refusal::new(503, "error", format!("cannot read the kept answers: {e:#}")))?;
        let ruled = || {
            ask_key.presence.is_none()
                && entry.rule_for(&ask_key.scope, ask_key.repo.as_deref(), &inst.sandbox, profile).is_some()
        };
        match kept {
            Some(r) if r.answer == Kind::Deny => return Err(asks::denied(&r.id)),
            Some(_) => {}
            None if ruled() => {}
            None => open.push(ask_key),
        }
    }
    for ask_key in open {
        if !sources.granted(&ask_key) {
            return Ok(Action::Ask(Box::new(Ask {
                key: ask_key,
                instance: key.clone(),
                sandbox: inst.sandbox.clone(),
                kind: kind.to_string(),
                method: head.method.clone(),
                route: route::path_only(path).to_string(),
                hold: approved.hold.map_or(asks::DEFAULT_HOLD, |s| std::time::Duration::from_secs(s.into())),
                login: None,
            })));
        }
    }
    let expires_at = entry.expires_of(found.key.profile.as_deref());
    Ok(Action::Inject(Box::new(Injection {
        credential: secret,
        slot,
        private: up.private,
        claim: approved,
        lfs,
        expires_at,
        path: renamed,
        orgs: org_list,
        read_fence,
        fence_names,
        repo_list,
        scrub,
    })))
}

fn auth_host_refusal(upstream: &str, kind: &str, browser_refused: Option<&BrowserRefused>) -> Refusal {
    match browser_refused {
        None => Refusal::new(
            400,
            "refused",
            format!("`{upstream}` is an auth host of the `{kind}` claim: no login or token exchange from the sandbox goes through, log in on the home"),
        )
        .todo(format!("devsandbox login {kind}")),
        Some(r) => Refusal::new(
            400,
            "refused",
            format!("`{upstream}` is an auth host of the `{kind}` claim: from the sandbox only the logins it brokers go through, never its browser login"),
        )
        .todo(r.hint.clone()),
    }
}

pub fn registers(claim: &Pinned, host: &str, head: &RequestHead) -> bool {
    let url = format!("https://{host}{}", head.target.path());
    head.method == "POST"
        && claim.brokered.as_ref().is_some_and(|b| b.client_id.is_none() && b.register.as_deref() == Some(url.as_str()))
}

fn brokered_route(claim: &Pinned, host: &str, path: &str) -> bool {
    let url = format!("https://{host}{path}");
    claim.brokered.as_ref().is_some_and(|b| b.client_id.is_none() && (b.register.as_deref() == Some(url.as_str()) || b.token == url))
}

pub fn exchanges(claim: &Pinned, host: &str, head: &RequestHead) -> bool {
    let url = format!("https://{host}{}", head.target.path());
    head.method == "POST" && claim.brokered.as_ref().is_some_and(|b| b.client_id.is_none() && b.token == url)
}

fn revokes_apart(claim: &Pinned, host: &str, head: &RequestHead) -> bool {
    let url = format!("https://{host}{}", route::path_only(head.target.path()));
    head.method == "POST"
        && claim.brokered.as_ref().is_some_and(|b| b.client_id.is_none() && b.revoke.as_deref().is_some_and(|r| r == url && r != b.token))
}

fn revocation_refused(inst: &Instance, own: &InstanceClaim, sources: &dyn Sources, cx: &mut Context) -> Refusal {
    let kind = own.kind.as_str();
    let hint = own.builtin.then(|| crate::credentials::builtin::by_kind(kind)).flatten().and_then(|b| b.pinned.revoke.as_deref());
    let at_provider = hint.map_or("in the provider's connected apps".to_string(), |h| format!("at the provider ({h})"));
    let todo = match placed(inst, own) {
        Some(_) => format!("devsandbox access revoke <credential> {ON_PLACER}"),
        None => {
            let found = read_sources(sources, inst, own).ok().and_then(|(access, home)| {
                let r = resolved(&home, kind, &access, inst.profile.as_deref()).ok()??;
                Some((r.name.to_string(), r.key.to_string()))
            });
            cx.credential = found.as_ref().map(|(_, secret)| secret.clone());
            format!("devsandbox access revoke {}", found.as_ref().map_or("<credential>", |(name, _)| name.as_str()))
        }
    };
    let why = format!("an agent's logout doesn't revoke the host's `{kind}` login: revoke it {at_provider}, or remove the credential on the host");
    Refusal { oauth_error: Some(exchange::UNSUPPORTED_TOKEN_TYPE), ..Refusal::new(400, "refused", why).todo(todo) }
}

fn auth_route(claim: &Pinned, header: &ProxyHeader, head: &RequestHead) -> Option<route::Match> {
    let ProxyHeader::Intercept { host, .. } = header else { return None };
    let up = claim.upstreams.iter().find(|u| u.host == *host && !u.auth)?;
    up.auth_routes
        .iter()
        .map(|r| route::match_route(r, &head.method, head.target.path()))
        .find(|m| *m != route::Match::No)
}

#[allow(clippy::too_many_arguments, reason = "step 2's inputs for a call on an auth route, decided before the steps after it")]
fn on_auth_route(
    head: &RequestHead,
    revocation: bool,
    matched: route::Match,
    upstream: &str,
    key: &str,
    inst: &Instance,
    own: &InstanceClaim,
    own_claim: &Pinned,
    state: &State,
    sources: &dyn Sources,
    to: &str,
    cx: &mut Context,
) -> Result<Action, Refusal> {
    let kind = own.kind.as_str();
    let path = head.target.path();
    let call_route = format!("{} {}", head.method, route::path_only(path));
    leaked(head, inst, own, own_claim, state, to, cx).map_err(|leak| Refusal { status: 400, ..leak })?;
    if own_claim.inject.iter().any(|s| slot_values(head, s).iter().any(|v| jwt::marker(v) == own.phantom)) {
        cx.phantom = Some(Phantom::Own);
        return Err(Refusal::new(
            400,
            "leak",
            format!("the `{kind}` claim's phantom was sent to `{call_route}` on `{upstream}`, an auth route: it goes without one"),
        ));
    }
    if let route::Match::Refused(why) = matched {
        return Err(Refusal::new(400, "refused", why));
    }
    if (revocation && exchanges(own_claim, upstream, head)) || revokes_apart(own_claim, upstream, head) {
        cx.scope = Some(exchange::LOGIN_SCOPE.to_string());
        return Err(revocation_refused(inst, own, sources, cx));
    }
    if path.contains('?') && brokered_route(own_claim, upstream, route::path_only(path)) {
        return Err(Refusal::new(
            400,
            "refused",
            format!("`{call_route}` on `{upstream}` with a query: the `{kind}` claim's registration and token endpoints take none"),
        ));
    }
    if registers(own_claim, upstream, head) {
        cx.scope = Some(exchange::LOGIN_SCOPE.to_string());
        if placed(inst, own).is_some() {
            return Err(internal(format!(
                "a `{kind}` client registration of a placed instance reached this host: only the member that placed it answers it"
            )));
        }
        return Ok(Action::Register(Box::new(Register { phantom: own.phantom.clone(), prefix: own_claim.prefix.clone() })));
    }
    if exchanges(own_claim, upstream, head) {
        return exchange(inst, key, own, &format!("https://{upstream}{path}"), sources, cx);
    }
    let refused = |why: String| Refusal::new(400, "refused", format!("`{call_route}` on `{upstream}` is an auth route of the `{kind}` claim: {why}"));
    let granted = |todo: String| {
        refused("no login or token exchange from the sandbox goes through while a credential is granted, log in on the home".into())
            .todo(todo)
    };
    match placed(inst, own) {
        Some(ClaimState::Granted) => return Err(granted(format!("devsandbox login {kind} {ON_PLACER}"))),
        Some(ClaimState::None) => {}
        None => {
            let unresolved = |r: Refusal| Refusal {
                reason: format!("`{call_route}` on `{upstream}` is an auth route of the `{kind}` claim, refused while its credential can't be resolved: {}", r.reason),
                ..r
            };
            let (access, home) = read_sources(sources, inst, own).map_err(unresolved)?;
            let found = resolved(&home, kind, &access, inst.profile.as_deref()).map_err(|r| unresolved(Refusal { status: 400, ..r }))?;
            if let Some(r) = found {
                cx.credential = Some(r.key.to_string());
                return Err(granted(format!("devsandbox login {kind}")));
            }
        }
    }
    route::check_path(path).map_err(|why| Refusal::new(400, "refused", why))?;
    let private = own_claim.upstreams.iter().any(|u| u.host == upstream && u.private);
    Ok(Action::Uninjected { private })
}

fn no_lfs_listener(kind: &str, for_placement: bool) -> Refusal {
    let whose = match for_placement {
        true => "its worker sent none for this placed sandbox",
        false => "the instance was recorded without one: rebuild it",
    };
    Refusal::refused(format!(
        "an LFS batch through the `{kind}` claim needs the sandbox's LFS listener to keep its actions' credentials, and {whose}"
    ))
}

fn on_placer(header: &ProxyHeader, kind: &str, placed: ClaimState) -> Result<Action, Refusal> {
    match (placed, header) {
        (ClaimState::Granted, ProxyHeader::Intercept { .. }) => Ok(Action::Relay),
        (ClaimState::Granted, _) => Err(Refusal::refused(format!(
            "a `{kind}` call to a broker listener with the credential of the member that placed this sandbox: {}",
            crate::NOT_SUPPORTED_YET
        ))),
        (ClaimState::None, _) => {
            Err(Refusal::refused(format!("no `{kind}` credential is granted to this sandbox on the member that placed it"))
                .todo(format!("devsandbox login {kind} {ON_PLACER}")))
        }
    }
}

fn read_sources(sources: &dyn Sources, inst: &Instance, own: &InstanceClaim) -> Result<(Access, Home), Refusal> {
    if placed(inst, own).is_some() {
        return Err(internal(format!(
            "the `{}` claim of a placed instance reached this host's home: only the member that placed it decides its calls",
            own.kind
        )));
    }
    let access = sources
        .access(inst, &own.kind)
        .map_err(|e| Refusal::new(503, "error", format!("cannot read the instance's config: {e:#}")))?
        .unwrap_or_default();
    let home = sources.home().map_err(|e| Refusal::new(503, "error", format!("{e:#}")))?;
    Ok((access, home))
}

fn resolved<'h>(home: &'h Home, kind: &str, access: &Access, profile: Option<&str>) -> Result<Option<home::Resolved<'h>>, Refusal> {
    home::resolve(home, kind, access.credential.as_deref(), profile).map_err(|e| Refusal::refused(format!("{e:#}")))
}

fn shipped(own: &InstanceClaim) -> Option<&'static claim::Claim> {
    own.builtin.then(|| crate::credentials::builtin::by_kind(&own.kind)).flatten().filter(|b| b.version() == own.version)
}

fn approved_copy(own: &InstanceClaim, entry: Option<&home::Entry>, name: &str, key: &str) -> Result<Pinned, Refusal> {
    let kind = &own.kind;
    let short = &own.version[..own.version.len().min(12)];
    match (entry.and_then(|e| e.approved_claim(&own.version)), shipped(own)) {
        (Some(approved), _) => Ok(claim::from_canonical(approved).map_err(|e| internal(format!("{e:#}")))?.1),
        (None, Some(current)) => Ok(current.pinned.clone()),
        (None, None) if own.builtin => Err(Refusal::refused(format!(
            "instance `{key}` runs version {short} of the built-in `{kind}` claim, which this devsandbox doesn't ship \
             and credential `{name}` never recorded"
        ))
        .todo(format!("devsandbox rebuild {key}"))),
        (None, None) => Err(Refusal::refused(format!(
            "the `{kind}` claim of feature `{}` (version {short}) isn't approved for credential `{name}`",
            own.features.join("`, `")
        ))
        .todo(format!("devsandbox access approve {name}"))),
    }
}

fn exchange(
    inst: &Instance,
    key: &str,
    own: &InstanceClaim,
    url: &str,
    sources: &dyn Sources,
    cx: &mut Context,
) -> Result<Action, Refusal> {
    let kind = own.kind.as_str();
    cx.scope = Some(exchange::LOGIN_SCOPE.to_string());
    let (access, home) = read_sources(sources, inst, own)?;
    let profile = inst.profile.as_deref();
    let (name, target, entry) = match resolved(&home, kind, &access, profile)? {
        Some(r) => (r.name.to_string(), r.key, Some(r.entry)),
        None => {
            let name = access.credential.clone().unwrap_or_else(|| kind.to_string());
            cx.credential = Some(name.clone());
            let instead = format!("or name another in `access.{}.credential`", toml_key(kind));
            match home.get(&name) {
                Some(e) if e.kind != kind => {
                    return Err(Refusal::refused(format!(
                        "a `{kind}` login or refresh from the sandbox is for credential `{name}`, which is a `{}` credential: {instead}",
                        e.kind
                    )));
                }
                Some(_) => {
                    let to = profile.map_or("instances without a profile".to_string(), |p| format!("profile `{p}`"));
                    return Err(Refusal::refused(format!(
                        "a `{kind}` login or refresh from the sandbox is for credential `{name}`, which exists and isn't granted to {to}: \
                         grant it (`profiles` of [{}] in credentials.toml) {instead}",
                        toml_key(&name)
                    )));
                }
                None => (name.clone(), SecretKey::shared(&name), None),
            }
        }
    };
    let secret = target.to_string();
    cx.credential = Some(secret.clone());
    let approved = approved_copy(own, entry, &name, key)?;
    let Some((endpoint, brokered)) = approved.brokered.clone().and_then(|b| Some((b.endpoint(url)?, b))) else {
        return Err(Refusal::new(400, "refused", format!("`{url}` is no login endpoint the approved `{kind}` claim brokers")));
    };
    let clients = match &brokered.client_id {
        Some(pinned) => vec![pinned.clone()],
        None => own.minted.get(instance::CLIENT_ID).into_iter().chain(&own.agent_clients).cloned().collect(),
    };
    let note = own.builtin.then(|| crate::credentials::builtin::by_kind(kind)).flatten().and_then(|b| b.pinned.note.clone());
    let read_at = Instance::now();
    let replaces = entry.map(|e| match sources.secret(&secret) {
        Ok(record) => crate::credentials::tokens::replaced(record.as_ref(), e.expires_of(target.profile.as_deref()), read_at),
        Err(err) => format!("unknown (cannot read the store: {err:#})"),
    });
    Ok(Action::Exchange(Box::new(Exchange {
        credential: secret,
        new: entry.is_none(),
        profiles: entry.is_none().then(|| profile.map(|p| vec![p.to_string()])).flatten(),
        brokered,
        clients,
        endpoint,
        builtin: shipped(own).map(claim::Claim::canonical),
        note,
        phantom: own.phantom.clone(),
        prefix: approved.prefix.clone(),
        replaces,
        read_at,
        sandbox: inst.sandbox.clone(),
    })))
}

fn code_public(fence: &mut github::Fence<'_>, repos: &[String]) -> bool {
    let Some(seen) = fence.visibility(repos) else { return false };
    let ids = fence.pinned_ids();
    repos.iter().all(|r| seen.get(r).is_some_and(|v| v.public || ids.contains(&v.id)))
}

struct PresenceNeed {
    scope: String,
    repo: Option<String>,
    route: String,
    found: presence::Found,
}

fn unnamed(route: &str, u: presence::Unnamed) -> Refusal {
    Refusal::refused(format!(
        "`{route}` is a presence call (always asked), and the broker can't name its target (`{}`: {})",
        u.field, u.why
    ))
}

fn check_org(
    value: &str,
    credential: &[String],
    allowed: &[String],
    id_of: &dyn Fn(&str) -> Option<String>,
    name: &str,
    kind: &str,
    call_route: &str,
) -> Result<(), Refusal> {
    if credential.is_empty() {
        return Err(Refusal::refused(format!("`{call_route}` names an org, and credential `{name}` names no orgs"))
            .todo(format!("add the orgs it may reach to `orgs` of [{}] in credentials.toml", toml_key(name))));
    }
    match orgs::place(value, credential, allowed, id_of) {
        orgs::Place::In => Ok(()),
        orgs::Place::NotInConfig(org) => Err(Refusal::refused(format!("org `{org}` isn't in `access.{}.orgs`", toml_key(kind)))
            .todo(format!("add `{org}` to `access.{}.orgs` in the sandbox's config", toml_key(kind)))),
        orgs::Place::Out if orgs::is_id(value) => Err(Refusal::refused(format!(
            "org id `{value}` is none of the orgs credential `{name}` may reach"
        ))
        .todo(format!("add the org's slug to `orgs` of [{}] in credentials.toml", toml_key(name)))),
        orgs::Place::Out => {
            Err(Refusal::refused(format!("org `{value}` is outside the orgs credential `{name}` may reach"))
                .todo(format!("add `{value}` to `orgs` of [{}] in credentials.toml", toml_key(name))))
        }
    }
}

fn serves_api(claim: &Pinned) -> bool {
    claim.upstreams.iter().any(|u| u.host == github::API)
}

fn off_api(upstream: &str, what: &str, kind: &str) -> Refusal {
    Refusal::refused(format!(
        "{what} to `{upstream}` isn't served under the `{kind}` claim's repo fence: only `{}` serves it",
        github::API
    ))
}

fn graphql_scopes(
    claim: &Pinned,
    op: &graphql::Operation,
    mut fence: Option<&mut github::Fence<'_>>,
    kind: &str,
    cx: &mut Context,
    presence_needs: &mut Vec<PresenceNeed>,
) -> Result<Vec<Need>, Refusal> {
    let scope_of = |route: &claim::Route, cx: &mut Context| {
        if claim.never.contains(route) {
            cx.scope = Some(Scoped::Never.name().to_string());
            return Err(Refusal::refused(format!(
                "`{route}` is a `never` route of the `{kind}` claim: no ask or rule opens it"
            )));
        }
        match claim.scopes.iter().find(|(_, s)| s.routes.contains(route)) {
            Some((name, _)) => {
                cx.scope = Some(name.clone());
                Ok((name.clone(), false))
            }
            None if claim.fenced() => {
                cx.scope = Some(claim::OTHER_SCOPE.to_string());
                Err(Refusal::refused(format!(
                    "`{route}` is in no scope of the `{kind}` claim (scope `other`), {FENCED_OTHER}"
                )))
            }
            None if claim.other == claim::Other::Deny => {
                cx.scope = Some(claim::OTHER_SCOPE.to_string());
                Err(Refusal::refused(format!(
                    "`{route}` is in no scope of the `{kind}` claim (scope `other`), {DENIED_OTHER}"
                )))
            }
            None => {
                cx.scope = Some(claim::OTHER_SCOPE.to_string());
                Ok((claim::OTHER_SCOPE.to_string(), true))
            }
        }
    };
    let fields = match op {
        graphql::Operation::Query => {
            let (scope, other) = scope_of(&claim::Route::GraphqlQuery, cx)?;
            return Ok(vec![Need { scope, repo: None, repo_less: true, other }]);
        }
        graphql::Operation::Mutation(fields) => fields,
    };
    let mut needed: Vec<Need> = Vec::new();
    for f in fields {
        let route = claim::Route::GraphqlMutation(f.name.clone());
        let (scope, other) = scope_of(&route, cx)?;
        let mut repos: Vec<Option<String>> = Vec::new();
        let mut repo_less = false;
        if let Some(fence) = fence.as_deref_mut() {
            for (_, input) in BY_URL.iter().filter(|(m, _)| *m == f.name) {
                if !graphql::inputs(f, input).map_err(|why| Refusal::new(400, "refused", why))?.is_empty() {
                    return Err(Refusal::refused(format!(
                        "`{}`'s `{input}` names its object by URL, which the broker can't place in the `{kind}` claim's repo fence",
                        f.name
                    )));
                }
            }
            let mut base = Vec::new();
            let inputs = claim.fence.get(&route).map_or(&[][..], Vec::as_slice);
            for input in inputs {
                let leaves = graphql::inputs(f, input).map_err(|why| Refusal::new(400, "refused", why))?;
                for leaf in leaves {
                    let repo = place_input(fence, &f.name, input, leaf, kind, cx)?;
                    if input == PR_BASE {
                        base.push(repo.clone());
                    }
                    repos.push(Some(repo));
                }
            }
            if repos.is_empty() && !inputs.is_empty() {
                let set = inputs.iter().map(|i| format!("`{i}`")).collect::<Vec<_>>().join(", ");
                return Err(Refusal::refused(format!(
                    "`{}` names no repository the broker can place in the `{kind}` claim's repo fence: none of {set} is set",
                    f.name
                )));
            }
            if f.name == CREATE_PULL_REQUEST {
                let at = format!("`{}`'s `{PR_HEAD}`", f.name);
                for leaf in graphql::inputs(f, PR_HEAD).map_err(|why| Refusal::new(400, "refused", why))? {
                    let graphql::Leaf::Str(head) = leaf else {
                        return Err(Refusal::new(400, "refused", format!("{at} isn't a string")));
                    };
                    let base: Vec<&str> = base.iter().map(String::as_str).collect();
                    check_head(&head, &base, fence.names(), &at)?;
                }
            }
            if f.name == UPDATE_PULL_REQUEST_BRANCH {
                for leaf in graphql::inputs(f, PR_ID).map_err(|why| Refusal::new(400, "refused", why))? {
                    let graphql::Leaf::Str(id) = leaf else {
                        return Err(Refusal::new(400, "refused", format!("`{}`'s `{PR_ID}` isn't a string", f.name)));
                    };
                    check_pull_head(fence, &id, &f.name, kind)?;
                }
            }
            repo_less = repos.is_empty();
        }
        if repos.is_empty() {
            repos.push(None);
        }
        let found = presence::mutation(claim, f).map_err(|u| unnamed(&route.to_string(), u))?;
        for (found, repo) in found.iter().flat_map(|fd| repos.iter().map(move |r| (fd, r))) {
            let route = route.to_string();
            presence_needs.push(PresenceNeed { scope: scope.clone(), repo: repo.clone(), route, found: found.clone() });
        }
        for repo in repos {
            match needed.iter_mut().find(|n| n.scope == scope && n.repo == repo) {
                Some(n) => n.repo_less |= repo_less,
                None => needed.push(Need { scope: scope.clone(), repo, repo_less, other }),
            }
        }
    }
    if needed.is_empty() {
        return Err(Refusal::new(400, "refused", "a GraphQL mutation without a field"));
    }
    let mut scopes: Vec<&str> = Vec::new();
    for n in &needed {
        if !scopes.contains(&n.scope.as_str()) {
            scopes.push(&n.scope);
        }
    }
    cx.scope = Some(scopes.join(","));
    Ok(needed)
}

fn place_input(
    fence: &mut github::Fence<'_>,
    field: &str,
    input: &str,
    leaf: graphql::Leaf,
    kind: &str,
    cx: &mut Context,
) -> Result<String, Refusal> {
    let at = format!("`{field}`'s `{input}`");
    let outside = |repo: String, named: bool| {
        let r = Refusal::refused(format!("{at} names `{repo}`, outside the instance's repo fence: no credential writes to it"));
        if named { r.todo(repos_todo(&repo, kind)) } else { r }
    };
    let last = input.rsplit('.').next().unwrap_or(input).trim_end_matches("[]");
    let by_name = last.to_ascii_lowercase().ends_with("namewithowner");
    match (leaf, by_name) {
        (graphql::Leaf::Str(s), true) => {
            let Some(repo) = s.split_once('/').and_then(|(o, r)| fence::normalize(o, r)) else {
                return Err(Refusal::new(400, "refused", format!("{at} holds `{s}`, not an `owner/name`")));
            };
            match fence.place_name(&repo) {
                Place::In { current: None } => Ok(repo),
                Place::In { current: Some(c) } => {
                    Err(Refusal::refused(format!("{at} names `{repo}`, which is `{c}` now: name it by its current name")))
                }
                Place::Out => Err(outside(repo, true)),
            }
        }
        (graphql::Leaf::Str(id), false) => match fence.place_node(&id) {
            Ok(r) => Ok(r.name()),
            Err(Some(r)) => Err(outside(r.name(), true)),
            Err(None) => {
                cx.scope = Some(claim::OTHER_SCOPE.to_string());
                Err(Refusal::refused(format!(
                    "{at} holds `{id}`, which doesn't resolve to a repository (scope `other`), {FENCED_OTHER}"
                )))
            }
        },
        (graphql::Leaf::Int(id), false) => match fence.entry_with_id(id) {
            Some(entry) => Ok(entry),
            None => Err(match fence.name_of(id) {
                Some(repo) => outside(repo, true),
                None => outside(format!("repository {id}"), false),
            }),
        },
        (graphql::Leaf::Int(id), true) => Err(Refusal::new(400, "refused", format!("{at} holds {id}, not an `owner/name`"))),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Placed {
    Repo(String),
    RepoLess,
    Id(u64),
    BadId,
    Unplaced(String),
}

const REPOSITORY_ID: &str = "/repositories/{id}";

fn attribute(claim: &Pinned, matched: &route::Matched, path: &str, fork: bool) -> Placed {
    let inputs: Vec<&String> = matched.route.as_ref().and_then(|r| claim.fence.get(r)).into_iter().flatten().collect();
    let by_id = match &matched.route {
        Some(claim::Route::Http { path: rp, .. }) => {
            let rest = route::path_only(rp).strip_prefix(REPOSITORY_ID);
            rest.is_some_and(|r| r.is_empty() || r.starts_with('/')) && inputs.iter().any(|i| *i == "{id}")
        }
        _ => false,
    };
    let unplaced: Vec<String> = inputs
        .iter()
        .filter(|i| **i != route::REPO && !(by_id && **i == "{id}") && !(fork && **i == FORK_ORG))
        .map(|i| format!("`{i}`"))
        .collect();
    if !unplaced.is_empty() {
        return Placed::Unplaced(unplaced.join(", "));
    }
    if by_id {
        let id = route::path_only(path).split('/').nth(2).unwrap_or_default();
        return match id.bytes().all(|b| b.is_ascii_digit()) {
            true => id.parse().map_or(Placed::BadId, Placed::Id),
            false => Placed::BadId,
        };
    }
    match &matched.repo {
        Some(repo) => Placed::Repo(repo.clone()),
        None => Placed::RepoLess,
    }
}

const BASEHEAD: &str = "{basehead}";

fn across_forks(route_path: &str, path: &str) -> bool {
    route::var_value(route_path, path, BASEHEAD).is_some_and(|b| b.contains(':') || b.to_ascii_lowercase().contains("%3a"))
}

const MERGE_UPSTREAM: &str = "/repos/{repo}/merge-upstream";

fn merges_upstream(method: &str, path: &str) -> bool {
    let merge = claim::Route::Http { method: claim::Method::Post, path: MERGE_UPSTREAM.into() };
    route::is(&merge, method, path)
}

fn check_parent(fence: &mut github::Fence<'_>, repo: &str, kind: &str) -> Result<(), Refusal> {
    let at = format!("`POST /repos/{repo}/merge-upstream` merges from the fork's parent");
    match fence.parent(repo) {
        Some(None) => Ok(()),
        Some(Some((id, public))) if public || fence.place_id(id) => Ok(()),
        Some(Some((id, _))) => Err(match fence.name_of(id) {
            Some(parent) => Refusal::refused(format!("{at}, `{parent}`, which isn't public and is outside the instance's repo fence"))
                .todo(repos_todo(&parent, kind)),
            None => Refusal::refused(format!("{at}, repository {id}, which isn't public and is outside the instance's repo fence")),
        }),
        None => Err(Refusal::refused(format!(
            "{at}, which doesn't resolve, so the broker can't place it in the instance's repo fence"
        ))),
    }
}

const CREATE_PULL_REQUEST: &str = "createPullRequest";
const PR_BASE: &str = "input.repositoryId";
const PR_HEAD: &str = "input.headRefName";
const CREATE_PULL: &str = "/repos/{repo}/pulls";
const UPDATE_PULL_REQUEST_BRANCH: &str = "updatePullRequestBranch";
const PR_ID: &str = "input.pullRequestId";

pub(super) const BY_URL: &[(&str, &str)] = &[("addSubIssue", "input.subIssueUrl")];

fn check_pull_head(fence: &mut github::Fence<'_>, node_id: &str, field: &str, kind: &str) -> Result<(), Refusal> {
    let at = format!("`{field}`'s `{PR_ID}` names a pull request whose head");
    let unplaced = |why: &str| {
        Refusal::refused(format!("{at} {why}, so the broker can't place it in the instance's repo fence: no credential pushes to it"))
    };
    match fence.pull_head(node_id) {
        Some(Some(id)) if fence.place_id(id) => Ok(()),
        Some(Some(id)) => Err(match fence.name_of(id) {
            Some(repo) => Refusal::refused(format!("{at} is `{repo}`, outside the instance's repo fence: no credential pushes to it"))
                .todo(repos_todo(&repo, kind)),
            None => Refusal::refused(format!("{at} is repository {id}, outside the instance's repo fence: no credential pushes to it")),
        }),
        Some(None) => Err(unplaced("has no repository (a deleted fork)")),
        None => Err(unplaced("doesn't resolve")),
    }
}

pub fn reads_placed_body(claim: &Pinned, method: &str, path: &str) -> bool {
    creates_pull(claim, method, path) || creates_fork(claim, method, path)
}

fn creates_pull(claim: &Pinned, method: &str, path: &str) -> bool {
    let create = claim::Route::Http { method: claim::Method::Post, path: CREATE_PULL.into() };
    claim.fenced() && serves_api(claim) && route::is(&create, method, path)
}

const CREATE_FORK: &str = "/repos/{repo}/forks";
const FORK_ORG: &str = "organization";

pub fn creates_fork(claim: &Pinned, method: &str, path: &str) -> bool {
    let fork = claim::Route::Http { method: claim::Method::Post, path: CREATE_FORK.into() };
    claim.fenced() && serves_api(claim) && route::is(&fork, method, path)
}

fn check_fork_body(body: &serde_json::Value, call_route: &str) -> Result<(), Refusal> {
    let serde_json::Value::Object(o) = body else {
        return Err(Refusal::new(400, "refused", "a fork's body that isn't a JSON object"));
    };
    match o.get(FORK_ORG) {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::String(org)) => Err(Refusal::refused(format!(
            "`{call_route}` forks into the organization `{org}`, which lands outside the instance's repo fence: only a fork \
             into the credential's own account (no `{FORK_ORG}`) goes"
        ))),
        Some(_) => Err(Refusal::new(400, "refused", format!("a fork's `{FORK_ORG}` that isn't a string"))),
    }
}

fn check_pull_body(body: &serde_json::Value, base: &[&str], fence: &mut github::Fence<'_>, kind: &str) -> Result<(), Refusal> {
    let serde_json::Value::Object(o) = body else {
        return Err(Refusal::new(400, "refused", "a pull request's body that isn't a JSON object"));
    };
    let text = |k: &str| match o.get(k) {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(Refusal::new(400, "refused", format!("a pull request's `{k}` that isn't a string"))),
    };
    if let Some(head) = text("head")? {
        check_head(head, base, fence.names(), "the pull request's `head`")?;
    }
    if let Some(r) = text("head_repo")? {
        let Some(repo) = r.split_once('/').and_then(|(o, n)| fence::normalize(o, n)) else {
            return Err(Refusal::new(400, "refused", format!("the pull request's `head_repo` holds `{r}`, not an `owner/name`")));
        };
        if fence.place_name(&repo) == Place::Out {
            return Err(Refusal::refused(format!(
                "the pull request's `head_repo` names `{repo}`, outside the instance's repo fence: no credential opens a pull request from it"
            ))
            .todo(repos_todo(&repo, kind)));
        }
    }
    Ok(())
}

fn check_head(head: &str, base: &[&str], names: &std::collections::BTreeSet<String>, at: &str) -> Result<(), Refusal> {
    let Some((owner, _)) = head.split_once(':') else { return Ok(()) };
    let owns = |repo: &str| repo.split_once('/').is_some_and(|(o, _)| o.eq_ignore_ascii_case(owner));
    if base.iter().copied().any(owns) || names.iter().any(|n| owns(n)) {
        return Ok(());
    }
    Err(Refusal::refused(format!(
        "{at} `{head}` names a branch of `{owner}`'s fork, which the repo fence can't place: a head names the repo's own \
         branch, or a fork of the repo's owner or of a fence entry's owner"
    )))
}

pub fn fence_of(inst: &Instance, access: &Access) -> std::collections::BTreeSet<String> {
    let config = access.repos.iter().filter_map(|r| fence::repo_arg(r).ok());
    inst.github_repos.iter().cloned().chain(config).collect()
}

pub fn fence_for<'a>(
    inst: &Instance,
    access: &Access,
    state: &State,
    sources: &'a dyn Sources,
    claim: &Pinned,
    credential: &'a str,
) -> github::Fence<'a> {
    let api = claim.upstreams.iter().find(|u| u.host == github::API);
    let lookup = sources
        .github()
        .zip(api)
        .map(|(l, u)| (l, github::Via { credential, private: u.private }));
    github::Fence::new(fence_of(inst, access), &state.github_ids, lookup)
}

pub fn repos_todo(repo: &str, kind: &str) -> String {
    format!("add `{repo}` to `access.{}.repos` in the sandbox's config", toml_key(kind))
}

fn phantom_slot(
    head: &RequestHead,
    inst: &Instance,
    own: &InstanceClaim,
    own_claim: &Pinned,
    state: &State,
    to: &str,
    cx: &mut Context,
) -> Result<Option<Slot>, Refusal> {
    leaked(head, inst, own, own_claim, state, to, cx)?;
    let mut filled = Vec::new();
    for s in &own_claim.inject {
        if slot_count(head, s) > 1 {
            return Err(Refusal::new(400, "refused", format!("{} is sent more than once", slot_name(s))));
        }
        if let Some(v) = slot_values(head, s).into_iter().next() {
            filled.push((s.clone(), v));
        }
    }
    if filled.len() > 1 {
        return Err(Refusal::new(400, "refused", format!("both inject slots of the `{}` claim are filled", own.kind)));
    }
    Ok(filled.into_iter().find(|(_, v)| jwt::marker(v) == own.phantom).map(|(s, _)| {
        cx.phantom = Some(Phantom::Own);
        s
    }))
}

fn bare_slot(head: &RequestHead, claim: &Pinned) -> Option<(Slot, Phantom)> {
    let [slot @ Slot::Header { .. }] = claim.inject.as_slice() else { return None };
    let path = head.target.path();
    if !claim.bare.iter().any(|r| route::is(r, &head.method, path)) {
        return None;
    }
    match slot_count(head, slot) {
        0 => Some((slot.clone(), Phantom::Bare)),
        1 => Some((slot.clone(), Phantom::Replaced)),
        _ => None,
    }
}

fn stands_in(cx: &Context) -> bool {
    matches!(cx.phantom, Some(Phantom::Bare | Phantom::Replaced))
}

pub fn pass_route<'c>(claim: &'c Pinned, upstream: &str, head: &RequestHead) -> Option<&'c claim::Upstream> {
    let path = head.target.path();
    let passes = |r: &claim::Route| {
        matches!(r, claim::Route::Http { method, path: p } if method.as_str() == head.method && p == route::path_only(path))
    };
    let bare = !path.contains('?') && matches!(head.framing, Framing::Empty | Framing::Length(0));
    claim.upstreams.iter().find(|u| u.host == upstream).filter(|u| bare && u.pass.iter().any(passes))
}

pub fn is_auth_host(claim: &Pinned, header: &ProxyHeader) -> bool {
    matches!(header, ProxyHeader::Intercept { host, .. } if claim.upstreams.iter().any(|u| u.host == *host && u.auth))
}

fn leaked(
    head: &RequestHead,
    inst: &Instance,
    own: &InstanceClaim,
    own_claim: &Pinned,
    state: &State,
    to: &str,
    cx: &mut Context,
) -> Result<(), Refusal> {
    let mut seen: Vec<String> = Vec::new();
    for c in &inst.claims {
        let slots = if c.phantom == own.phantom {
            own_claim.inject.clone()
        } else {
            claim::from_canonical(&c.claim).map(|(_, p)| p.inject).unwrap_or_default()
        };
        for s in &slots {
            seen.extend(slot_values(head, s));
        }
    }
    for v in seen.iter().map(|v| jwt::marker(v)) {
        if v == own.phantom {
            continue;
        }
        if let Some(token) = own.minted_kind(v) {
            cx.phantom = Some(Phantom::Own);
            return Err(Refusal::new(
                403,
                "leak",
                format!("the `{}` claim's `{token}` phantom was sent to {to}: only its access phantom is injected", own.kind),
            ));
        }
        if let Some(other) = instance::by_phantom(&inst.claims, v) {
            cx.phantom = Some(Phantom::OtherClaim);
            return Err(Refusal::new(
                403,
                "leak",
                format!("the `{}` claim's phantom was sent to {to}", other.kind),
            ));
        }
        if foreign(state, inst, v) {
            cx.phantom = Some(Phantom::Foreign);
            return Err(foreign_leak());
        }
    }
    Ok(())
}

fn foreign(state: &State, inst: &Instance, v: &str) -> bool {
    let v = jwt::marker(v);
    state
        .instances
        .values()
        .filter(|i| i.instance_id != inst.instance_id)
        .any(|i| i.claims.iter().any(|c| c.phantoms().any(|p| p == v)))
}

fn foreign_leak() -> Refusal {
    Refusal::new(403, "leak", "another instance's phantom was sent from this one")
}

pub fn refresh_holder(
    state: &State,
    caller: &Caller,
    kind: &str,
    phantom: &str,
    login: &str,
    token: &str,
) -> (Option<Phantom>, Result<(), Refusal>) {
    let to = format!("the `{kind}` claim's token endpoint");
    let inst = state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id);
    let Some((inst, own)) = inst.and_then(|i| Some((i, i.claims.iter().find(|c| c.kind == kind && c.phantom == phantom)?))) else {
        return (None, Err(exchange::refresh_refused(login, format!("a refresh for a `{kind}` claim this instance no longer holds"))));
    };
    let marker = jwt::marker(token);
    if own.minted.get(instance::REFRESH_TOKEN).is_some_and(|r| r == marker) {
        return (Some(Phantom::Own), Ok(()));
    }
    if own.phantoms().any(|p| p == marker) {
        let why = format!("a refresh with a `{kind}` phantom that isn't its refresh phantom");
        return (Some(Phantom::Own), Err(exchange::refresh_refused(login, why)));
    }
    if let Some(other) = instance::by_phantom(&inst.claims, token) {
        let why = format!("the `{}` claim's phantom was sent to {to}", other.kind);
        return (Some(Phantom::OtherClaim), Err(Refusal::new(400, "leak", why)));
    }
    if foreign(state, inst, token) {
        return (Some(Phantom::Foreign), Err(Refusal { status: 400, ..foreign_leak() }));
    }
    let why = format!(
        "a refresh token that isn't this instance's `{kind}` refresh phantom (none was minted, a later login replaced it, \
         or it is a real token): log in again"
    );
    (None, Err(exchange::refresh_refused(login, why)))
}

fn slot_name(s: &Slot) -> String {
    match s {
        Slot::Header { name, .. } => format!("header `{name}`"),
        Slot::Basic { .. } => "header `authorization`".to_string(),
        Slot::Query { param } => format!("query parameter `{param}`"),
    }
}

fn slot_count(head: &RequestHead, s: &Slot) -> usize {
    match s {
        Slot::Header { name, .. } => header_indices(&head.headers, name).count(),
        Slot::Basic { .. } => header_indices(&head.headers, "authorization").count(),
        Slot::Query { param } => query_values(head.target.path(), param).count(),
    }
}

fn slot_values(head: &RequestHead, s: &Slot) -> Vec<String> {
    let text = |v: &[u8]| std::str::from_utf8(v).ok().map(str::to_string);
    match s {
        Slot::Header { name, format } => header_indices(&head.headers, name)
            .filter_map(|i| text(&head.headers[i].value))
            .filter_map(|v| unformat(&v, format))
            .collect(),
        Slot::Basic { .. } => header_indices(&head.headers, "authorization")
            .filter_map(|i| basic_password(&head.headers[i].value))
            .collect(),
        Slot::Query { param } => query_values(head.target.path(), param).map(str::to_string).collect(),
    }
}

fn unformat(value: &str, format: &str) -> Option<String> {
    let (pre, post) = format.split_once(claim::TOKEN)?;
    let head = value.get(..pre.len())?;
    let rest = value.get(pre.len()..)?.strip_suffix(post)?;
    (head.eq_ignore_ascii_case(pre) && !rest.is_empty()).then(|| rest.to_string())
}

fn basic_password(value: &[u8]) -> Option<String> {
    let scheme = value.get(..6)?;
    if !scheme.eq_ignore_ascii_case(b"basic ") {
        return None;
    }
    let plain = redact::base64_decode(value[6..].trim_ascii())?;
    let plain = String::from_utf8(plain).ok()?;
    plain.split_once(':').map(|(_, p)| p.to_string()).filter(|p| !p.is_empty())
}

fn query_values<'a>(target: &'a str, param: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    target
        .split_once('?')
        .map(|(_, q)| q)
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter_map(move |pair| match pair.split_once('=') {
            Some((k, v)) if k == param => Some(v),
            _ => None,
        })
}

pub fn inject(headers: &mut Vec<super::head::Header>, path: &mut String, slot: &Slot, token: &str) {
    match slot {
        Slot::Header { name, format } => {
            let value = format.replace(claim::TOKEN, token).into_bytes();
            let first = header_indices(headers, name).next();
            match first {
                Some(i) => headers[i].value = value,
                None => headers.push(super::head::Header { name: name.clone(), value }),
            }
        }
        Slot::Basic { username } => {
            let first = header_indices(headers, "authorization").next();
            if let Some(i) = first {
                let mut v = b"Basic ".to_vec();
                v.extend(redact::basic_auth(username.as_bytes(), token.as_bytes()));
                headers[i].value = v;
            }
        }
        Slot::Query { param } => {
            let Some((p, q)) = path.split_once('?') else { return };
            let encoded = percent_encode(token);
            let q: Vec<String> = q
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((k, _)) if k == param => format!("{k}={encoded}"),
                    _ => pair.to_string(),
                })
                .collect();
            *path = format!("{p}?{}", q.join("&"));
        }
    }
}

pub fn strip(headers: &mut Vec<super::head::Header>, path: &mut String, slot: &Slot) {
    match slot {
        Slot::Header { name, .. } => headers.retain(|h| !h.name.eq_ignore_ascii_case(name)),
        Slot::Basic { .. } => headers.retain(|h| !h.name.eq_ignore_ascii_case("authorization")),
        Slot::Query { param } => {
            let Some((p, q)) = path.split_once('?') else { return };
            let kept: Vec<&str> =
                q.split('&').filter(|pair| pair.split_once('=').map_or(*pair, |(k, _)| k) != param).collect();
            *path = match kept.is_empty() {
                true => p.to_string(),
                false => format!("{p}?{}", kept.join("&")),
            };
        }
    }
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn secrets(claim: &Pinned, token: &str) -> redact::Secrets {
    let mut values = vec![token.as_bytes().to_vec(), percent_encode(token).into_bytes()];
    for s in &claim.inject {
        if let Slot::Basic { username } = s {
            values.push(redact::basic_auth(username.as_bytes(), token.as_bytes()));
        }
    }
    redact::Secrets::new(values)
}

#[cfg(test)]
pub(crate) mod tests;
