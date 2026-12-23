//! `devsandbox access ls|approve|revoke|pending|deny` (docs/reference/credentials-cli.md):
//! this home's credentials as `credentials.toml`, the store and `state.toml`
//! hold them; approving a pending claim version after its diff against the
//! latest approved one (docs/architecture/credentials/claims.md, *Versions*);
//! dropping a credential, one of its secrets or versions, or the rule or kept
//! answer a permission request left (`access.json`); the folders' GitHub repo
//! fences, and `forget` narrowing one (docs/architecture/credentials/fence.md).
//! Local only: the files directly, but for permission requests (`pending`,
//! `approve <request>`, `deny`), which live in the daemon's memory and so
//! go through its `access.*` methods; their ids are never credential names
//! (no uppercase), so `approve` routes on the argument's shape. A listing
//! never shows a secret. Dropping a request's answer asks nothing and an
//! instance's snapshot of a forgotten repo lasts until its next start or
//! rebuild (docs/architecture/credentials/decisions.md, *Revoking*).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::login::{Stdio, Term, approve_or_refuse, approved, data_dir, plain_review};
use crate::ask::{self, Choice, Node};
use super::Envelope;
use super::run::remotes;
use crate::broker::asks::{self, Answer};
use crate::config::{Access, Config};
use crate::credentials::answers::{self, Answers, Kind, Remembered};
use crate::credentials::fence;
use crate::credentials::SecretKey;
use crate::credentials::home::{self, Broken, Entry, Home, Rule, Version};
use crate::credentials::review;
use crate::credentials::tokens;
use crate::credentials::store::{Record, Store};
use crate::serve::api::{AccessLogin, AccessRequest};
use crate::serve::client::{self, Conn};
use crate::serve::endpoint;
use crate::serve::proto::Response;
use crate::render::Cell;
use crate::state::{Instance, State};
use crate::style::{Role, Style};

type AccessOf<'a> = dyn FnMut(&Instance) -> Result<BTreeMap<String, Access>> + 'a;

pub(crate) fn config_access(inst: &Instance) -> Result<BTreeMap<String, Access>> {
    let Some(dir) = &inst.config_dir else {
        bail!("the instance was recorded without its config root");
    };
    let resolved = Config::load(dir)?.resolve_sandbox(&inst.sandbox)?;
    Ok(resolved.properties.access.unwrap_or_default())
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn ls(credential: Option<&str>, json: bool) -> Result<()> {
    let state = State::load()?;
    let fences = if credential.is_none() { fences(&state) } else { Vec::new() };
    if json {
        let list = ls_json_at(&data_dir()?, &state, credential, &mut config_access, now())?;
        let data = Listing { credentials: list, fences };
        println!("{}", serde_json::to_string_pretty(&Envelope::new(&data)).context("serialize access ls")?);
    } else {
        let list = list_at(&data_dir()?, &state, credential, &mut config_access, now())?;
        let style = Style::stdout();
        print!("{}", render(style, &list, now()));
        print!("{}", render_fences(style, &fences));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct Listing {
    credentials: Vec<LsJsonCredential>,
    fences: Vec<Fence>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Fence {
    folder: String,
    repos: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unread: Option<String>,
    instances: Vec<FenceUse>,
}

#[derive(Debug, PartialEq, Serialize)]
struct FenceUse {
    instance: String,
    stale: bool,
}

fn fences(state: &State) -> Vec<Fence> {
    state
        .folder_remotes
        .iter()
        .map(|(folder, record)| Fence {
            folder: folder.clone(),
            repos: record.github.clone(),
            unread: record.unread.clone(),
            instances: state
                .instances
                .iter()
                .filter(|(_, i)| remotes::instance_folders(i).any(|f| remotes::folder_key(f) == *folder))
                .map(|(key, i)| FenceUse {
                    instance: key.clone(),
                    stale: i.github_repos != remotes::fence_of(state, remotes::instance_folders(i)),
                })
                .collect(),
        })
        .collect()
}

fn render_fences(style: Style, fences: &[Fence]) -> String {
    if fences.is_empty() {
        return String::new();
    }
    let mut out = format!("\n{}\n", style.heading("GitHub repo fences (each folder's remotes at its first run):"));
    for f in fences {
        let repos = if f.repos.is_empty() { "none".to_string() } else { f.repos.join(", ") };
        out.push_str(&format!("  {}  {repos}", style.paint(Role::Name, &f.folder)));
        if let Some(why) = &f.unread {
            out.push_str(&format!("  {}", style.warn(&format!("({why})"))));
        }
        out.push('\n');
        if !f.instances.is_empty() {
            let one = |u: &FenceUse| {
                if u.stale { format!("{} (until its next start)", u.instance) } else { u.instance.clone() }
            };
            out.push_str(&format!("    {}  {}\n", style.dim("instances"), f.instances.iter().map(one).collect::<Vec<_>>().join(", ")));
        }
    }
    out
}

pub fn forget(folder: &Path, repo: &str) -> Result<()> {
    println!("{}", forget_at(&State::path()?, folder, repo)?);
    Ok(())
}

pub(crate) fn forget_at(state: &Path, folder: &Path, repo: &str) -> Result<String> {
    let repo = fence::repo_arg(repo)?;
    let key = remotes::folder_key(&folder.canonicalize().unwrap_or_else(|_| folder.to_path_buf()));
    State::update_at(state, |s| {
        let Some(record) = s.folder_remotes.get_mut(&key) else {
            bail!("no remotes recorded for `{key}`: no instance has run on it");
        };
        let Some(at) = record.github.iter().position(|r| *r == repo) else {
            bail!("`{repo}` isn't in `{key}`'s GitHub fence (it holds: {})", or_none(&record.github.join(", ")));
        };
        record.github.remove(at);
        let users: Vec<&str> = s
            .instances
            .iter()
            .filter(|(_, i)| remotes::instance_folders(i).any(|f| remotes::folder_key(f) == key))
            .map(|(k, _)| k.as_str())
            .collect();
        let mut done = format!("dropped `{repo}` from `{key}`'s GitHub fence");
        if !users.is_empty() {
            done.push_str(&format!("; these instances take it at their next start or rebuild: {}", users.join(", ")));
        }
        Ok(done)
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    pub name: String,
    pub kind: String,
    pub source: String,
    pub profiles: Option<Vec<String>>,
    pub max: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegate: Vec<String>,
    #[serde(rename = "as", default, skip_serializing_if = "Vec::is_empty")]
    pub as_: Vec<String>,
    pub broad: bool,
    pub orgs: Vec<String>,
    pub org_fence: bool,
    pub approved: Vec<VersionRow>,
    pub pending: Vec<VersionRow>,
    pub rules: Vec<Rule>,
    pub secrets: Vec<SecretRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretRow {
    pub key: String,
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<Reach>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untracked: bool,
    pub token: Token,
    pub broken: Option<Broken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<Expires>,
    pub instances: Vec<Use>,
    pub answers: Vec<Remembered>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reach {
    pub profiles: Option<Vec<String>>,
    pub except: Vec<String>,
}

#[derive(Debug, Serialize)]
struct LsJsonCredential {
    #[serde(flatten)]
    credential: Credential,
    #[serde(flatten)]
    legacy: LsJsonLegacy,
}

#[derive(Debug, Serialize)]
struct LsJsonLegacy {
    token: Token,
    broken: Option<Broken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<Expires>,
    instances: Vec<Use>,
    answers: Vec<Remembered>,
}

fn ls_json_legacy(name: &str, secrets: &[SecretRow], kept: &Answers) -> LsJsonLegacy {
    let shared = secrets.iter().find(|s| s.profile.is_none());
    let mut instances: Vec<Use> = secrets.iter().flat_map(|s| s.instances.iter().cloned()).collect();
    instances.sort_by(|a, b| a.instance.cmp(&b.instance));
    LsJsonLegacy {
        token: shared.map_or(Token::Missing, |s| s.token.clone()),
        broken: shared.and_then(|s| s.broken.clone()),
        expires: shared.and_then(|s| s.expires.clone()),
        instances,
        answers: kept.answers.iter().filter(|a| of_credential(&a.credential, name)).cloned().collect(),
    }
}

fn of_credential(key: &str, name: &str) -> bool {
    key.split_once('@').map_or(key, |(n, _)| n) == name
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expires {
    pub at: u64,
    pub days: u64,
    pub expired: bool,
    pub warn: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionRow {
    pub version: String,
    pub latest: bool,
    pub unused: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Token {
    Static,
    #[serde(rename = "oauth")]
    OAuth {
        expires_at: Option<u64>,
        refresh_expires_at: Option<u64>,
        refreshable: bool,
        scope: Option<String>,
    },
    Missing,
    Unreadable { error: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Use {
    pub instance: String,
    pub version: String,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
}

pub(crate) fn short(version: &str) -> &str {
    &version[..version.len().min(12)]
}

fn uses(home: &Home, state: &State, access_of: &mut AccessOf) -> BTreeMap<String, Vec<Use>> {
    let mut out: BTreeMap<String, Vec<Use>> = BTreeMap::new();
    for (key, inst) in state.instances.iter().filter(|(_, i)| !i.claims.is_empty()) {
        let access = access_of(inst).map_err(|e| format!("cannot read its config: {e:#}"));
        for claim in &inst.claims {
            let kind = claim.kind.as_str();
            let found = access.as_ref().map_err(Clone::clone).and_then(|a| {
                let named = a.get(kind).and_then(|a| a.credential.as_deref());
                home::resolve(home, kind, named, inst.profile.as_deref()).map_err(|e| format!("{e:#}"))
            });
            let entries: Vec<(SecretKey, &Entry, Option<String>)> = match found {
                Ok(None) => Vec::new(),
                Ok(Some(r)) => vec![(r.key, r.entry, None)],
                Err(why) => home
                    .iter()
                    .filter(|(_, e)| e.kind == kind)
                    .map(|(n, e)| (secret_of(n, e, inst.profile.as_deref()), e, Some(why.clone())))
                    .collect(),
            };
            for (secret, entry, unknown) in entries {
                out.entry(secret.to_string()).or_default().push(Use {
                    instance: key.clone(),
                    version: claim.version.clone(),
                    approved: entry.approved_claim(&claim.version).is_some(),
                    unknown,
                });
            }
        }
    }
    out
}

fn secret_of(name: &str, entry: &Entry, profile: Option<&str>) -> SecretKey {
    match profile.filter(|p| entry.for_.contains_key(*p)) {
        Some(p) => SecretKey::of_profile(name, p),
        None => SecretKey::shared(name),
    }
}

fn uses_of(uses: &BTreeMap<String, Vec<Use>>, name: &str) -> Vec<Use> {
    let mut out: Vec<Use> = uses.iter().filter(|(k, _)| of_credential(k, name)).flat_map(|(_, u)| u.iter().cloned()).collect();
    out.sort_by(|a, b| a.instance.cmp(&b.instance));
    out
}

fn listed_profiles(store: &Store, name: &str, entry: &Entry) -> Vec<String> {
    let mut all: std::collections::BTreeSet<String> = entry.for_.keys().cloned().collect();
    all.extend(store.profiles_of(name).unwrap_or_default());
    all.into_iter().collect()
}

fn reach(entry: &Entry) -> Reach {
    let own = |p: &&String| entry.for_.contains_key(p.as_str());
    match &entry.profiles {
        None => Reach { profiles: None, except: entry.for_.keys().cloned().collect() },
        Some(list) => Reach {
            profiles: Some(list.iter().filter(|p| !own(p)).cloned().collect()),
            except: list.iter().filter(own).cloned().collect(),
        },
    }
}

fn token(record: &Result<Option<Record>>) -> Token {
    match record {
        Err(e) => Token::Unreadable { error: format!("{e:#}") },
        Ok(None) => Token::Missing,
        Ok(Some(Record::Static { .. })) => Token::Static,
        Ok(Some(Record::OAuth(t))) => Token::OAuth {
            expires_at: t.expires_at,
            refresh_expires_at: t.refresh_expires_at,
            refreshable: t.refresh_token.is_some(),
            scope: t.scope.clone(),
        },
    }
}

fn secret_row(
    entry: &Entry,
    key: &SecretKey,
    record: Result<Option<Record>>,
    uses: Vec<Use>,
    kept: &Answers,
    now: u64,
) -> SecretRow {
    let profile = key.profile.as_deref();
    let expires = tokens::ends_at(record.as_ref().ok().and_then(Option::as_ref), entry.expires_of(profile)).map(|at| {
        let l = tokens::left(at, now);
        Expires { at, days: l.days, expired: l.expired, warn: l.warn }
    });
    let key_text = key.to_string();
    SecretRow {
        profile: key.profile.clone(),
        reach: profile.is_none().then(|| reach(entry)),
        untracked: profile.is_some_and(|p| !entry.for_.contains_key(p)),
        token: token(&record),
        broken: match profile {
            None => entry.broken.clone(),
            Some(p) => entry.for_.get(p).and_then(|s| s.broken.clone()),
        },
        expires,
        instances: uses,
        answers: kept.answers.iter().filter(|a| a.credential == key_text).cloned().collect(),
        key: key_text,
    }
}

fn credential(
    name: &str,
    entry: &Entry,
    store: &Store,
    uses: &mut BTreeMap<String, Vec<Use>>,
    kept: &Answers,
    now: u64,
) -> LsJsonCredential {
    let keys = std::iter::once(SecretKey::shared(name))
        .chain(listed_profiles(store, name, entry).into_iter().map(|p| SecretKey::of_profile(name, &p)));
    let secrets: Vec<SecretRow> = keys
        .map(|k| {
            let text = k.to_string();
            secret_row(entry, &k, store.get(&text), uses.remove(&text).unwrap_or_default(), kept, now)
        })
        .collect();
    let pinned = |v: &Version| secrets.iter().flat_map(|s| &s.instances).any(|u| u.version == v.version);
    let latest = entry.latest_approved().map(|v| v.version.as_str());
    let row = |v: &Version| {
        let latest = latest == Some(v.version.as_str());
        VersionRow { version: v.version.clone(), latest, unused: !latest && !pinned(v) }
    };
    let legacy = ls_json_legacy(name, &secrets, kept);
    let credential = Credential {
        name: name.to_string(),
        kind: entry.kind.clone(),
        source: entry.source.into(),
        profiles: entry.profiles.clone(),
        max: entry.max.clone(),
        members: entry.members.clone(),
        approvers: entry.approvers.clone(),
        delegate: entry.delegate.clone(),
        as_: entry.as_.clone(),
        broad: entry.broad,
        orgs: entry.orgs.clone(),
        org_fence: entry
            .latest_approved()
            .and_then(|v| crate::credentials::claim::from_canonical(&v.claim).ok())
            .is_some_and(|(_, pinned)| pinned.orgs.is_some()),
        approved: entry.approved.iter().map(row).collect(),
        pending: entry.pending.iter().map(row).collect(),
        rules: entry.rules.clone(),
        secrets,
    };
    LsJsonCredential { credential, legacy }
}

#[derive(Debug)]
pub(crate) struct NoCredential(pub String);

impl std::fmt::Display for NoCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoCredential {}

pub(crate) fn list_at(
    data: &Path,
    state: &State,
    only: Option<&str>,
    access_of: &mut AccessOf,
    now: u64,
) -> Result<Vec<Credential>> {
    Ok(ls_json_at(data, state, only, access_of, now)?.into_iter().map(|c| c.credential).collect())
}

fn ls_json_at(
    data: &Path,
    state: &State,
    only: Option<&str>,
    access_of: &mut AccessOf,
    now: u64,
) -> Result<Vec<LsJsonCredential>> {
    let path = home::path(data);
    let home = home::load(&path)?;
    if let Some(name) = only.filter(|n| !home.contains_key(*n)) {
        return Err(NoCredential(format!("no credential `{name}` in {}", path.display())).into());
    }
    let mut uses = uses(&home, state, access_of);
    let store = Store::in_data(data);
    let kept = answers::load(&answers::path(data))?;
    Ok(listing_order(&home)
        .into_iter()
        .filter(|(n, _)| only.is_none_or(|o| o == n.as_str()))
        .map(|(n, e)| credential(n, e, &store, &mut uses, &kept, now))
        .collect())
}

fn listing_order(home: &home::Home) -> Vec<(&String, &Entry)> {
    let mut list: Vec<(&String, &Entry)> = home.iter().collect();
    list.sort_by_key(|(_, e)| e.kind.starts_with(crate::credentials::claim::MCP_NAMESPACE));
    list
}

pub(crate) fn render_token(token: &Token, login: &str, now: u64) -> String {
    let at = |what: &str, past: &str, t: u64| {
        let verb = if t <= now { past } else { what };
        format!("{verb} {}", crate::inbox::rfc3339(t))
    };
    match token {
        Token::Static => "static".into(),
        Token::Missing => format!("none stored: `devsandbox login {login}`"),
        Token::Unreadable { error } => format!("unreadable: {error}"),
        Token::OAuth { expires_at, refresh_expires_at, refreshable, scope } => {
            let mut out = vec!["oauth".to_string()];
            out.push(expires_at.map_or("no expiry".into(), |t| at("expires", "expired", t)));
            out.push(match (refreshable, refresh_expires_at) {
                (false, _) => "no refresh token".into(),
                (true, None) => "refreshable".into(),
                (true, Some(t)) => at("refreshable until", "refresh token expired", *t),
            });
            out.extend(scope.as_ref().map(|s| format!("scope `{s}`")));
            out.join(", ")
        }
    }
}

fn render_versions(rows: &[VersionRow]) -> String {
    let one = |r: &VersionRow| {
        let marks: Vec<&str> = [(r.latest, "latest"), (r.unused, "unused")]
            .into_iter()
            .filter_map(|(on, m)| on.then_some(m))
            .collect();
        match marks.as_slice() {
            [] => short(&r.version).to_string(),
            m => format!("{} ({})", short(&r.version), m.join(", ")),
        }
    };
    if rows.is_empty() { "none".into() } else { rows.iter().map(one).collect::<Vec<_>>().join(", ") }
}

fn field(out: &mut String, style: Style, indent: &str, label: &str, role: Role, value: &str) {
    let value = if role == Role::Plain { style.code(value) } else { style.paint(role, value) };
    out.push_str(&format!("{indent}{}{value}\n", style.dim(&format!("{label:<10}"))));
}

pub(crate) fn login_spelling(c: &Credential, s: &SecretRow) -> String {
    match (&s.profile, c.secrets.len()) {
        (Some(_), _) | (None, 1) => s.key.clone(),
        (None, _) => format!("{} --shared", s.key),
    }
}

pub(crate) fn reach_text(r: &Reach) -> String {
    let own = r.except.join(", ");
    let hold = if r.except.len() == 1 { "holds its own" } else { "hold their own" };
    match (&r.profiles, own.is_empty()) {
        (None, true) => "every profile".into(),
        (None, false) => format!("every profile but {own}"),
        (Some(l), true) => or_none(&l.join(", ")).to_string(),
        (Some(l), false) => format!("{}; {own} {hold}", or_none(&l.join(", "))),
    }
}

fn render_secret_token(out: &mut String, style: Style, indent: &str, c: &Credential, s: &SecretRow, now: u64) {
    let role = match s.token {
        Token::Missing => Role::Warn,
        Token::Unreadable { .. } => Role::Danger,
        _ => Role::Plain,
    };
    field(out, style, indent, "token", role, &render_token(&s.token, &login_spelling(c, s), now));
}

fn render_secret_state(out: &mut String, style: Style, indent: &str, c: &Credential, s: &SecretRow) {
    let login = login_spelling(c, s);
    if let Some(b) = &s.broken {
        field(out, style, indent, "broken", Role::Danger, &format!("{} (since {}): `devsandbox login {login}`", b.reason, b.at));
    }
    if let Some(e) = &s.expires {
        let left = tokens::Left { days: e.days, expired: e.expired, warn: e.warn };
        let mut text = format!("{} ({})", tokens::in_days(left), crate::inbox::rfc3339(e.at));
        if e.warn || e.expired {
            text = format!("warning: {text}: `devsandbox login {login}` replaces it");
        }
        let role = if e.expired { Role::Danger } else if e.warn { Role::Warn } else { Role::Plain };
        field(out, style, indent, "expires", role, &text);
    }
    if s.instances.is_empty() {
        field(out, style, indent, "instances", Role::Plain, "none here");
        return;
    }
    out.push_str(&format!("{indent}{}\n", style.dim("instances")));
    let width = s.instances.iter().map(|u| u.instance.len()).max().unwrap_or(0);
    for u in &s.instances {
        let approved = match u.approved {
            true => style.ok("approved"),
            false => style.warn("not approved"),
        };
        let name = style.paint(Role::Name, &format!("{:<width$}", u.instance));
        out.push_str(&format!("{indent}  {name}  {}  {approved}", style.dim(short(&u.version))));
        if let Some(why) = &u.unknown {
            out.push_str(&format!("  (may take another credential: {why})"));
        }
        out.push('\n');
    }
}

fn render_secret_answers(out: &mut String, style: Style, indent: &str, s: &SecretRow) {
    if s.answers.is_empty() {
        return;
    }
    out.push_str(&format!("{indent}{}\n", style.dim("answers")));
    let width = s.answers.iter().map(|a| a.instance.len()).max().unwrap_or(0);
    for a in &s.answers {
        let answer = match a.answer {
            Kind::Instance => style.ok("this instance"),
            Kind::Deny => style.paint(Role::Danger, "deny"),
        };
        let mut scope = on_repo(&a.scope, a.repo.as_deref());
        if let Some(p) = &a.presence {
            scope.push_str(&format!(" for {}", crate::open::printable(&p.target)));
        }
        let name = style.paint(Role::Name, &format!("{:<width$}", a.instance));
        out.push_str(&format!("{indent}  {name}  {scope}  {answer}  {}  {}\n", a.id, style.dim(&a.at.to_string())));
    }
}

fn render(style: Style, list: &[Credential], now: u64) -> String {
    if list.is_empty() {
        return style.code("no credentials on this host: `devsandbox login <credential>` adds one\n");
    }
    let mut blocks = Vec::new();
    for c in list {
        let mut out = format!("{}: {}, source {}\n", style.paint(Role::Name, &c.name), c.kind, c.source);
        let line = |out: &mut String, label: &str, role: Role, value: &str| field(out, style, "  ", label, role, value);
        let all = |l: &Option<Vec<String>>, every: &str| l.as_ref().map_or(every.to_string(), |l| l.join(", "));
        let only = match c.secrets.as_slice() {
            [s] if s.profile.is_none() => Some(s),
            _ => None,
        };
        if let Some(s) = only {
            render_secret_token(&mut out, style, "  ", c, s, now);
        }
        line(&mut out, "profiles", Role::Plain, &all(&c.profiles, "every profile"));
        line(&mut out, "max", Role::Plain, &all(&c.max, "every scope"));
        for (label, list) in [("members", &c.members), ("approvers", &c.approvers), ("delegate", &c.delegate), ("as", &c.as_)] {
            if !list.is_empty() {
                line(&mut out, label, Role::Plain, &list.join(", "));
            }
        }
        if c.broad {
            line(&mut out, "broad", Role::Warn, "its token may reach every repo the account can access (login --broad)");
        }
        if !c.orgs.is_empty() {
            line(&mut out, "orgs", Role::Plain, &c.orgs.join(", "));
        } else if c.org_fence {
            line(&mut out, "orgs", Role::Plain, "none (org routes refused)");
        }
        line(&mut out, "approved", Role::Plain, &render_versions(&c.approved));
        if !c.pending.is_empty() {
            line(&mut out, "pending", Role::Warn, &render_versions(&c.pending));
        }
        if let Some(s) = only {
            render_secret_state(&mut out, style, "  ", c, s);
        }
        if !c.rules.is_empty() {
            out.push_str(&format!("  {}\n", style.dim("rules")));
            for r in &c.rules {
                out.push_str(&format!("    {}  {}\n", rule_fields(r), style.dim(&format!("({})", r.id.as_deref().unwrap_or("by hand")))));
            }
        }
        match only {
            Some(s) => render_secret_answers(&mut out, style, "  ", s),
            None => {
                for s in &c.secrets {
                    let about = match (&s.reach, s.untracked) {
                        (Some(r), _) => format!(": reaches {}", reach_text(r)),
                        (None, true) => format!(
                            " (no `for.{}` table in credentials.toml: never used)",
                            s.profile.as_deref().unwrap_or_default()
                        ),
                        (None, false) => String::new(),
                    };
                    out.push_str(&format!("  {}{}{about}\n", style.dim(&format!("{:<10}", "secret")), style.paint(Role::Name, &s.key)));
                    render_secret_token(&mut out, style, "    ", c, s, now);
                    render_secret_state(&mut out, style, "    ", c, s);
                    render_secret_answers(&mut out, style, "    ", s);
                }
            }
        }
        blocks.push(out);
    }
    blocks.join("\n")
}

pub(crate) fn on_repo(scope: &str, repo: Option<&str>) -> String {
    match repo {
        Some(r) => format!("{scope} on {r}"),
        None => scope.to_string(),
    }
}

pub(crate) fn rule_fields(r: &Rule) -> String {
    let mut out = on_repo(&r.scope, r.repo.as_deref());
    for (field, value) in [("sandbox", &r.sandbox), ("profile", &r.profile)] {
        if let Some(v) = value {
            out.push_str(&format!(", {field} {v}"));
        }
    }
    out
}

pub fn revoke(dir: &Path, credential: &str, version: Option<&str>, shared_secret: bool, yes: bool) -> Result<()> {
    let done = revoke_at(&data_dir()?, &State::load()?, dir, credential, version, shared_secret, yes, &mut Stdio, &mut config_access)?;
    println!("{}", Style::stdout().ok(&done));
    Ok(())
}

pub fn revoke_answer(id: &str) -> Result<()> {
    println!("{}", Style::stdout().ok(&revoke_answer_at(&data_dir()?, id)?));
    Ok(())
}

pub(crate) fn revoke_answer_at(data: &Path, id: &str) -> Result<String> {
    let kept = answers::update(&answers::path(data), |a| {
        let found = a.answers.iter().find(|r| r.id == id).cloned();
        answers::revoke(a, id);
        found
    })?;
    if let Some(r) = kept {
        let answer = match r.answer {
            Kind::Instance => "this-instance",
            Kind::Deny => "deny",
        };
        return Ok(format!(
            "dropped the {answer} answer of request {id} (`{}` {} for instance `{}`): its calls are asked again",
            r.credential,
            on_repo(&r.scope, r.repo.as_deref()),
            r.instance
        ));
    }
    let rule = home::update(&home::path(data), |h| {
        Ok(h.iter_mut().find_map(|(name, e)| {
            let i = e.rules.iter().position(|r| r.id.as_deref() == Some(id))?;
            Some((name.clone(), e.rules.remove(i)))
        }))
    })?;
    match rule {
        Some((name, r)) => Ok(format!("dropped the rule of request {id} on `{name}` ({}): its calls are asked again", rule_fields(&r))),
        None => Err(NoAnswer(format!("no rule or kept answer from request {id} on this host")).into()),
    }
}

#[derive(Debug)]
pub(crate) struct NoAnswer(pub String);

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoAnswer {}

fn confirm_revoke(term: &mut dyn Term, yes: bool, question: &str, revoke: Choice) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !term.tty() {
        bail!("no terminal to confirm on: pass --yes to revoke");
    }
    if term.choose(question, &[revoke, Choice::new("Keep").hotkey('k')], 1)? != ask::Answer::Picked(0) {
        bail!("not revoked: nothing changed");
    }
    Ok(())
}

fn instance_list(uses: &[&Use]) -> String {
    let one = |u: &&Use| match &u.unknown {
        None => u.instance.clone(),
        Some(_) => format!("{} (perhaps: its credential can't be told)", u.instance),
    };
    uses.iter().map(one).collect::<Vec<_>>().join(", ")
}

#[allow(clippy::too_many_arguments, reason = "the CLI's arguments plus the seams tests drive")]
pub(crate) fn revoke_at(
    data: &Path,
    state: &State,
    dir: &Path,
    arg: &str,
    version: Option<&str>,
    shared_secret: bool,
    yes: bool,
    term: &mut dyn Term,
    access_of: &mut AccessOf,
) -> Result<String> {
    let key = if arg.contains('@') { SecretKey::parse(arg)? } else { SecretKey::shared(arg) };
    let name = key.name.as_str();
    if version.is_some() && (key.profile.is_some() || shared_secret) {
        bail!("`--version` names a claim version of credential `{name}`, which all its secrets share: `devsandbox access revoke {name} --version <v>`");
    }
    if let (Some(p), true) = (&key.profile, shared_secret) {
        bail!("`{arg}` names profile `{p}`'s secret, --shared the shared one: pass one");
    }
    let path = home::path(data);
    let home = home::load(&path)?;
    let entry = home.get(name).with_context(|| format!("no credential `{name}` in {}", path.display()))?;
    let all = uses(&home, state, access_of);
    if let Some(v) = version {
        return revoke_version(&path, name, entry, &uses_of(&all, name), v, yes, term);
    }
    let store = Store::in_data(data);
    let kept = answers::load(&answers::path(data))?;
    let held = held(&store, name, entry)?;
    let known = crate::commands::login::known_at(data, state, dir);
    let (key, shared_secret) = match only_profiles_shared(&known, entry, &key, &held) {
        Some(shared) => {
            term.show(&format!("`{key}` is `{}`'s shared secret: no other profile here uses it\n", key.name));
            (shared, true)
        }
        None => (key, shared_secret),
    };
    let name = key.name.as_str();
    if key.profile.is_none() && !shared_secret {
        let losing = uses_of(&all, name);
        let mut text = format!("credential `{name}` (`{}`)", entry.kind);
        if held.len() <= 1 {
            text.push_str(": its secret and its entry in credentials.toml go\n");
            text.push_str(&match instance_list(&losing.iter().collect::<Vec<_>>()) {
                list if list.is_empty() => "no instance here takes it\n".into(),
                list => format!("instances that lose it: {list}\n"),
            });
        } else {
            text.push_str(" holds several secrets:\n");
            let shared = SecretKey::shared(name);
            let unheld = (!held.contains(&shared) && all.get(name).is_some_and(|u| !u.is_empty())).then_some(&shared);
            for k in unheld.into_iter().chain(&held) {
                let empty = if held.contains(k) { "" } else { " (holds no secret)" };
                text.push_str(&match taking(&home, &store, state, access_of, &all, k) {
                    list if list.is_empty() => format!("secret `{k}`{empty}: no instance here takes it"),
                    list => format!("secret `{k}`{empty}: instances {list}"),
                });
                let goes = approvals_of(entry, &kept, k);
                if !goes.is_empty() {
                    text.push_str(&format!("; dropping it drops {}", goes.join(", ")));
                }
                text.push('\n');
            }
            text.push_str(
                "the whole credential drops every secret, its approvals and rules, and its entry in credentials.toml; \
                 one secret drops only that secret\n",
            );
        }
        term.show(&text);
        return match pick_revoke(term, yes, name, &held)? {
            None => revoke_credential(data, name),
            Some(k) => drop_secret(data, &k),
        };
    }
    if !held.contains(&key) {
        let what = match &key.profile {
            Some(p) => format!("no secret for profile `{p}`"),
            None => "no shared secret".into(),
        };
        let list: Vec<String> = held.iter().map(|k| format!("`{k}`")).collect();
        bail!("credential `{name}` holds {what} (its secrets: {})", or_none(&list.join(", ")));
    }
    let losing = taking(&home, &store, state, access_of, &all, &key);
    let mut text = match &key.profile {
        Some(p) => format!("secret `{key}` of credential `{name}`: its record and its `for.{p}` table in credentials.toml go\n"),
        None => {
            let own: Vec<String> = held.iter().filter(|k| k.profile.is_some()).map(|k| format!("`{k}`")).collect();
            let kept = if own.is_empty() { String::new() } else { format!(", and its profile secrets ({})", own.join(", ")) };
            format!("`{name}`'s shared secret goes, with its expiry and broken marks; its entry, approvals and rules stay{kept}\n")
        }
    };
    let goes = approvals_of(entry, &kept, &key);
    if !goes.is_empty() {
        text.push_str(&format!("what was approved for it goes too: {}\n", goes.join(", ")));
    }
    text.push_str(&match (losing.is_empty(), &key.profile) {
        (true, _) => "no instance here takes it\n".into(),
        (false, Some(_)) => format!("instances that lose it: {losing}\n"),
        (false, None) => format!("instances that lose it, still taking `{name}` with no token: {losing}\n"),
    });
    term.show(&text);
    let question = match &key.profile {
        Some(_) => format!("Revoke `{key}`?"),
        None => format!("Revoke `{name}`'s shared secret?"),
    };
    confirm_revoke(term, yes, &question, Choice::new("Revoke").hotkey('r'))?;
    drop_secret(data, &key)
}

pub(crate) fn revoke_route(arg: &str, version: Option<&str>, shared_secret: bool) -> Result<bool> {
    if !asks::is_request_id(arg) {
        return Ok(false);
    }
    if version.is_some() {
        bail!("`--version` names a claim version of a credential, not of a request");
    }
    if shared_secret {
        bail!("`--shared` names a credential's shared secret, not a request");
    }
    Ok(true)
}

fn only_profiles_shared(known: &home::Known, entry: &Entry, key: &SecretKey, held: &[SecretKey]) -> Option<SecretKey> {
    let p = key.profile.as_deref()?;
    let shared = SecretKey::shared(&key.name);
    let alias = !held.contains(key) && held.contains(&shared) && known.shared_only_by(entry, p);
    alias.then_some(shared)
}

fn held(store: &Store, name: &str, entry: &Entry) -> Result<Vec<SecretKey>> {
    let mut out = Vec::new();
    if store.get(name)?.is_some() {
        out.push(SecretKey::shared(name));
    }
    let mut profiles: std::collections::BTreeSet<String> = entry.for_.keys().cloned().collect();
    profiles.extend(store.profiles_of(name)?);
    out.extend(profiles.iter().map(|p| SecretKey::of_profile(name, p)));
    Ok(out)
}

fn approved_rule(rule: &Rule, profile: &str) -> bool {
    rule.id.is_some() && rule.profile.as_deref() == Some(profile)
}

fn approvals_of(entry: &Entry, kept: &Answers, key: &SecretKey) -> Vec<String> {
    let Some(p) = key.profile.as_deref() else { return Vec::new() };
    let rules = entry.rules.iter().filter(|r| approved_rule(r, p)).map(|r| {
        format!("the rule of request {} ({})", r.id.as_deref().unwrap_or_default(), rule_fields(r))
    });
    let key = key.to_string();
    let answers = kept.answers.iter().filter(|a| a.credential == key).map(|a| {
        let answer = match a.answer {
            Kind::Instance => "this-instance",
            Kind::Deny => "deny",
        };
        format!("the {answer} answer of request {} ({} for instance `{}`)", a.id, on_repo(&a.scope, a.repo.as_deref()), a.instance)
    });
    rules.chain(answers).collect()
}

fn taking(
    home: &Home,
    store: &Store,
    state: &State,
    access_of: &mut AccessOf,
    all: &BTreeMap<String, Vec<Use>>,
    key: &SecretKey,
) -> String {
    let losing = all.get(&key.to_string()).cloned().unwrap_or_default();
    let Some(p) = key.profile.as_deref().filter(|_| !losing.is_empty()) else {
        return instance_list(&losing.iter().collect::<Vec<_>>());
    };
    let mut after = home.clone();
    if let Some(e) = after.get_mut(&key.name) {
        e.for_.remove(p);
    }
    let next = uses(&after, state, access_of);
    let empty = |k: &str| matches!(store.get(k), Ok(None));
    let one = |u: &Use| {
        if u.unknown.is_some() {
            return format!("{} (perhaps: its credential can't be told)", u.instance);
        }
        let found: Vec<(&String, &Use)> = next
            .iter()
            .filter_map(|(k, l)| Some((k, l.iter().find(|n| n.instance == u.instance && n.version == u.version)?)))
            .collect();
        let to: Vec<String> = found.iter().map(|(k, _)| format!("`{k}`")).collect();
        match (found.as_slice(), found.iter().any(|(_, n)| n.unknown.is_some())) {
            ([], _) => format!("{} (falls back to nothing)", u.instance),
            (_, true) => format!("{} (may fall back to {})", u.instance, to.join(" or ")),
            ([(k, _)], false) if empty(k) => format!("{} (falls back to `{k}`, which holds no secret)", u.instance),
            (_, false) => format!("{} (falls back to {})", u.instance, to.join(", ")),
        }
    };
    losing.iter().map(one).collect::<Vec<_>>().join(", ")
}

fn spelling(key: &SecretKey) -> String {
    match &key.profile {
        Some(_) => format!("`devsandbox access revoke {key}`"),
        None => format!("`devsandbox access revoke {key} --shared`"),
    }
}

fn pick_revoke(term: &mut dyn Term, yes: bool, name: &str, held: &[SecretKey]) -> Result<Option<SecretKey>> {
    if held.len() <= 1 {
        confirm_revoke(term, yes, &format!("Revoke `{name}`?"), Choice::new("Revoke").hotkey('r'))?;
        return Ok(None);
    }
    if yes {
        return Ok(None);
    }
    if !term.tty() {
        let each: Vec<String> = held.iter().map(spelling).collect();
        bail!(
            "credential `{name}` holds several secrets and there is no terminal to pick on: {} drops one; \
             pass --yes to revoke the whole credential",
            each.join(", ")
        );
    }
    let mut choices = vec![
        Choice::new("Cancel").hint("nothing changes"),
        Choice::new("Whole credential").hint("every secret, its approvals and rules"),
    ];
    for k in held {
        choices.push(Choice::new(k.to_string()).hint(match &k.profile {
            Some(p) => format!("profile {p}'s secret"),
            None => "the shared secret".into(),
        }));
    }
    match term.choose(&format!("Revoke what of `{name}`?"), &choices, 0)? {
        ask::Answer::Picked(1) => Ok(None),
        ask::Answer::Picked(i) if i >= 2 => Ok(Some(held[i - 2].clone())),
        _ => bail!("not revoked: nothing changed"),
    }
}

fn oauth_note(keys: &[String]) -> String {
    match keys {
        [] => String::new(),
        [_] => ": its OAuth token stays valid at the provider until it expires (revoke the app's access there)".into(),
        many => {
            let list: Vec<String> = many.iter().map(|k| format!("`{k}`")).collect();
            format!(": the OAuth tokens of {} stay valid at the provider until they expire (revoke the app's access there)", list.join(", "))
        }
    }
}

fn is_oauth(store: &Store, key: &str) -> Result<bool> {
    Ok(matches!(store.get(key)?, Some(Record::OAuth(_))))
}

fn revoke_credential(data: &Path, name: &str) -> Result<String> {
    let store = Store::in_data(data);
    let oauth = home::update(&home::path(data), |h| {
        let mut oauth = Vec::new();
        for k in std::iter::once(name.to_string()).chain(store.profiles_of(name)?.iter().map(|p| format!("{name}@{p}"))) {
            if is_oauth(&store, &k)? {
                oauth.push(k);
            }
        }
        store.remove_credential(name)?;
        h.remove(name);
        Ok(oauth)
    })?;
    Ok(format!("revoked `{name}`{}", oauth_note(&oauth)))
}

fn drop_secret(data: &Path, key: &SecretKey) -> Result<String> {
    let text = key.to_string();
    if key.profile.is_some() {
        answers::update(&answers::path(data), |a| a.answers.retain(|r| r.credential != text))?;
    }
    let store = Store::in_data(data);
    let oauth = home::update(&home::path(data), |h| {
        let oauth = is_oauth(&store, &text)?;
        store.remove(&text)?;
        if let Some(e) = h.get_mut(&key.name) {
            match &key.profile {
                Some(p) => {
                    e.for_.remove(p);
                    e.rules.retain(|r| !approved_rule(r, p));
                }
                None => (e.expires_at, e.broken) = (None, None),
            }
        }
        Ok(oauth)
    })?;
    let what = match &key.profile {
        Some(_) => format!("revoked `{text}`"),
        None => format!("revoked `{}`'s shared secret", key.name),
    };
    let oauth: Vec<String> = oauth.then_some(text).into_iter().collect();
    Ok(format!("{what}{}", oauth_note(&oauth)))
}

fn revoke_version(
    path: &Path,
    name: &str,
    entry: &Entry,
    uses: &[Use],
    prefix: &str,
    yes: bool,
    term: &mut dyn Term,
) -> Result<String> {
    let (list, version) = pick_any(name, entry, prefix)?;
    let short = version.short().to_string();
    let mut text = format!("{list} claim version {short} of `{name}` goes\n");
    let pinning: Vec<&Use> = uses.iter().filter(|u| u.version == version.version).collect();
    if list == "approved" {
        if !pinning.is_empty() {
            text.push_str(&format!(
                "instances pinning it get the not-approved refusal on their next call: {}\n",
                instance_list(&pinning)
            ));
        }
        if entry.latest_approved().is_some_and(|l| l.version == version.version) {
            let before = entry.approved.iter().rev().nth(1);
            text.push_str(&match before {
                Some(v) => format!("the latest approved version becomes {}\n", v.short()),
                None => "no approved version is left\n".into(),
            });
        }
    }
    term.show(&text);
    confirm_revoke(term, yes, &format!("Drop claim version {short} of `{name}`?"), Choice::new("Drop").hotkey('d'))?;
    home::update(path, |h| {
        let e = h.get_mut(name).with_context(|| format!("credential `{name}` is gone"))?;
        let before = e.approved.len() + e.pending.len();
        e.approved.retain(|v| v.version != version.version);
        e.pending.retain(|v| v.version != version.version);
        if e.approved.len() + e.pending.len() == before {
            bail!("claim version {short} of `{name}` is already gone");
        }
        Ok(())
    })?;
    Ok(format!("dropped {list} claim version {short} of `{name}`"))
}

fn pick_any<'a>(name: &str, entry: &'a Entry, prefix: &str) -> Result<(&'static str, &'a Version)> {
    let all = || entry.approved.iter().map(|v| ("approved", v)).chain(entry.pending.iter().map(|v| ("pending", v)));
    let found: Vec<_> = all().filter(|(_, v)| !prefix.is_empty() && v.version.starts_with(prefix)).collect();
    match found.as_slice() {
        [one] => Ok(*one),
        [] => {
            let list = all().map(|(_, v)| v.short()).collect::<Vec<_>>().join(", ");
            bail!("no claim version `{prefix}` of `{name}` (versions: {})", or_none(&list))
        }
        _ => bail!("`{prefix}` names several claim versions of `{name}`: give more of it"),
    }
}

pub fn approve(credential: &str, version: Option<&str>, yes: bool) -> Result<()> {
    let done = approve_at(&data_dir()?, credential, version, yes, &mut Stdio)?;
    let (first, rest) = done.split_once('\n').map_or((done.as_str(), None), |(a, b)| (a, Some(b)));
    println!("{}", crate::style::Style::stdout().ok(first));
    if let Some(rest) = rest {
        println!("{rest}");
    }
    Ok(())
}

pub(crate) fn approve_at(data: &Path, name: &str, version: Option<&str>, yes: bool, term: &mut dyn Term) -> Result<String> {
    if let Some((credential, _)) = name.split_once('@') {
        bail!("claim versions are approved for the whole credential, shared by its secrets: `devsandbox access approve {credential}`");
    }
    let path = home::path(data);
    let (pending, tree) = review_pending(&path, name, version)?;
    show_origin(term, &pending);
    approve_or_refuse(term, yes, tree, &format!("Approve this claim version for `{name}`?"))?;
    let note = approve_pending(&path, name, &pending)?;
    let done = approved_line(name, &pending);
    Ok(match note {
        Some(n) => format!("{done}\nnote: {n}"),
        None => done,
    })
}

pub(crate) fn ask_approve(path: &Path, name: &str, version: Option<&str>, term: &mut dyn Term) -> Result<bool> {
    let (pending, tree) = review_pending(path, name, version)?;
    show_origin(term, &pending);
    if !approved(term, tree, &format!("Approve this claim for `{name}`?"))? {
        return Ok(false);
    }
    let note = approve_pending(path, name, &pending)?;
    term.show(&format!("{}\n", approved_line(name, &pending)));
    if let Some(n) = note {
        term.show(&format!("note: {n}\n"));
    }
    Ok(true)
}

fn approved_line(name: &str, pending: &Version) -> String {
    format!("approved claim version {} for `{name}`", pending.short())
}

fn origin_line(pending: &Version) -> Option<String> {
    pending.origin.as_ref().map(|origin| format!("claim version {} was {origin}\n", pending.short()))
}

fn show_origin(term: &mut dyn Term, pending: &Version) {
    if let Some(line) = origin_line(pending) {
        term.show(&line);
    }
}

fn review_pending(path: &Path, name: &str, version: Option<&str>) -> Result<(Version, Vec<Node>)> {
    let entry = home::load(path)?
        .remove(name)
        .with_context(|| format!("no credential `{name}` in {}", path.display()))?;
    let pending = pick_pending(name, &entry.pending, version)?.clone();
    let tree = review_tree(&entry, &pending)?;
    Ok((pending, tree))
}

fn review_tree(entry: &Entry, pending: &Version) -> Result<Vec<Node>> {
    let new = pending.view()?;
    Ok(match entry.latest_approved() {
        Some(latest) => {
            let old = latest.view()?;
            review::diff(&old, &new).fold(&old, &new, pending.short(), latest.short())
        }
        None => new.fold(pending.short()),
    })
}

pub(crate) fn pending_review_text(entry: &Entry, pending: &Version) -> Result<String> {
    let tree = review_tree(entry, pending)?;
    Ok(format!("{}{}", origin_line(pending).unwrap_or_default(), plain_review(tree)))
}

#[derive(Debug)]
pub(crate) struct ClaimNotPending(pub String);

impl std::fmt::Display for ClaimNotPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClaimNotPending {}

#[derive(Debug)]
pub(crate) struct ClaimApproved(pub String);

impl std::fmt::Display for ClaimApproved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClaimApproved {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimAnswer {
    Approve,
    Drop,
}

impl ClaimAnswer {
    pub fn parse(s: &str) -> Option<ClaimAnswer> {
        match s {
            "approve" => Some(ClaimAnswer::Approve),
            "drop" => Some(ClaimAnswer::Drop),
            _ => None,
        }
    }

    pub fn marker(self) -> &'static str {
        match self {
            ClaimAnswer::Approve => "approve",
            ClaimAnswer::Drop => "drop",
        }
    }
}

pub(crate) fn claim_decide(data: &Path, name: &str, version: &str, answer: ClaimAnswer) -> Result<(String, Option<String>)> {
    let path = home::path(data);
    let short = crate::inbox::ask::short_version(version);
    let not_pending = || ClaimNotPending(format!("no pending claim version {short} of `{name}`"));
    let approved = || {
        ClaimApproved(format!(
            "claim version {short} of `{name}` is approved, not pending: drop it with \
             `devsandbox access revoke {name} --version {short}`"
        ))
    };
    match answer {
        ClaimAnswer::Approve => {
            let home = home::load(&path)?;
            let pending = home
                .get(name)
                .and_then(|e| e.pending.iter().find(|p| p.version == version))
                .cloned()
                .ok_or_else(not_pending)?;
            let note = approve_pending(&path, name, &pending)?;
            Ok((approved_line(name, &pending), note))
        }
        ClaimAnswer::Drop => {
            home::update(&path, |h| {
                let e = h.get_mut(name).ok_or_else(not_pending)?;
                if e.approved.iter().any(|v| v.version == version) {
                    return Err(approved().into());
                }
                let before = e.pending.len();
                e.pending.retain(|v| v.version != version);
                if e.pending.len() == before {
                    return Err(not_pending().into());
                }
                Ok(())
            })?;
            Ok((format!("dropped pending claim version {short} of `{name}`"), None))
        }
    }
}

fn approve_pending(path: &Path, name: &str, pending: &Version) -> Result<Option<String>> {
    let no_orgs = home::update(path, |h| {
        let entry = h.get_mut(name).ok_or_else(|| ClaimNotPending(format!("credential `{name}` is gone")))?;
        if !entry.pending.iter().any(|p| p.version == pending.version) {
            return Err(ClaimNotPending(format!("claim version {} of `{name}` is no longer pending", pending.short())).into());
        }
        entry.approve(pending.clone());
        Ok(entry.orgs.is_empty())
    })?;
    let fenced = crate::credentials::claim::from_canonical(&pending.claim).is_ok_and(|(_, p)| p.orgs.is_some());
    Ok((no_orgs && fenced).then(|| crate::commands::login::no_orgs_note(name, path)))
}

fn pick_pending<'a>(name: &str, pending: &'a [Version], version: Option<&str>) -> Result<&'a Version> {
    let list = || pending.iter().map(Version::short).collect::<Vec<_>>().join(", ");
    match version {
        Some(v) => {
            let found: Vec<&Version> = pending.iter().filter(|p| !v.is_empty() && p.version.starts_with(v)).collect();
            match found.as_slice() {
                [one] => Ok(one),
                [] => bail!("no pending claim version `{v}` for `{name}` (pending: {})", or_none(&list())),
                _ => bail!("`{v}` names several pending claim versions of `{name}`: give more of it"),
            }
        }
        None => match pending {
            [] => bail!("nothing pending for `{name}`"),
            [one] => Ok(one),
            _ => bail!("`{name}` has {} pending claim versions ({}): pass --version", pending.len(), list()),
        },
    }
}

pub(crate) fn approve_route(arg: &str, version: Option<&str>, for_: Option<&str>, name: Option<&str>) -> Result<Option<Answer>> {
    if !asks::is_request_id(arg) {
        if for_.is_some() {
            bail!("`--for` answers a permission request (`R-…`), not a credential's claim version");
        }
        if name.is_some() {
            bail!("`--name` names the credential a login request (`R-…`) creates, not a claim version");
        }
        return Ok(None);
    }
    if let Some(name) = name {
        crate::credentials::check_name(name)?;
        if for_.is_some_and(|f| f != "once") {
            bail!("`--name` goes with a login request's `--for once`");
        }
    }
    if version.is_some() {
        bail!("`--version` names a claim version of a credential, not of a request");
    }
    match Answer::parse(for_.unwrap_or("once")) {
        Some(a) if a.allows() => Ok(Some(a)),
        _ => bail!("`--for` takes once, instance or always (`devsandbox access deny` denies)"),
    }
}

pub(crate) fn deny_route(arg: &str) -> Result<()> {
    if asks::is_request_id(arg) {
        return Ok(());
    }
    bail!(
        "`{arg}` isn't a request id (`R-` and 12 characters, as `devsandbox access pending` lists them); \
         a credential's pending claim version is dropped with `devsandbox access revoke {arg} --version <v>`"
    )
}

type Call<'a> = dyn FnMut(&str, Value) -> Result<Response> + 'a;

#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    requests: Vec<AccessRequest>,
}

fn connect() -> Result<Conn> {
    client::connect(&endpoint::socket_dir()?, "cli").context("permission requests need devsandbox serve")
}

fn result<T: DeserializeOwned>(r: Response, method: &str) -> Result<T> {
    if let Some(e) = r.error {
        bail!("{}", e.message);
    }
    serde_json::from_value(r.result.unwrap_or(Value::Null)).with_context(|| format!("unexpected {method} answer"))
}

fn requests(call: &mut Call) -> Result<Vec<AccessRequest>> {
    let listed: Pending = result(call("access.pending", Value::Null)?, "access.pending")?;
    Ok(listed.requests)
}

pub fn pending(json: bool) -> Result<()> {
    let mut conn = connect()?;
    let requests = requests(&mut |m, p| conn.call(m, p))?;
    if json {
        let data = Pending { requests };
        println!("{}", serde_json::to_string_pretty(&Envelope::new(&data)).context("serialize access pending")?);
    } else {
        print!("{}", pending_text(Style::stdout(), &requests, now(), crate::inbox::clock::local_utc_offset()));
    }
    Ok(())
}

fn pending_text(style: Style, list: &[AccessRequest], now: u64, utc_offset: i64) -> String {
    if list.is_empty() {
        return "no pending requests\n".into();
    }
    let cells: Vec<[Cell; 8]> = list
        .iter()
        .map(|r| {
            let held = match r.waiting {
                0 => Cell::new("no", Role::Dim),
                1 => Cell::new("yes", Role::Warn),
                n => Cell::new(format!("yes ({n} calls)"), Role::Warn),
            };
            [
                r.id.as_str().into(),
                Cell::new(r.instance.as_str(), Role::Name),
                r.credential.as_str().into(),
                r.scope.as_str().into(),
                r.repo.as_deref().map_or_else(|| Cell::new("-", Role::Dim), Cell::from),
                call_text(r).into(),
                Cell::new(crate::inbox::clock::short_age(r.opened_at, now, utc_offset), Role::Dim),
                held,
            ]
        })
        .collect();
    crate::render::table(style, &["ID", "INSTANCE", "CREDENTIAL", "SCOPE", "REPO", "CALL", "AGE", "HELD"], &cells)
}

fn call_text(r: &AccessRequest) -> String {
    if let Some(login) = &r.login {
        return match &login.account {
            Some(account) => format!("login as {account} ({})", replacing(login)),
            None => format!("`{}` login ({})", r.kind, replacing(login)),
        };
    }
    match &r.presence {
        Some(target) => format!("{} {} (presence: {target})", r.method, r.route),
        None => format!("{} {}", r.method, r.route),
    }
}

pub fn decide(id: &str, answer: Answer, name: Option<&str>) -> Result<()> {
    let mut conn = connect()?;
    let done = decide_with(id, answer, name, &mut |m, p| conn.call(m, p), &mut |line| println!("{line}"))?;
    println!("{}", Style::stdout().ok(&done));
    Ok(())
}

fn not_found(id: &str) -> String {
    format!("no pending request `{id}` (answered already, or expired)")
}

fn decide_with(id: &str, answer: Answer, name: Option<&str>, call: &mut Call, show: &mut dyn FnMut(&str)) -> Result<String> {
    let listed = requests(call)?;
    let Some(request) = listed.iter().find(|r| r.id == id) else { bail!("{}", not_found(id)) };
    show(&format!("request {id}: {}", what(request)));
    if let Some(note) = request.login.as_ref().and_then(|l| l.note.as_deref()) {
        show(&format!("note: {note}"));
    }
    if answer == Answer::Always && request.presence.is_some() {
        bail!("request {id} is a presence request: answer it `--for once` or `--for instance`, never always");
    }
    match &request.login {
        Some(_) if matches!(answer, Answer::Instance | Answer::Always) => {
            bail!("request {id} is a login request: approve it once (no `--for`) or deny it, never for an instance or always")
        }
        Some(login) if name.is_some() && adds(login) => bail!(
            "request {id} adds profile `{}`'s secret to credential `{}`: `--name` is only for a new credential",
            login.profile.as_deref().unwrap_or_default(),
            login_credential(request)
        ),
        Some(login) if name.is_some() && !login.new => {
            bail!("request {id} replaces credential `{}`'s token: `--name` is only for a new credential", request.credential)
        }
        None if name.is_some() => bail!("request {id} isn't a login request: `--name` is only for a login on a new credential"),
        _ => {}
    }
    let mut params = json!({ "request": id, "answer": answer.marker() });
    if let Some(name) = name {
        params["name"] = json!(name);
    }
    let r = call("access.decide", params)?;
    if r.error.as_ref().is_some_and(|e| e.code == "not-found") {
        bail!("{}", not_found(id));
    }
    #[derive(Deserialize)]
    struct Decided {
        request: AccessRequest,
    }
    let decided: Decided = result(r, "access.decide")?;
    Ok(decided_line(&decided.request, answer, name))
}

pub(crate) fn as_account(login: &AccessLogin) -> String {
    login.account.as_ref().map(|a| format!(" as {a}")).unwrap_or_default()
}

fn whose(r: &AccessRequest, login: &AccessLogin) -> String {
    match &login.account {
        Some(account) => format!("as {account}"),
        None => format!("from its `{}` login", r.kind),
    }
}

pub(crate) fn replacing(login: &AccessLogin) -> String {
    tokens::login_writes(login.new, login.profile.as_deref(), login.replaces.as_deref())
}

fn adds(login: &AccessLogin) -> bool {
    tokens::login_adds(login.new, login.profile.as_deref(), login.replaces.as_deref())
}

pub(crate) fn login_credential(r: &AccessRequest) -> String {
    crate::credentials::SecretKey::parse(&r.credential).map_or_else(|_| r.credential.clone(), |k| k.name)
}

pub(crate) fn request_text(r: &AccessRequest) -> (String, Vec<(&'static str, String)>) {
    if let Some(login) = &r.login {
        let question = format!(
            "`{}` (sandbox {}) logs in credential `{}` ({}, {}){}",
            r.instance,
            r.sandbox,
            login_credential(r),
            r.kind,
            replacing(login),
            as_account(login)
        );
        let mut fields: Vec<(&'static str, String)> = login.note.iter().map(|n| ("note", n.clone())).collect();
        fields.push(("request", r.id.clone()));
        return (question, fields);
    }
    let question = format!("`{}` (sandbox {}) asks for credential `{}` ({})", r.instance, r.sandbox, r.credential, r.kind);
    let scope = match &r.repo {
        Some(repo) => format!("{} on {repo}", r.scope),
        None => r.scope.clone(),
    };
    let mut fields = vec![("scope", scope), ("call", format!("{} {}", r.method, r.route))];
    if let Some(target) = &r.presence {
        fields.push(("target", format!("{target} (a person approves each one)")));
    }
    fields.push(("request", r.id.clone()));
    (question, fields)
}

fn what(r: &AccessRequest) -> String {
    if let Some(login) = &r.login {
        return format!(
            "`{}` (sandbox {}) logs in credential `{}` ({}, {}){}",
            r.instance,
            r.sandbox,
            login_credential(r),
            r.kind,
            replacing(login),
            as_account(login)
        );
    }
    format!(
        "`{}` (sandbox {}) asks `{}` {} for {}",
        r.instance,
        r.sandbox,
        r.credential,
        on_repo(&r.scope, r.repo.as_deref()),
        call_text(r)
    )
}

pub(crate) fn decided_line(r: &AccessRequest, answer: Answer, name: Option<&str>) -> String {
    let id = &r.id;
    if let Some(login) = &r.login {
        let credential = name.unwrap_or(&r.credential);
        let whose = whose(r, login);
        return match answer {
            Answer::Deny | Answer::DenyOnce => format!("denied login {id}: `{}` {whose}, nothing stored", r.instance),
            _ if login.new => format!("confirmed login {id}: `{}` creates credential `{credential}` {whose}", r.instance),
            _ if adds(login) => format!(
                "confirmed login {id}: `{}` adds profile `{}`'s secret to credential `{}` {whose}",
                r.instance,
                login.profile.as_deref().unwrap_or_default(),
                login_credential(r)
            ),
            _ if login.replaces.as_deref() == Some(tokens::NOTHING_STORED) => {
                format!("confirmed login {id}: `{}` fills credential `{credential}`, which held no token, {whose}", r.instance)
            }
            _ => {
                let was = login.replaces.as_deref().map(|w| format!(" ({w})")).unwrap_or_default();
                format!("confirmed login {id}: `{}` replaces credential `{credential}`'s token{was}, {whose}", r.instance)
            }
        };
    }
    let mut scope = on_repo(&r.scope, r.repo.as_deref());
    if let Some(target) = &r.presence {
        scope.push_str(&format!(" for {target}"));
    }
    let covers = format!("`{}` `{}` {scope}", r.instance, r.credential);
    match answer {
        Answer::Once if r.held => format!("approved {id} once: {covers}"),
        Answer::Once => format!("approved {id} once: {covers} (no call waits on it: the instance's next matching call within 5 minutes takes it)"),
        Answer::Instance => format!(
            "approved {id} for this instance: {covers}, until its `rm` (`devsandbox access revoke {id}` drops it)"
        ),
        Answer::Always => format!(
            "approved {id} always: a rule on `{}` lets sandbox {}'s {scope} through (`devsandbox access revoke {id}` drops it)",
            r.credential.split_once('@').map_or(r.credential.as_str(), |(name, _)| name),
            r.sandbox
        ),
        Answer::Deny => format!("denied {id}: {covers}, kept until `devsandbox access revoke {id}`"),
        Answer::DenyOnce => format!("denied {id} once: {covers}, nothing kept"),
    }
}

fn or_none(list: &str) -> &str {
    if list.is_empty() { "none" } else { list }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::login::tests::{Script, temp};
    use crate::credentials::home::Entry;
    use crate::credentials::home::tests::sentry;
    use crate::credentials::store::{Record, Secret, Store};

    #[test]
    fn approves_the_pending_version_after_its_diff() {
        let data = temp("approve");
        let path = home::path(&data);
        assert!(approve_at(&data, "s", None, true, &mut Script::new(true, &[], None)).is_err());
        Store::in_data(&data).put("s", &Record::token(Secret::new("keep".into()))).unwrap();
        let mut newer = sentry();
        newer.pinned.never.pop();
        home::update(&path, |h| {
            let mut e = Entry::new("sentry", None);
            e.approve(Version::of(&sentry()));
            h.insert("s".into(), e);
            Ok(())
        })
        .unwrap();
        let err = approve_at(&data, "s", None, true, &mut Script::new(true, &[], None)).unwrap_err();
        assert!(err.to_string().contains("nothing pending"), "{err}");
        home::update(&path, |h| home::record_pending(h, "s", &newer.canonical())).unwrap();

        let err = approve_at(&data, "s", None, false, &mut Script::new(false, &[], None)).unwrap_err();
        assert!(err.to_string().contains("pass --yes"), "{err}");
        let mut term = Script::new(true, &["Refuse"], None);
        assert!(approve_at(&data, "s", None, false, &mut term).is_err());
        assert!(term.shown.contains("against approved "), "{}", term.shown);
        assert!(term.shown.contains("\n▾ never\n  - "), "{}", term.shown);
        assert!(term.shown.ends_with("Approve this claim version for `s`?"), "{}", term.shown);
        let mut term = Script::new(true, &[crate::commands::login::tests::ESC], None);
        let err = approve_at(&data, "s", None, false, &mut term).unwrap_err();
        assert!(err.to_string().contains("not approved"), "a cancel refuses: {err}");
        assert_eq!(home::load(&path).unwrap()["s"].pending.len(), 1);

        let done = approve_at(&data, "s", Some(&newer.version()[..8]), false, &mut Script::new(true, &["Approve"], None)).unwrap();
        assert!(done.starts_with("approved claim version"), "{done}");
        let e = &home::load(&path).unwrap()["s"];
        assert!(e.pending.is_empty());
        assert_eq!(e.latest_approved().unwrap().version, newer.version());
        assert_eq!(e.approved.len(), 2, "the older version stays for instances pinned to it");
        assert_eq!(Store::in_data(&data).token_now("s").unwrap().unwrap().expose(), "keep");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn approve_shows_which_placed_sandbox_asked_and_keeps_no_origin_once_approved() {
        let data = temp("approve-origin");
        let path = home::path(&data);
        let origin = home::Origin { member: "box".into(), placement: "P-0123456789AB".into(), instance: "web-2".into() };
        home::update(&path, |h| {
            h.insert("s".into(), Entry::new("sentry", None));
            home::record_pending_from(h, "s", &sentry().canonical(), Some(&origin))
        })
        .unwrap();
        assert_eq!(home::load(&path).unwrap()["s"].pending[0].origin.as_ref(), Some(&origin), "kept in credentials.toml");
        let mut term = Script::new(true, &["Approve"], None);
        approve_at(&data, "s", None, false, &mut term).unwrap();
        let short = &sentry().version()[..12];
        assert!(term.shown.starts_with(&format!("claim version {short} was asked by `web-2` on `box` (placement P-0123456789AB)\n")), "{}", term.shown);
        assert_eq!(home::load(&path).unwrap()["s"].approved[0].origin, None);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_inbox_shows_a_pending_version_as_the_cli_prints_it_off_a_terminal() {
        let data = temp("approve-text");
        let path = home::path(&data);
        let origin = home::Origin { member: "box".into(), placement: "P-0123456789AB".into(), instance: "web-2".into() };
        let mut newer = sentry();
        newer.pinned.never.pop();
        home::update(&path, |h| {
            let mut e = Entry::new("sentry", None);
            e.approve(Version::of(&sentry()));
            h.insert("s".into(), e);
            home::record_pending_from(h, "s", &newer.canonical(), Some(&origin))
        })
        .unwrap();
        let mut term = Script::new(false, &[], None);
        assert!(approve_at(&data, "s", None, false, &mut term).is_err(), "no terminal: shown, then refused");
        let home = home::load(&path).unwrap();
        let text = pending_review_text(&home["s"], &home["s"].pending[0]).unwrap();
        assert_eq!(text, term.shown);
        assert!(text.starts_with("claim version ") && text.contains(" was asked by `web-2` on `box`") && text.contains("against approved "), "{text}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn approving_an_org_fence_for_a_credential_naming_no_orgs_notes_it() {
        let data = temp("approve-orgs");
        let path = home::path(&data);
        let fenced = crate::broker::policy::tests::org_fenced();
        home::update(&path, |h| {
            let mut e = Entry::new("sentry", None);
            e.approve(Version::of(&sentry()));
            h.insert("s".into(), e);
            home::record_pending(h, "s", &fenced.canonical())
        })
        .unwrap();
        let done = approve_at(&data, "s", None, true, &mut Script::new(true, &[], None)).unwrap();
        assert!(done.contains("\nnote: `s` names no orgs"), "{done}");

        home::update(&path, |h| {
            let mut e = Entry::new("sentry", None);
            e.orgs = vec!["acme".into()];
            h.insert("t".into(), e);
            home::record_pending(h, "t", &fenced.canonical())
        })
        .unwrap();
        let done = approve_at(&data, "t", None, true, &mut Script::new(true, &[], None)).unwrap();
        assert!(!done.contains("note"), "{done}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn picks_a_pending_version() {
        let v = |c: &str| Version { version: c.into(), claim: String::new(), origin: None };
        let two = [v("abc1"), v("abd2")];
        assert_eq!(pick_pending("s", &two[..1], None).unwrap().version, "abc1");
        assert!(pick_pending("s", &two, None).unwrap_err().to_string().contains("pass --version"));
        assert_eq!(pick_pending("s", &two, Some("abd")).unwrap().version, "abd2");
        assert!(pick_pending("s", &two, Some("ab")).unwrap_err().to_string().contains("several"));
        assert!(pick_pending("s", &two, Some("")).is_err());
        assert!(pick_pending("s", &[], Some("x")).unwrap_err().to_string().contains("(pending: none)"));
    }

    use crate::broker::policy::tests::{claims, instance};
    use crate::credentials::claim::Claim;
    use crate::credentials::store::OAuthToken;

    fn trimmed(n: usize) -> Claim {
        let mut c = sentry();
        for _ in 0..n {
            c.pinned.never.pop();
        }
        c
    }

    fn with_claim(key: &str, claim: &Claim, profile: Option<&str>) -> Instance {
        let mut inst = instance(key, claims(std::slice::from_ref(claim), &["sntrys_x"]));
        inst.profile = profile.map(String::from);
        inst
    }

    fn home_fixture() -> Home {
        let mut work = Entry::new("sentry", Some(vec!["work".into()]));
        work.approve(Version::of(&trimmed(0)));
        work.approve(Version::of(&trimmed(1)));
        work.pending.push(Version::of(&trimmed(2)));
        Home::from([
            ("sentry-work".to_string(), work),
            ("sentry-oss".to_string(), Entry::new("sentry", Some(vec!["oss".into()]))),
            ("gh".to_string(), Entry::new("github", None)),
        ])
    }

    fn state_fixture() -> State {
        let mut state = State::default();
        for (key, claim, profile) in [
            ("w0", trimmed(0), Some("work")),
            ("w2", trimmed(2), Some("work")),
            ("named", trimmed(1), Some("oss")),
            ("lost", trimmed(1), Some("work")),
            ("stray", trimmed(1), Some("home")),
        ] {
            state.instances.insert(key.into(), with_claim(key, &claim, profile));
        }
        state.instances.insert("plain".into(), instance("plain", Vec::new()));
        state
    }

    fn access_fixture(inst: &Instance) -> Result<BTreeMap<String, Access>> {
        match inst.instance_id.as_str() {
            "lost-id" => bail!("no devsandboxes.toml"),
            "named-id" => Ok(BTreeMap::from([(
                "sentry".to_string(),
                toml::from_str::<Access>("credential = \"sentry-oss\"").unwrap(),
            )])),
            _ => Ok(BTreeMap::new()),
        }
    }

    fn data_fixture(tag: &str) -> std::path::PathBuf {
        let data = temp(tag);
        let home = home_fixture();
        home::update(&home::path(&data), |h| {
            *h = home;
            Ok(())
        })
        .unwrap();
        data
    }

    const STATIC: &str = "sntrys_REALSECRET";

    fn oauth_record() -> Record {
        Record::OAuth(OAuthToken {
            access_token: Secret::new("ghu_REALACCESS".into()),
            refresh_token: Some(Secret::new("ghr_REALREFRESH".into())),
            expires_at: Some(1_800_000_000),
            refresh_expires_at: Some(1_900_000_000),
            token_url: "https://github.com/login/oauth/access_token".into(),
            client_id: "Iv1.abc".into(),
            client_secret: None,
            scope: None,
            resource: None,
            body: Default::default(),
            id_claims: None,
        })
    }

    #[test]
    fn instances_map_to_the_entry_they_take() {
        let uses = uses(&home_fixture(), &state_fixture(), &mut access_fixture);
        let row = |u: &Use| (u.instance.clone(), u.version == trimmed(0).version(), u.approved, u.unknown.is_some());
        let work: Vec<_> = uses["sentry-work"].iter().map(row).collect();
        assert_eq!(work, [("lost".into(), false, true, true), ("w0".into(), true, true, false), ("w2".into(), false, false, false)]);
        let oss: Vec<_> = uses["sentry-oss"].iter().map(row).collect();
        assert_eq!(oss, [("lost".into(), false, false, true), ("named".into(), false, false, false)]);
        assert!(uses["sentry-work"][0].unknown.as_ref().unwrap().contains("cannot read its config: no devsandboxes.toml"));
        assert!(!uses.contains_key("gh"));
    }

    #[test]
    fn mcp_credentials_are_listed_last_each_group_by_name() {
        let data = data_fixture("ls-order");
        let one = home::load(&home::path(&data)).unwrap().into_values().next().unwrap();
        let home: home::Home = [("mcp:notion", "mcp:notion"), ("sentry", "sentry"), ("mcp:linear", "mcp:linear"), ("linear-acme", "mcp:linear"), ("gh", "github")]
            .into_iter()
            .map(|(name, kind)| (name.to_string(), Entry { kind: kind.into(), ..one.clone() }))
            .collect();
        let names: Vec<&str> = listing_order(&home).into_iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["gh", "sentry", "linear-acme", "mcp:linear", "mcp:notion"], "by kind: an MCP credential under another name goes last too");
    }

    #[test]
    fn lists_with_unused_versions_and_renders() {
        let data = data_fixture("ls");
        Store::in_data(&data).put("sentry-work", &Record::token(Secret::new(STATIC.into()))).unwrap();
        let mut state = state_fixture();
        state.instances.remove("lost");
        let list = list_at(&data, &state, Some("sentry-work"), &mut access_fixture, 0).unwrap();
        let c = &list[0];
        let marks: Vec<(bool, bool)> = c.approved.iter().chain(&c.pending).map(|r| (r.latest, r.unused)).collect();
        assert_eq!(marks, [(false, false), (true, false), (false, false)], "v0 and v2 pinned, v1 latest");

        state.instances.remove("w0");
        state.instances.remove("w2");
        let list = list_at(&data, &state, None, &mut access_fixture, 0).unwrap();
        assert_eq!(list.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["gh", "sentry-oss", "sentry-work"]);
        let c = &list[2];
        let marks: Vec<(bool, bool)> = c.approved.iter().chain(&c.pending).map(|r| (r.latest, r.unused)).collect();
        assert_eq!(marks, [(false, true), (true, false), (false, true)]);

        let (v0, v1, v2) = (trimmed(0).version(), trimmed(1).version(), trimmed(2).version());
        let text = render(Style::plain(), &list, 0);
        let want = format!(
            "gh: github, source file\n  token     none stored: `devsandbox login gh`\n  profiles  every profile\n  \
             max       every scope\n  approved  none\n  instances none here\n\n\
             sentry-oss: sentry, source file\n  token     none stored: `devsandbox login sentry-oss`\n  \
             profiles  oss\n  max       every scope\n  approved  none\n  instances\n    named  {}  not approved\n\n\
             sentry-work: sentry, source file\n  token     static\n  profiles  work\n  max       every scope\n  \
             orgs      none (org routes refused)\n  approved  {} (unused), {} (latest)\n  pending   {} (unused)\n  instances none here\n",
            &v1[..12],
            &v0[..12],
            &v1[..12],
            &v2[..12]
        );
        assert_eq!(text, want);
        assert!(!text.contains(STATIC));
        assert_eq!(render(Style::plain(), &[], 0), "no credentials on this host: `devsandbox login <credential>` adds one\n");

        let err = list_at(&data, &state, Some("nope"), &mut access_fixture, 0).unwrap_err().to_string();
        assert!(err.contains("no credential `nope`"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn unknown_instances_render_and_keep_versions_used() {
        let data = data_fixture("ls-unknown");
        let mut state = State::default();
        state.instances.insert("lost".into(), with_claim("lost", &trimmed(0), Some("work")));
        let list = list_at(&data, &state, Some("sentry-work"), &mut access_fixture, 0).unwrap();
        assert!(!list[0].approved[0].unused, "an unknown instance may pin it");
        let text = render(Style::plain(), &list, 0);
        assert!(
            text.contains(&format!(
                "  instances\n    lost  {}  approved  (may take another credential: cannot read its config: no devsandboxes.toml)\n",
                &trimmed(0).version()[..12]
            )),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    const ALWAYS: &str = "R-AAAAAAAAAAAA";
    const KEPT: &str = "R-BBBBBBBBBBBB";

    fn answers_fixture(tag: &str) -> std::path::PathBuf {
        let data = data_fixture(tag);
        home::update(&home::path(&data), |h| {
            h.get_mut("gh").unwrap().rules = vec![
                Rule { scope: "pr.write".into(), repo: Some("o/r".into()), sandbox: Some("web".into()), profile: None, id: Some(ALWAYS.into()) },
                Rule { scope: "issues.read".into(), repo: None, sandbox: None, profile: Some("work".into()), id: None },
            ];
            Ok(())
        })
        .unwrap();
        let kept = |id: &str, instance: &str, credential: &str, repo: Option<&str>, answer| Remembered {
            id: id.into(),
            instance_id: format!("{instance}-id"),
            instance: instance.into(),
            credential: credential.into(),
            scope: "other".into(),
            repo: repo.map(String::from),
            presence: None,
            answer,
            at: "2026-11-23T10:00:00Z".into(),
        };
        answers::update(&answers::path(&data), |a| {
            answers::record(a, kept(KEPT, "w0", "gh", Some("o/r"), Kind::Deny));
            answers::record(a, kept("R-CCCCCCCCCCCC", "w1", "sentry-work", None, Kind::Instance));
        })
        .unwrap();
        data
    }

    #[test]
    fn ls_shows_rules_and_kept_answers_per_credential() {
        let data = answers_fixture("ls-answers");
        let list = list_at(&data, &state_fixture(), None, &mut access_fixture, 0).unwrap();
        let gh = list.iter().find(|c| c.name == "gh").unwrap();
        assert_eq!(gh.secrets[0].answers.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [KEPT]);
        let json = serde_json::to_value(gh).unwrap();
        assert_eq!(
            json["rules"],
            serde_json::json!([
                {"scope": "pr.write", "repo": "o/r", "sandbox": "web", "id": ALWAYS},
                {"scope": "issues.read", "profile": "work"},
            ])
        );
        assert_eq!(
            json["secrets"][0]["answers"][0],
            serde_json::json!({"id": KEPT, "instance_id": "w0-id", "instance": "w0", "credential": "gh", "scope": "other",
                               "repo": "o/r", "answer": "deny", "at": "2026-11-23T10:00:00Z"})
        );
        let text = render(Style::plain(), &list, 0);
        let want = format!(
            "  rules\n    pr.write on o/r, sandbox web  ({ALWAYS})\n    issues.read, profile work  (by hand)\n  \
             answers\n    w0  other on o/r  deny  {KEPT}  2026-11-23T10:00:00Z\n"
        );
        assert!(text.contains(&want), "{text}");
        assert!(text.contains("  answers\n    w1  other  this instance  R-CCCCCCCCCCCC  2026-11-23T10:00:00Z\n"), "{text}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revoke_by_request_id_drops_its_kept_answer_or_rule() {
        let data = answers_fixture("revoke-answer");
        let done = revoke_answer_at(&data, KEPT).unwrap();
        assert_eq!(done, format!("dropped the deny answer of request {KEPT} (`gh` other on o/r for instance `w0`): its calls are asked again"));
        let left = answers::load(&answers::path(&data)).unwrap();
        assert_eq!(left.answers.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["R-CCCCCCCCCCCC"]);

        let done = revoke_answer_at(&data, ALWAYS).unwrap();
        assert_eq!(done, format!("dropped the rule of request {ALWAYS} on `gh` (pr.write on o/r, sandbox web): its calls are asked again"));
        let rules = home::load(&home::path(&data)).unwrap()["gh"].rules.clone();
        assert_eq!(rules.iter().map(|r| r.scope.as_str()).collect::<Vec<_>>(), ["issues.read"], "the hand-written one stays");

        let err = revoke_answer_at(&data, ALWAYS).unwrap_err().to_string();
        assert_eq!(err, format!("no rule or kept answer from request {ALWAYS} on this host"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn json_shape_and_oauth_tokens_without_values() {
        let data = data_fixture("ls-json");
        Store::in_data(&data).put("gh", &oauth_record()).unwrap();
        home::update(&home::path(&data), |h| {
            let gh = h.get_mut("gh").unwrap();
            gh.max = Some(vec!["repo.read".into()]);
            gh.approvers = vec!["laptop".into()];
            gh.broad = true;
            Ok(())
        })
        .unwrap();
        let list = list_at(&data, &state_fixture(), Some("gh"), &mut access_fixture, 0).unwrap();
        let cli = ls_json_at(&data, &state_fixture(), Some("gh"), &mut access_fixture, 0).unwrap();
        let json = serde_json::to_value(Envelope::new(&cli)).unwrap();
        let c = &json["data"][0];
        assert_eq!(
            *c,
            serde_json::json!({
                "name": "gh", "kind": "github", "source": "file",
                "token": {"type": "oauth", "expires_at": 1_800_000_000u64, "refresh_expires_at": 1_900_000_000u64,
                          "refreshable": true, "scope": null},
                "profiles": null, "max": ["repo.read"], "approvers": ["laptop"], "broad": true,
                "orgs": [], "org_fence": false,
                "approved": [], "pending": [], "broken": null,
                "expires": {"at": 1_900_000_000u64, "days": 21990, "expired": false, "warn": false},
                "instances": [], "rules": [], "answers": [],
                "secrets": [{
                    "key": "gh", "profile": null, "reach": {"profiles": null, "except": []},
                    "token": {"type": "oauth", "expires_at": 1_800_000_000u64, "refresh_expires_at": 1_900_000_000u64,
                              "refreshable": true, "scope": null},
                    "broken": null,
                    "expires": {"at": 1_900_000_000u64, "days": 21990, "expired": false, "warn": false},
                    "instances": [], "answers": [],
                }],
            })
        );
        let text = serde_json::to_string(&json).unwrap() + &render(Style::plain(), &list, 0);
        for secret in ["ghu_REALACCESS", "ghr_REALREFRESH"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.contains("\n  broad     its token may reach every repo the account can access (login --broad)\n"), "{text}");

        let broken = Broken { at: "2026-11-21T10:00:00Z".into(), reason: "its refresh was refused".into() };
        home::mark_broken(&home::path(&data), &crate::credentials::SecretKey::shared("sentry-work"), broken).unwrap();
        let list = list_at(&data, &state_fixture(), Some("sentry-work"), &mut access_fixture, 0).unwrap();
        let json = serde_json::to_value(&ls_json_at(&data, &state_fixture(), Some("sentry-work"), &mut access_fixture, 0).unwrap()[0]).unwrap();
        assert_eq!(json["broken"], serde_json::json!({"at": "2026-11-21T10:00:00Z", "reason": "its refresh was refused"}));
        let text = render(Style::plain(), &list, 0);
        assert!(
            text.contains(
                "  broken    its refresh was refused (since 2026-11-21T10:00:00Z): `devsandbox login sentry-work`\n"
            ),
            "{text}"
        );
        assert_eq!(json["token"], serde_json::json!({"type": "missing"}));
        assert_eq!(json["broad"], false);
        assert!(!text.contains("broad"), "{text}");
        assert_eq!(json["approved"][1], serde_json::json!({"version": trimmed(1).version(), "latest": true, "unused": false}));
        assert_eq!(json["instances"][1], serde_json::json!({"instance": "w0", "version": trimmed(0).version(), "approved": true}));
        assert!(json["instances"][0]["unknown"].as_str().unwrap().contains("cannot read its config"));
        assert!(text.contains("\n  orgs      none (org routes refused)\n"), "{text}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn orgs_show_and_an_org_fence_with_none_is_flagged() {
        let data = data_fixture("ls-orgs");
        let fenced = Version::of(&crate::broker::policy::tests::org_fenced());
        home::update(&home::path(&data), |h| {
            h.get_mut("sentry-oss").unwrap().approve(fenced.clone());
            let work = h.get_mut("sentry-work").unwrap();
            work.approve(fenced.clone());
            work.orgs = vec!["acme".into(), "beta".into()];
            Ok(())
        })
        .unwrap();
        let list = list_at(&data, &State::default(), None, &mut access_fixture, 0).unwrap();
        let json = serde_json::to_value(&list).unwrap();
        let orgs: Vec<_> = json.as_array().unwrap().iter().map(|c| (c["orgs"].clone(), c["org_fence"].clone())).collect();
        assert_eq!(
            orgs,
            [
                (serde_json::json!([]), serde_json::json!(false)),
                (serde_json::json!([]), serde_json::json!(true)),
                (serde_json::json!(["acme", "beta"]), serde_json::json!(true)),
            ]
        );
        let text = render(Style::plain(), &list, 0);
        let blocks: Vec<&str> = text.split("\n\n").collect();
        assert!(!blocks[0].contains("orgs"), "{text}");
        assert!(blocks[1].contains("\n  orgs      none (org routes refused)\n"), "{text}");
        assert!(blocks[2].contains("\n  orgs      acme, beta\n"), "{text}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn expiry_is_shown_and_warned_of_within_fourteen_days() {
        let data = data_fixture("ls-expiry");
        let now = 1_800_000_000;
        let day = 86_400;
        Store::in_data(&data).put("sentry-work", &Record::token(Secret::new(STATIC.into()))).unwrap();
        let show = |data: &Path, now: u64| {
            let list = list_at(data, &State::default(), Some("sentry-work"), &mut access_fixture, now).unwrap();
            let text = render(Style::plain(), &list, now);
            (serde_json::to_value(&list[0]).unwrap()["secrets"][0]["expires"].clone(), text)
        };
        let (json, text) = show(&data, now);
        assert_eq!(json, serde_json::Value::Null, "a pasted token with no reported expiry");
        assert!(!text.contains("expires"), "{text}");

        home::set_expires_at(&home::path(&data), &crate::credentials::SecretKey::shared("sentry-work"), now + 30 * day).unwrap();
        let (json, text) = show(&data, now);
        assert_eq!(json, serde_json::json!({"at": now + 30 * day, "days": 30, "expired": false, "warn": false}));
        assert!(text.contains("  expires   in 30 days (2027-02-14T08:00:00Z)\n"), "{text}");
        let (json, text) = show(&data, now + 20 * day);
        assert_eq!(json["warn"], true);
        assert!(
            text.contains(
                "  expires   warning: in 10 days (2027-02-14T08:00:00Z): `devsandbox login sentry-work` replaces it\n"
            ),
            "{text}"
        );
        let (json, text) = show(&data, now + 31 * day);
        assert_eq!((json["expired"].clone(), json["warn"].clone()), (true.into(), false.into()));
        assert!(text.contains("  expires   warning: expired (2027-02-14T08:00:00Z)"), "{text}");

        Store::in_data(&data).put("sentry-work", &oauth_record()).unwrap();
        let (json, _) = show(&data, 1_900_000_000 - 3 * day);
        assert_eq!(json, serde_json::json!({"at": 1_900_000_000u64, "days": 3, "expired": false, "warn": true}));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn oauth_token_lines() {
        let t = |expires_at, refresh_expires_at, refreshable, scope: Option<&str>| Token::OAuth {
            expires_at,
            refresh_expires_at,
            refreshable,
            scope: scope.map(String::from),
        };
        let now = 1_800_000_000;
        assert_eq!(
            render_token(&t(Some(now + 3600), Some(now + 86_400), true, Some("repo")), "gh", now),
            "oauth, expires 2027-01-15T09:00:00Z, refreshable until 2027-01-16T08:00:00Z, scope `repo`"
        );
        assert_eq!(
            render_token(&t(Some(now), Some(now - 1), true, None), "gh", now),
            "oauth, expired 2027-01-15T08:00:00Z, refresh token expired 2027-01-15T07:59:59Z"
        );
        assert_eq!(render_token(&t(None, None, false, None), "gh", now), "oauth, no expiry, no refresh token");
        assert_eq!(render_token(&t(None, None, true, None), "gh", now), "oauth, no expiry, refreshable");
        assert_eq!(render_token(&Token::Unreadable { error: "bad".into() }, "gh", now), "unreadable: bad");
    }

    #[test]
    fn revokes_a_credential() {
        let data = data_fixture("revoke");
        let store = Store::in_data(&data);
        store.put("sentry-work", &Record::token(Secret::new(STATIC.into()))).unwrap();
        store.put("gh", &oauth_record()).unwrap();
        let state = state_fixture();
        let revoke = |name, yes, term: &mut Script| revoke_at(&data, &state, &data, name, None, false, yes, term, &mut access_fixture);

        let err = revoke("sentry-work", false, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert!(err.contains("pass --yes to revoke"), "{err}");
        let mut term = Script::new(true, &["Keep"], None);
        let err = revoke("sentry-work", false, &mut term).unwrap_err().to_string();
        assert!(err.contains("not revoked"), "{err}");
        assert!(
            term.shown.contains("instances that lose it: lost (perhaps: its credential can't be told), w0, w2\n"),
            "{}",
            term.shown
        );
        assert!(store.get("sentry-work").unwrap().is_some());
        assert!(home::load(&home::path(&data)).unwrap().contains_key("sentry-work"));

        let mut term = Script::new(true, &["Revoke"], None);
        let done = revoke("sentry-work", false, &mut term).unwrap();
        assert_eq!(done, "revoked `sentry-work`");
        assert!(!term.shown.contains(STATIC) && !done.contains(STATIC));
        assert_eq!(store.get("sentry-work").unwrap(), None);
        assert!(!home::load(&home::path(&data)).unwrap().contains_key("sentry-work"));

        let mut term = Script::new(false, &[], None);
        let done = revoke("gh", true, &mut term).unwrap();
        assert!(term.shown.contains("no instance here takes it"), "{}", term.shown);
        assert!(done.contains("stays valid at the provider"), "{done}");
        assert!(!done.contains("ghu_") && !term.shown.contains("ghu_"));
        assert_eq!(store.get("gh").unwrap(), None);
        assert!(revoke("gh", true, &mut Script::new(false, &[], None)).unwrap_err().to_string().contains("no credential `gh`"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revokes_a_version() {
        let data = data_fixture("revoke-version");
        let state = state_fixture();
        let path = home::path(&data);
        let (v0, v1, v2) = (trimmed(0).version(), trimmed(1).version(), trimmed(2).version());
        let revoke = |v: &str, yes, term: &mut Script| {
            revoke_at(&data, &state, &data, "sentry-work", Some(v), false, yes, term, &mut access_fixture)
        };

        assert!(revoke("", true, &mut Script::new(false, &[], None)).unwrap_err().to_string().contains("no claim version"));
        let err = revoke(&v0[..8], false, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert!(err.contains("pass --yes to revoke"), "{err}");

        let mut term = Script::new(true, &["Drop"], None);
        let done = revoke(&v0[..8], false, &mut term).unwrap();
        assert_eq!(done, format!("dropped approved claim version {} of `sentry-work`", &v0[..12]));
        assert!(
            term.shown.contains("instances pinning it get the not-approved refusal on their next call: w0\n"),
            "{}",
            term.shown
        );
        assert!(!term.shown.contains("latest"), "{}", term.shown);

        let mut term = Script::new(false, &[], None);
        revoke(&v1, true, &mut term).unwrap();
        assert!(term.shown.contains("no approved version is left"), "{}", term.shown);
        assert!(term.shown.contains("lost (perhaps"), "{}", term.shown);

        let mut term = Script::new(false, &[], None);
        let done = revoke(&v2[..10], true, &mut term).unwrap();
        assert!(done.starts_with("dropped pending claim version"), "{done}");
        assert!(!term.shown.contains("refusal"), "{}", term.shown);
        let e = &home::load(&path).unwrap()["sentry-work"];
        assert!(e.approved.is_empty() && e.pending.is_empty());
        let err = revoke(&v2[..10], true, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert!(err.contains("(versions: none)"), "{err}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn forget_narrows_a_folder_fence_and_ls_shows_it() {
        let root = temp("forget");
        let (folder, state) = (root.join("app"), root.join("state.toml"));
        std::fs::create_dir_all(&folder).unwrap();
        let key = remotes::folder_key(&folder.canonicalize().unwrap());
        assert!(forget_at(&state, &folder, "o/r").unwrap_err().to_string().contains("no remotes recorded"));
        State::update_at(&state, |s| {
            let record = crate::state::FolderRemotes { github: vec!["o/app".into(), "v/x".into()], ..Default::default() };
            s.folder_remotes.insert(key.clone(), record);
            let mut inst = instance("app", Vec::new());
            inst.base_folder = key.clone().into();
            inst.github_repos = vec!["o/app".into(), "v/x".into()];
            s.instances.insert("app".into(), inst);
            Ok(())
        })
        .unwrap();
        assert!(forget_at(&state, &folder, "o/nope").unwrap_err().to_string().contains("(it holds: o/app, v/x)"));
        assert!(forget_at(&state, &folder, "not a repo").is_err());

        let done = forget_at(&state, &folder, "https://github.com/V/X.git").unwrap();
        assert_eq!(done, format!("dropped `v/x` from `{key}`'s GitHub fence; these instances take it at their next start or rebuild: app"));
        let s = State::load_at(&state).unwrap();
        assert_eq!(s.folder_remotes[&key].github, ["o/app"]);
        assert_eq!(s.instances["app"].github_repos, ["o/app", "v/x"], "until its next start");
        let listed = fences(&s);
        assert_eq!(listed[0].instances, [FenceUse { instance: "app".into(), stale: true }]);
        assert_eq!(
            render_fences(Style::plain(), &listed),
            format!("\nGitHub repo fences (each folder's remotes at its first run):\n  {key}  o/app\n    instances  app (until its next start)\n")
        );
        remotes::refresh_at(&state, "app").unwrap();
        assert!(!fences(&State::load_at(&state).unwrap())[0].instances[0].stale);
        assert!(forget_at(&state, &folder, "v/x").is_err(), "never re-widened");
        assert_eq!(render_fences(Style::plain(), &[]), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn picks_any_version_and_names_the_latest_left() {
        let e = &home_fixture()["sentry-work"];
        let (v0, v1) = (trimmed(0).version(), trimmed(1).version());
        assert_eq!(pick_any("s", e, &v1[..12]).unwrap(), ("approved", &e.approved[1]));
        assert_eq!(pick_any("s", e, &trimmed(2).version()).unwrap().0, "pending");
        let common = v0.chars().zip(v1.chars()).take_while(|(a, b)| a == b).count();
        if common > 0 {
            assert!(pick_any("s", e, &v0[..common]).unwrap_err().to_string().contains("several"));
        }

        let data = data_fixture("revoke-latest");
        let mut term = Script::new(false, &[], None);
        revoke_at(&data, &State::default(), &data, "sentry-work", Some(&v1), false, true, &mut term, &mut access_fixture).unwrap();
        assert!(term.shown.contains(&format!("the latest approved version becomes {}\n", &v0[..12])), "{}", term.shown);
        let _ = std::fs::remove_dir_all(&data);
    }

    const PERSONAL_KEPT: &str = "R-DDDDDDDDDDDD";

    fn profiles_fixture(tag: &str) -> std::path::PathBuf {
        let data = temp(tag);
        home::update(&home::path(&data), |h| {
            let mut s = Entry::new("sentry", None);
            s.approve(Version::of(&trimmed(0)));
            s.rules = vec![Rule { scope: "other".into(), repo: None, sandbox: None, profile: Some("personal".into()), id: Some(ALWAYS.into()) }];
            let broken = Broken { at: "2026-11-21T10:00:00Z".into(), reason: "its refresh was refused".into() };
            s.for_.insert("personal".into(), home::ProfileSecret { expires_at: None, broken: Some(broken) });
            h.insert("s".into(), s);
            Ok(())
        })
        .unwrap();
        let store = Store::in_data(&data);
        store.put("s", &Record::token(Secret::new(STATIC.into()))).unwrap();
        store.put("s@personal", &oauth_record()).unwrap();
        let kept = |id: &str, instance: &str, credential: &str| Remembered {
            id: id.into(),
            instance_id: format!("{instance}-id"),
            instance: instance.into(),
            credential: credential.into(),
            scope: "other".into(),
            repo: None,
            presence: None,
            answer: Kind::Instance,
            at: "2026-11-23T10:00:00Z".into(),
        };
        answers::update(&answers::path(&data), |a| {
            answers::record(a, kept(KEPT, "w0", "s"));
            answers::record(a, kept(PERSONAL_KEPT, "p0", "s@personal"));
        })
        .unwrap();
        data
    }

    fn profiles_state() -> State {
        let mut state = State::default();
        for (key, profile) in [("w0", "work"), ("p0", "personal"), ("p1", "personal")] {
            state.instances.insert(key.into(), with_claim(key, &trimmed(0), Some(profile)));
        }
        state
    }

    #[test]
    fn ls_lists_each_secret_and_keeps_the_legacy_fields() {
        let data = profiles_fixture("ls-secrets");
        Store::in_data(&data).put("s@oss", &Record::token(Secret::new(STATIC.into()))).unwrap();
        let now = 1_900_000_000 - 3 * 86_400;
        let list = list_at(&data, &profiles_state(), Some("s"), &mut access_fixture, now).unwrap();
        let json = serde_json::to_value(&ls_json_at(&data, &profiles_state(), Some("s"), &mut access_fixture, now).unwrap()[0]).unwrap();
        let wire = serde_json::to_value(&list[0]).unwrap();
        for legacy in ["token", "broken", "expires", "instances", "answers"] {
            assert_eq!(wire.get(legacy), None, "the daemon's view keeps no legacy field: {legacy}");
        }
        assert_eq!(wire["secrets"], json["secrets"]);
        let ids = |v: &serde_json::Value, field: &str, key: &str| -> Vec<String> {
            v[field].as_array().unwrap().iter().map(|x| x[key].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(json["token"], serde_json::json!({"type": "static"}), "the legacy fields describe the shared secret");
        assert_eq!((json["broken"].clone(), json.get("expires")), (serde_json::Value::Null, None));
        assert_eq!(ids(&json, "instances", "instance"), ["p0", "p1", "w0"], "every use of the credential");
        assert_eq!(ids(&json, "answers", "id"), [KEPT, PERSONAL_KEPT], "every kept answer of the credential");

        let secrets = json["secrets"].as_array().unwrap();
        assert_eq!(secrets.iter().map(|s| s["key"].as_str().unwrap()).collect::<Vec<_>>(), ["s", "s@oss", "s@personal"]);
        let shared = &secrets[0];
        assert_eq!(shared["profile"], serde_json::Value::Null);
        assert_eq!(shared["reach"], serde_json::json!({"profiles": null, "except": ["personal"]}));
        assert_eq!((ids(shared, "instances", "instance"), ids(shared, "answers", "id")), (vec!["w0".to_string()], vec![KEPT.to_string()]));
        assert_eq!(secrets[1]["untracked"], true, "a record without its `for` table");
        assert_eq!(secrets[1]["instances"], serde_json::json!([]));
        let personal = &secrets[2];
        assert_eq!((personal["profile"].clone(), personal.get("reach"), personal.get("untracked")), ("personal".into(), None, None));
        assert_eq!(personal["token"]["type"], "oauth");
        assert_eq!(personal["broken"]["reason"], "its refresh was refused");
        assert_eq!(personal["expires"], serde_json::json!({"at": 1_900_000_000u64, "days": 3, "expired": false, "warn": true}));
        assert_eq!(ids(personal, "instances", "instance"), ["p0", "p1"]);
        assert_eq!(ids(personal, "answers", "id"), [PERSONAL_KEPT]);

        let text = render(Style::plain(), &list, now);
        let v0 = &trimmed(0).version()[..12];
        let want = format!(
            "  rules\n    other, profile personal  ({ALWAYS})\n  \
             secret    s: reaches every profile but personal\n    token     static\n    instances\n      w0  {v0}  approved\n    \
             answers\n      w0  other  this instance  {KEPT}  2026-11-23T10:00:00Z\n  \
             secret    s@oss (no `for.oss` table in credentials.toml: never used)\n    token     static\n    instances none here\n  \
             secret    s@personal\n    token     oauth, expired 2027-01-15T08:00:00Z, refreshable until 2030-03-17T17:46:40Z\n    \
             broken    its refresh was refused (since 2026-11-21T10:00:00Z): `devsandbox login s@personal`\n    \
             expires   warning: in 3 days (2030-03-17T17:46:40Z): `devsandbox login s@personal` replaces it\n    \
             instances\n      p0  {v0}  approved\n      p1  {v0}  approved\n    \
             answers\n      p0  other  this instance  {PERSONAL_KEPT}  2026-11-23T10:00:00Z\n"
        );
        assert!(text.ends_with(&want), "{text}");
        assert!(text.starts_with("s: sentry, source file\n  profiles  every profile\n"), "no inline token: {text}");
        assert!(!text.contains(STATIC) && !text.contains("ghu_"), "{text}");

        Store::in_data(&data).remove("s").unwrap();
        let list = list_at(&data, &profiles_state(), Some("s"), &mut access_fixture, now).unwrap();
        let text = render(Style::plain(), &list, now);
        assert!(text.contains("  secret    s: reaches every profile but personal\n    token     none stored: `devsandbox login s --shared`\n"), "{text}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_shared_secret_reaches_its_profiles_but_those_holding_their_own() {
        let mut e = Entry::new("sentry", Some(vec!["work".into(), "personal".into()]));
        e.for_.insert("personal".into(), home::ProfileSecret::default());
        e.for_.insert("oss".into(), home::ProfileSecret::default());
        let r = reach(&e);
        assert_eq!(r, Reach { profiles: Some(vec!["work".into()]), except: vec!["personal".into()] });
        assert_eq!(reach_text(&r), "work; personal holds its own");
        assert_eq!(reach_text(&reach(&Entry::new("sentry", None))), "every profile");
        e.profiles = Some(vec!["personal".into()]);
        assert_eq!(reach_text(&reach(&e)), "none; personal holds its own");
        e.profiles = Some(vec!["work".into(), "personal".into(), "oss".into()]);
        assert_eq!(reach_text(&reach(&e)), "work; personal, oss hold their own");
    }

    #[test]
    fn revokes_one_profile_secret_and_names_where_its_instances_fall_back() {
        let data = profiles_fixture("revoke-secret");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        let revoke = |arg: &str, all: bool, yes, term: &mut Script| revoke_at(&data, &state, &data, arg, None, all, yes, term, &mut access_fixture);

        let err = revoke("s@personal", false, false, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert!(err.contains("pass --yes to revoke"), "{err}");
        let mut term = Script::new(true, &["Keep"], None);
        assert!(revoke("s@personal", false, false, &mut term).unwrap_err().to_string().contains("not revoked"));
        assert!(term.shown.starts_with("secret `s@personal` of credential `s`: its record and its `for.personal` table in credentials.toml go\n"), "{}", term.shown);
        assert!(term.shown.contains("instances that lose it: p0 (falls back to `s`), p1 (falls back to `s`)\n"), "{}", term.shown);
        assert!(term.shown.ends_with("Revoke `s@personal`?"), "{}", term.shown);

        home::update(&path, |h| {
            h.get_mut("s").unwrap().profiles = Some(vec!["work".into()]);
            Ok(())
        })
        .unwrap();
        let mut term = Script::new(true, &["Keep"], None);
        assert!(revoke("s@personal", false, false, &mut term).is_err());
        assert!(term.shown.contains("instances that lose it: p0 (falls back to nothing), p1 (falls back to nothing)\n"), "{}", term.shown);

        let err = revoke("s@nope", false, true, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert_eq!(err, "credential `s` holds no secret for profile `nope` (its secrets: `s`, `s@personal`)");
        let err = revoke("s@personal", true, true, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert_eq!(err, "`s@personal` names profile `personal`'s secret, --shared the shared one: pass one");
        for (arg, all) in [("s@personal", false), ("s", true)] {
            let err = revoke_at(&data, &state, &data, arg, Some("abc"), all, true, &mut Script::new(false, &[], None), &mut access_fixture)
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("`--version` names a claim version of credential `s`, which all its secrets share"), "{err}");
        }

        home::update(&path, |h| {
            let by_hand = Rule { scope: "issues.read".into(), repo: None, sandbox: None, profile: Some("personal".into()), id: None };
            h.get_mut("s").unwrap().rules.push(by_hand);
            Ok(())
        })
        .unwrap();
        let mut term = Script::new(true, &["Revoke"], None);
        let done = revoke("s@personal", false, false, &mut term).unwrap();
        assert_eq!(done, "revoked `s@personal`: its OAuth token stays valid at the provider until it expires (revoke the app's access there)");
        assert!(
            term.shown.contains(&format!(
                "what was approved for it goes too: the rule of request {ALWAYS} (other, profile personal), \
                 the this-instance answer of request {PERSONAL_KEPT} (other for instance `p0`)\n"
            )),
            "{}",
            term.shown
        );
        assert_eq!(store.get("s@personal").unwrap(), None);
        let e = &home::load(&path).unwrap()["s"];
        assert!(e.for_.is_empty());
        assert_eq!(e.approved.len(), 1, "approvals are the credential's");
        assert_eq!(e.rules.iter().map(|r| r.scope.as_str()).collect::<Vec<_>>(), ["issues.read"], "a hand-written rule stays");
        let left = answers::load(&answers::path(&data)).unwrap();
        assert_eq!(left.answers.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [KEPT], "the shared secret's answer stays");
        assert!(store.get("s").unwrap().is_some(), "the shared secret untouched");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revokes_the_shared_secret_and_keeps_the_rest() {
        let data = profiles_fixture("revoke-shared");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        home::set_expires_at(&path, &SecretKey::shared("s"), 1_900_000_000).unwrap();
        home::mark_broken(&path, &SecretKey::shared("s"), Broken { at: "2026-11-21T10:00:00Z".into(), reason: "x".into() }).unwrap();
        let revoke = |yes, term: &mut Script| revoke_at(&data, &state, &data, "s", None, true, yes, term, &mut access_fixture);

        let mut term = Script::new(true, &["Revoke"], None);
        let done = revoke(false, &mut term).unwrap();
        assert_eq!(done, "revoked `s`'s shared secret");
        assert!(
            term.shown.starts_with(
                "`s`'s shared secret goes, with its expiry and broken marks; its entry, approvals and rules stay, \
                 and its profile secrets (`s@personal`)\ninstances that lose it, still taking `s` with no token: w0\n"
            ),
            "{}",
            term.shown
        );
        assert_eq!(store.get("s").unwrap(), None);
        assert!(store.get("s@personal").unwrap().is_some());
        let e = &home::load(&path).unwrap()["s"];
        assert_eq!((e.expires_at.clone(), e.broken.clone()), (None, None));
        assert_eq!((e.for_.len(), e.approved.len(), e.rules.len()), (1, 1, 1));

        let err = revoke(true, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert_eq!(err, "credential `s` holds no shared secret (its secrets: `s@personal`)");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revoking_a_credential_of_several_secrets_picks_what_goes() {
        let data = profiles_fixture("revoke-pick");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        let revoke = |yes, term: &mut Script| revoke_at(&data, &state, &data, "s", None, false, yes, term, &mut access_fixture);

        let err = revoke(false, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert_eq!(
            err,
            "credential `s` holds several secrets and there is no terminal to pick on: `devsandbox access revoke s --shared`, \
             `devsandbox access revoke s@personal` drops one; pass --yes to revoke the whole credential"
        );
        for answer in ["Cancel", crate::commands::login::tests::ESC] {
            let mut term = Script::new(true, &[answer], None);
            assert!(revoke(false, &mut term).unwrap_err().to_string().contains("not revoked"));
            let (choices, default) = &term.asked[0];
            let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
            assert_eq!((labels, *default), (vec!["Cancel", "Whole credential", "s", "s@personal"], 0));
            let want = format!(
                "credential `s` (`sentry`) holds several secrets:\nsecret `s`: instances w0\n\
                 secret `s@personal`: instances p0 (falls back to `s`), p1 (falls back to `s`); dropping it drops \
                 the rule of request {ALWAYS} (other, profile personal), the this-instance answer of request {PERSONAL_KEPT} \
                 (other for instance `p0`)\nthe whole credential drops every secret, its approvals and rules, and its \
                 entry in credentials.toml; one secret drops only that secret\n"
            );
            assert!(term.shown.starts_with(&want), "{}", term.shown);
        }
        assert_eq!(store.profiles_of("s").unwrap(), ["personal"]);

        let done = revoke(false, &mut Script::new(true, &["s@personal"], None)).unwrap();
        assert!(done.starts_with("revoked `s@personal`"), "{done}");
        assert!(home::load(&path).unwrap()["s"].for_.is_empty());
        let mut term = Script::new(true, &["Keep"], None);
        assert!(revoke(false, &mut term).is_err());
        assert!(term.shown.ends_with("Revoke `s`?"), "one secret left: the plain question: {}", term.shown);
        let _ = std::fs::remove_dir_all(&data);

        let data = profiles_fixture("revoke-pick-whole");
        let store = Store::in_data(&data);
        let done = revoke_at(&data, &state, &data, "s", None, false, false, &mut Script::new(true, &["Whole credential"], None), &mut access_fixture).unwrap();
        assert_eq!(done, "revoked `s`: its OAuth token stays valid at the provider until it expires (revoke the app's access there)");
        assert!(!home::load(&home::path(&data)).unwrap().contains_key("s"));
        assert_eq!((store.get("s").unwrap(), store.get("s@personal").unwrap()), (None, None));
        let _ = std::fs::remove_dir_all(&data);

        let data = profiles_fixture("revoke-yes-whole");
        let store = Store::in_data(&data);
        store.put("s", &oauth_record()).unwrap();
        let done = revoke_at(&data, &state, &data, "s", None, false, true, &mut Script::new(false, &[], None), &mut access_fixture).unwrap();
        assert_eq!(
            done,
            "revoked `s`: the OAuth tokens of `s`, `s@personal` stay valid at the provider until they expire (revoke the app's access there)"
        );
        assert!(!home::load(&home::path(&data)).unwrap().contains_key("s"));
        assert!(store.profiles_of("s").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_profiles_secret_is_the_shared_one_when_no_other_profile_uses_it() {
        let data = profiles_fixture("revoke-alias");
        let (store, path) = (Store::in_data(&data), home::path(&data));
        let mut oss = profiles_state();
        oss.instances.insert("o0".into(), with_claim("o0", &trimmed(0), Some("oss")));
        let mut bare = profiles_state();
        bare.instances.insert("b0".into(), with_claim("b0", &trimmed(0), None));
        let mut picked = profiles_state();
        picked.last_profile.insert("proj".into(), BTreeMap::from([("api".to_string(), "oss".to_string())]));
        for state in [&oss, &bare, &picked] {
            let err = revoke_at(&data, state, &data, "s@work", None, false, true, &mut Script::new(false, &[], None), &mut access_fixture)
                .unwrap_err()
                .to_string();
            assert_eq!(err, "credential `s` holds no secret for profile `work` (its secrets: `s`, `s@personal`)", "another user of `s`");
        }
        let config = data.join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join(crate::config::CONFIG_FILE), "[profiles.work]\n[profiles.oss]\n").unwrap();
        let err = revoke_at(&data, &profiles_state(), &config, "s@work", None, false, true, &mut Script::new(false, &[], None), &mut access_fixture)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "credential `s` holds no secret for profile `work` (its secrets: `s`, `s@personal`)", "`oss` is declared, as at login");

        let mut term = Script::new(false, &[], None);
        let done = revoke_at(&data, &profiles_state(), &data, "s@work", None, false, true, &mut term, &mut access_fixture).unwrap();
        assert_eq!(done, "revoked `s`'s shared secret", "`personal` holds its own: only `work` uses `s`");
        assert!(term.shown.starts_with("`s@work` is `s`'s shared secret: no other profile here uses it\n`s`'s shared secret goes"), "{}", term.shown);
        assert_eq!(store.get("s").unwrap(), None);
        assert!(store.get("s@personal").unwrap().is_some());
        assert_eq!(home::load(&path).unwrap()["s"].for_.len(), 1);

        let err = revoke_at(&data, &profiles_state(), &data, "s@work", None, false, true, &mut Script::new(false, &[], None), &mut access_fixture)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "credential `s` holds no secret for profile `work` (its secrets: `s@personal`)", "nothing shared left");

        home::update(&path, |h| Ok(h.insert("g".into(), Entry::new("sentry", Some(vec!["work".into()]))))).unwrap();
        store.put("g", &Record::token(Secret::new(STATIC.into()))).unwrap();
        let done = revoke_at(&data, &profiles_state(), &data, "g@work", None, false, true, &mut Script::new(false, &[], None), &mut access_fixture);
        assert_eq!(done.unwrap(), "revoked `g`'s shared secret", "what `login g@work` made on a fresh host");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_secret_held_on_one_side_only_is_revoked() {
        let data = profiles_fixture("revoke-half");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        let revoke = |arg: &str| revoke_at(&data, &state, &data, arg, None, false, true, &mut Script::new(false, &[], None), &mut access_fixture);
        store.put("s@oss", &Record::token(Secret::new(STATIC.into()))).unwrap();
        assert_eq!(revoke("s@oss").unwrap(), "revoked `s@oss`");
        assert_eq!(store.get("s@oss").unwrap(), None, "a record with no `for` table");
        home::update(&path, |h| {
            h.get_mut("s").unwrap().for_.insert("oss".into(), home::ProfileSecret::default());
            Ok(())
        })
        .unwrap();
        assert_eq!(revoke("s@oss").unwrap(), "revoked `s@oss`");
        let e = &home::load(&path).unwrap()["s"];
        assert_eq!(e.for_.keys().map(String::as_str).collect::<Vec<_>>(), ["personal"], "a `for` table with no record");
        assert!(store.get("s").unwrap().is_some() && store.get("s@personal").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn picking_the_shared_secret_drops_it_as_shared_does() {
        let data = profiles_fixture("revoke-pick-shared");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        home::set_expires_at(&path, &SecretKey::shared("s"), 1_900_000_000).unwrap();
        let done = revoke_at(&data, &state, &data, "s", None, false, false, &mut Script::new(true, &["s"], None), &mut access_fixture).unwrap();
        assert_eq!(done, "revoked `s`'s shared secret");
        assert_eq!(store.get("s").unwrap(), None);
        let e = &home::load(&path).unwrap()["s"];
        assert_eq!((e.expires_at.clone(), e.for_.len(), e.approved.len(), e.rules.len()), (None, 1, 1, 1));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn yes_on_a_terminal_revokes_the_whole_credential_without_a_pick() {
        let data = profiles_fixture("revoke-yes-tty");
        let mut term = Script::new(true, &[], None);
        let done = revoke_at(&data, &profiles_state(), &data, "s", None, false, true, &mut term, &mut access_fixture).unwrap();
        assert!(done.starts_with("revoked `s`:"), "{done}");
        assert!(term.asked.is_empty(), "nothing asked");
        assert!(!home::load(&home::path(&data)).unwrap().contains_key("s"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_whole_view_lists_an_empty_shared_secret_its_instances_take() {
        let data = profiles_fixture("revoke-empty-shared");
        let (state, store, path) = (profiles_state(), Store::in_data(&data), home::path(&data));
        store.remove("s").unwrap();
        home::update(&path, |h| {
            h.get_mut("s").unwrap().for_.insert("oss".into(), home::ProfileSecret::default());
            Ok(())
        })
        .unwrap();
        let mut term = Script::new(true, &["Cancel"], None);
        assert!(revoke_at(&data, &state, &data, "s", None, false, false, &mut term, &mut access_fixture).is_err());
        assert!(term.shown.contains("\nsecret `s` (holds no secret): instances w0\nsecret `s@oss`: no instance here takes it\n"), "{}", term.shown);
        assert!(
            term.shown.contains("instances p0 (falls back to `s`, which holds no secret), p1 (falls back to `s`, which holds no secret)"),
            "{}",
            term.shown
        );
        let labels: Vec<&str> = term.asked[0].0.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["Cancel", "Whole credential", "s@oss", "s@personal"], "only held secrets to pick");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn revoke_routes_a_request_id_or_a_credential() {
        assert!(!revoke_route("gh", Some("3f2a"), true).unwrap());
        assert!(revoke_route(RID, None, false).unwrap());
        let err = revoke_route(RID, Some("3f2a"), false).unwrap_err().to_string();
        assert_eq!(err, "`--version` names a claim version of a credential, not of a request");
        let err = revoke_route(RID, None, true).unwrap_err().to_string();
        assert_eq!(err, "`--shared` names a credential's shared secret, not a request");
    }

    #[test]
    fn approving_a_profile_secret_names_the_credential() {
        let data = profiles_fixture("approve-secret");
        let err = approve_at(&data, "s@personal", None, true, &mut Script::new(false, &[], None)).unwrap_err().to_string();
        assert_eq!(err, "claim versions are approved for the whole credential, shared by its secrets: `devsandbox access approve s`");
        let _ = std::fs::remove_dir_all(&data);
    }

    const RID: &str = "R-7Q2M9XK4TB0D";

    fn request(repo: Option<&str>, waiting: usize) -> AccessRequest {
        AccessRequest {
            id: RID.into(),
            instance: "web-1".into(),
            instance_id: "i1".into(),
            sandbox: "web".into(),
            credential: "gh".into(),
            kind: "github".into(),
            scope: "pr.write".into(),
            repo: repo.map(Into::into),
            method: "POST".into(),
            route: "/repos/o/r/pulls".into(),
            presence: None,
            login: None,
            opened_at: 1_000,
            held: waiting > 0,
            waiting,
        }
    }

    #[test]
    fn approve_routes_a_request_id_or_a_credential() {
        assert_eq!(approve_route("gh", None, None, None).unwrap(), None);
        assert_eq!(approve_route("gh", Some("3f2a"), None, None).unwrap(), None);
        let err = approve_route("gh", None, Some("once"), None).unwrap_err().to_string();
        assert_eq!(err, "`--for` answers a permission request (`R-…`), not a credential's claim version");

        assert_eq!(approve_route(RID, None, None, None).unwrap(), Some(Answer::Once));
        for (flag, answer) in [("once", Answer::Once), ("instance", Answer::Instance), ("always", Answer::Always)] {
            assert_eq!(approve_route(RID, None, Some(flag), None).unwrap(), Some(answer));
        }
        for bad in ["deny", "forever"] {
            assert!(approve_route(RID, None, Some(bad), None).unwrap_err().to_string().contains("once, instance or always"));
        }
        let err = approve_route(RID, Some("3f2a"), None, None).unwrap_err().to_string();
        assert_eq!(err, "`--version` names a claim version of a credential, not of a request");
        assert_eq!(approve_route(&RID.to_lowercase(), None, None, None).unwrap(), None);

        assert_eq!(approve_route(RID, None, None, Some("claude-work")).unwrap(), Some(Answer::Once));
        assert_eq!(approve_route(RID, None, Some("once"), Some("claude-work")).unwrap(), Some(Answer::Once));
        let err = approve_route(RID, None, Some("instance"), Some("claude-work")).unwrap_err().to_string();
        assert_eq!(err, "`--name` goes with a login request's `--for once`");
        assert!(approve_route(RID, None, None, Some("Claude")).unwrap_err().to_string().contains("credential name `Claude`"));
        let err = approve_route("gh", None, None, Some("claude-work")).unwrap_err().to_string();
        assert_eq!(err, "`--name` names the credential a login request (`R-…`) creates, not a claim version");

        deny_route(RID).unwrap();
        let err = deny_route("gh").unwrap_err().to_string();
        assert!(err.starts_with("`gh` isn't a request id") && err.contains("`devsandbox access revoke gh --version <v>`"), "{err}");
    }

    #[test]
    fn pending_lists_each_request_and_whether_a_call_waits() {
        assert_eq!(pending_text(Style::plain(), &[], 0, 0), "no pending requests\n");
        let mut late = request(None, 0);
        late.id = "R-0000000000AB".into();
        let text = pending_text(Style::plain(), &[request(Some("o/r"), 2), late], 1_000 + 120, 0);
        let lines: Vec<&str> = text.lines().collect();
        let header: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(header, ["ID", "INSTANCE", "CREDENTIAL", "SCOPE", "REPO", "CALL", "AGE", "HELD"], "{text}");
        for want in [RID, "web-1", "gh", "pr.write", "o/r", "POST /repos/o/r/pulls", "2m", "yes (2 calls)"] {
            assert!(lines[1].contains(want), "{want}: {text}");
        }
        assert!(lines[2].contains(" - ") && lines[2].trim_end().ends_with("no"), "{text}");

        let text = pending_text(Style::plain(), &[tag_request()], 1_000, 0);
        assert!(text.contains("DELETE /repos/o/r/git/refs/tags/v1 (presence: v1)"), "{text}");

        let text = pending_text(Style::plain(), &[login_request(true), login_request(false)], 1_000, 0);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].contains(" login ") && lines[1].contains("login as alice@example.com (Acme) (new)"), "{text}");
        assert!(lines[2].contains("login as alice@example.com (Acme) (replaces a pasted token, expires 2027-06-01T00:00:00Z)"), "{text}");
    }

    fn login_request(new: bool) -> AccessRequest {
        AccessRequest {
            credential: "claude".into(),
            kind: "anthropic".into(),
            scope: "login".into(),
            route: "/v1/oauth/token".into(),
            login: Some(AccessLogin {
                account: Some("alice@example.com (Acme)".into()),
                new,
                profile: None,
                note: Some("consumer plan".into()),
                replaces: (!new).then(|| "a pasted token, expires 2027-06-01T00:00:00Z".into()),
            }),
            ..request(None, 1)
        }
    }

    #[test]
    fn a_login_request_is_confirmed_once_or_denied_and_named_only_when_new() {
        let mut sent = Vec::new();
        let mut shown = Vec::new();
        let new = login_request(true);
        let done = decide_with(RID, Answer::Once, Some("claude-work"), &mut daemon(vec![clone(&new)], answered(clone(&new)), &mut sent), &mut |l| {
            shown.push(l.to_string())
        })
        .unwrap();
        assert_eq!(
            shown,
            [
                "request R-7Q2M9XK4TB0D: `web-1` (sandbox web) logs in credential `claude` (anthropic, new) as alice@example.com (Acme)",
                "note: consumer plan",
            ]
        );
        assert_eq!(sent, [json!({"request": RID, "answer": "once", "name": "claude-work"})]);
        assert_eq!(done, "confirmed login R-7Q2M9XK4TB0D: `web-1` creates credential `claude-work` as alice@example.com (Acme)");

        let replace = login_request(false);
        let mut sent = Vec::new();
        for (answer, name, says) in [
            (Answer::Instance, None, "approve it once (no `--for`) or deny it"),
            (Answer::Always, None, "approve it once (no `--for`) or deny it"),
            (Answer::Once, Some("x"), "replaces credential `claude`'s token: `--name` is only for a new credential"),
        ] {
            let err = decide_with(RID, answer, name, &mut daemon(vec![clone(&replace)], answered(clone(&replace)), &mut sent), &mut |_| {})
                .unwrap_err();
            assert!(err.to_string().contains(says), "{err}");
        }
        let err = decide_with(RID, Answer::Once, Some("x"), &mut daemon(vec![request(None, 1)], answered(request(None, 1)), &mut sent), &mut |_| {})
            .unwrap_err();
        assert!(err.to_string().contains("isn't a login request"), "{err}");
        assert!(sent.is_empty(), "never sent");
        let mut shown = Vec::new();
        decide_with(RID, Answer::Once, None, &mut daemon(vec![clone(&replace)], answered(clone(&replace)), &mut sent), &mut |l| {
            shown.push(l.to_string())
        })
        .unwrap();
        assert_eq!(
            shown[0],
            "request R-7Q2M9XK4TB0D: `web-1` (sandbox web) logs in credential `claude` \
             (anthropic, replaces a pasted token, expires 2027-06-01T00:00:00Z) as alice@example.com (Acme)"
        );
        let line = |answer| decided_line(&replace, answer, None);
        assert_eq!(
            line(Answer::Once),
            "confirmed login R-7Q2M9XK4TB0D: `web-1` replaces credential `claude`'s token \
             (a pasted token, expires 2027-06-01T00:00:00Z), as alice@example.com (Acme)"
        );
        assert_eq!(line(Answer::Deny), "denied login R-7Q2M9XK4TB0D: `web-1` as alice@example.com (Acme), nothing stored");
        assert_eq!(line(Answer::DenyOnce), line(Answer::Deny), "a login's deny is never kept either way");
        let mut empty = login_request(false);
        empty.login.as_mut().unwrap().replaces = Some("nothing stored".into());
        assert_eq!(
            decided_line(&empty, Answer::Once, None),
            "confirmed login R-7Q2M9XK4TB0D: `web-1` fills credential `claude`, which held no token, as alice@example.com (Acme)"
        );
        assert!(what(&empty).contains("(anthropic, fills an empty credential) as"), "{}", what(&empty));
        let mut mcp = login_request(true);
        (mcp.credential, mcp.kind) = ("mcp-linear".into(), "mcp:linear".into());
        mcp.login.as_mut().unwrap().account = None;
        assert_eq!(what(&mcp), "`web-1` (sandbox web) logs in credential `mcp-linear` (mcp:linear, new)", "an MCP server names no account");
        assert_eq!(call_text(&mcp), "`mcp:linear` login (new)");
        assert_eq!(decided_line(&mcp, Answer::Once, None), "confirmed login R-7Q2M9XK4TB0D: `web-1` creates credential `mcp-linear` from its `mcp:linear` login");
        assert_eq!(decided_line(&mcp, Answer::Deny, None), "denied login R-7Q2M9XK4TB0D: `web-1` from its `mcp:linear` login, nothing stored");
    }

    #[test]
    fn a_login_request_names_the_profile_whose_secret_it_writes() {
        let mut added = login_request(false);
        added.credential = "claude@personal".into();
        let l = added.login.as_mut().unwrap();
        (l.profile, l.replaces) = (Some("personal".into()), None);
        assert_eq!(
            what(&added),
            "`web-1` (sandbox web) logs in credential `claude` (anthropic, adds profile personal's secret, its other secrets stay) as alice@example.com (Acme)"
        );
        assert_eq!(call_text(&added), "login as alice@example.com (Acme) (adds profile personal's secret, its other secrets stay)");
        assert_eq!(
            decided_line(&added, Answer::Once, None),
            "confirmed login R-7Q2M9XK4TB0D: `web-1` adds profile `personal`'s secret to credential `claude` as alice@example.com (Acme)"
        );
        let mut sent = Vec::new();
        let err = decide_with(RID, Answer::Once, Some("x"), &mut daemon(vec![clone(&added)], answered(clone(&added)), &mut sent), &mut |_| {})
            .unwrap_err();
        assert_eq!(err.to_string(), "request R-7Q2M9XK4TB0D adds profile `personal`'s secret to credential `claude`: `--name` is only for a new credential");
        assert!(sent.is_empty(), "never sent");

        let mut replace = added.clone();
        replace.login.as_mut().unwrap().replaces = Some("a login, renewable".into());
        assert_eq!(
            what(&replace),
            "`web-1` (sandbox web) logs in credential `claude` (anthropic, profile personal's secret, replaces a login, renewable) as alice@example.com (Acme)"
        );
        assert!(decided_line(&replace, Answer::Once, None).contains("replaces credential `claude@personal`'s token (a login, renewable)"));
    }

    fn tag_request() -> AccessRequest {
        AccessRequest {
            scope: "git.push".into(),
            repo: Some("o/r".into()),
            method: "DELETE".into(),
            route: "/repos/o/r/git/refs/tags/v1".into(),
            presence: Some("v1".into()),
            ..request(Some("o/r"), 1)
        }
    }

    #[test]
    fn a_presence_request_is_never_answered_always() {
        let mut sent = Vec::new();
        let mut shown = Vec::new();
        let err = decide_with(RID, Answer::Always, None, &mut daemon(vec![tag_request()], answered(tag_request()), &mut sent), &mut |l| {
            shown.push(l.to_string())
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "request R-7Q2M9XK4TB0D is a presence request: answer it `--for once` or `--for instance`, never always");
        assert!(sent.is_empty(), "never sent");
        assert_eq!(
            shown,
            ["request R-7Q2M9XK4TB0D: `web-1` (sandbox web) asks `gh` git.push on o/r for DELETE /repos/o/r/git/refs/tags/v1 (presence: v1)"]
        );
        let done = decide_with(RID, Answer::Instance, None, &mut daemon(vec![tag_request()], answered(tag_request()), &mut sent), &mut |_| {})
            .unwrap();
        assert!(done.starts_with("approved R-7Q2M9XK4TB0D for this instance: `web-1` `gh` git.push on o/r for v1, until its `rm`"), "{done}");
    }

    fn daemon<'a>(listed: Vec<AccessRequest>, decided: Response, sent: &'a mut Vec<Value>) -> impl FnMut(&str, Value) -> Result<Response> + 'a {
        let mut decided = Some(decided);
        move |method, params| match method {
            "access.pending" => Ok(Response::ok(None, serde_json::to_value(Pending { requests: listed.iter().map(clone).collect() }).unwrap())),
            "access.decide" => {
                sent.push(params);
                Ok(decided.take().expect("decided once"))
            }
            m => panic!("unexpected {m}"),
        }
    }

    fn clone(r: &AccessRequest) -> AccessRequest {
        serde_json::from_value(serde_json::to_value(r).unwrap()).unwrap()
    }

    fn answered(r: AccessRequest) -> Response {
        Response::ok(None, json!({ "request": r }))
    }

    #[test]
    fn decide_shows_the_request_then_answers_it() {
        let mut sent = Vec::new();
        let mut shown = Vec::new();
        let done = decide_with(
            RID,
            Answer::Instance,
            None,
            &mut daemon(vec![request(Some("o/r"), 1)], answered(request(Some("o/r"), 1)), &mut sent),
            &mut |l| shown.push(l.to_string()),
        )
        .unwrap();
        assert_eq!(shown, ["request R-7Q2M9XK4TB0D: `web-1` (sandbox web) asks `gh` pr.write on o/r for POST /repos/o/r/pulls"]);
        assert_eq!(sent, [json!({"request": RID, "answer": "instance"})]);
        assert_eq!(
            done,
            "approved R-7Q2M9XK4TB0D for this instance: `web-1` `gh` pr.write on o/r, until its `rm` \
             (`devsandbox access revoke R-7Q2M9XK4TB0D` drops it)"
        );

        let line = |answer, r: AccessRequest| decided_line(&r, answer, None);
        assert_eq!(line(Answer::Once, request(None, 1)), "approved R-7Q2M9XK4TB0D once: `web-1` `gh` pr.write");
        assert!(line(Answer::Once, request(None, 0)).ends_with("(no call waits on it: the instance's next matching call within 5 minutes takes it)"));
        assert_eq!(
            line(Answer::Always, request(Some("o/r"), 1)),
            "approved R-7Q2M9XK4TB0D always: a rule on `gh` lets sandbox web's pr.write on o/r through \
             (`devsandbox access revoke R-7Q2M9XK4TB0D` drops it)"
        );
        let profile_secret = AccessRequest { credential: "gh@personal".into(), ..request(Some("o/r"), 1) };
        assert!(line(Answer::Always, profile_secret).contains("a rule on `gh` lets"), "the rule lands on the credential");
        assert_eq!(
            line(Answer::Deny, request(Some("o/r"), 1)),
            "denied R-7Q2M9XK4TB0D: `web-1` `gh` pr.write on o/r, kept until `devsandbox access revoke R-7Q2M9XK4TB0D`"
        );
        assert_eq!(line(Answer::DenyOnce, request(Some("o/r"), 1)), "denied R-7Q2M9XK4TB0D once: `web-1` `gh` pr.write on o/r, nothing kept");
    }

    #[test]
    fn a_request_no_longer_pending_is_named_so() {
        let gone = "no pending request `R-7Q2M9XK4TB0D` (answered already, or expired)";
        let (mut sent, mut shown) = (Vec::new(), 0);
        let err = decide_with(RID, Answer::Once, None, &mut daemon(vec![], answered(request(None, 1)), &mut sent), &mut |_| shown += 1)
            .unwrap_err();
        assert_eq!(err.to_string(), gone);
        assert!(sent.is_empty() && shown == 0, "nothing decided or shown");

        let raced = Response::err(None, "not-found", "no pending request `R-7Q2M9XK4TB0D`");
        let err = decide_with(RID, Answer::Deny, None, &mut daemon(vec![request(None, 1)], raced, &mut sent), &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), gone);

        let failed = Response::err(None, "internal", "cannot write access.json");
        let err = decide_with(RID, Answer::Deny, None, &mut daemon(vec![request(None, 1)], failed, &mut sent), &mut |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "cannot write access.json");
    }
}
