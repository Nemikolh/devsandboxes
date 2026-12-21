//! `devsandbox access ls|approve|revoke|pending|deny` (docs/reference/credentials-cli.md):
//! this home's credentials as `credentials.toml`, the store and `state.toml`
//! hold them; approving a pending claim version after its diff against the
//! latest approved one (docs/architecture/credentials/claims.md, *Versions*);
//! dropping a credential or one of its versions, or the rule or kept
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

use super::login::{Stdio, Term, approve_or_refuse, approved, data_dir};
use crate::ask::{self, Choice, Node};
use super::Envelope;
use super::run::remotes;
use crate::broker::asks::{self, Answer};
use crate::config::{Access, Config};
use crate::credentials::answers::{self, Answers, Kind, Remembered};
use crate::credentials::fence;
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

fn config_access(inst: &Instance) -> Result<BTreeMap<String, Access>> {
    let Some(dir) = &inst.config_dir else {
        bail!("the instance was recorded without its config root");
    };
    let resolved = Config::load(dir)?.resolve_sandbox(&inst.sandbox)?;
    Ok(resolved.properties.access.unwrap_or_default())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn ls(credential: Option<&str>, json: bool) -> Result<()> {
    let state = State::load()?;
    let list = list_at(&data_dir()?, &state, credential, &mut config_access, now())?;
    let fences = if credential.is_none() { fences(&state) } else { Vec::new() };
    if json {
        let data = Listing { credentials: list, fences };
        println!("{}", serde_json::to_string_pretty(&Envelope::new(&data)).context("serialize access ls")?);
    } else {
        let style = Style::stdout();
        print!("{}", render(style, &list, now()));
        print!("{}", render_fences(style, &fences));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct Listing {
    credentials: Vec<Credential>,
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

#[derive(Debug, Serialize)]
struct Credential {
    name: String,
    kind: String,
    source: String,
    token: Token,
    profiles: Option<Vec<String>>,
    max: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    approvers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    delegate: Vec<String>,
    #[serde(rename = "as", skip_serializing_if = "Vec::is_empty")]
    as_: Vec<String>,
    broad: bool,
    orgs: Vec<String>,
    org_fence: bool,
    approved: Vec<VersionRow>,
    pending: Vec<VersionRow>,
    broken: Option<Broken>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<Expires>,
    instances: Vec<Use>,
    rules: Vec<Rule>,
    answers: Vec<Remembered>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Expires {
    at: u64,
    days: u64,
    expired: bool,
    warn: bool,
}

#[derive(Debug, Serialize)]
struct VersionRow {
    version: String,
    latest: bool,
    unused: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Token {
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

#[derive(Debug, Clone, PartialEq, Serialize)]
struct Use {
    instance: String,
    version: String,
    approved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown: Option<String>,
}

fn short(version: &str) -> &str {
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
            let entries: Vec<(&str, &Entry, Option<String>)> = match found {
                Ok(None) => Vec::new(),
                Ok(Some(r)) => vec![(r.name, r.entry, None)],
                Err(why) => home
                    .iter()
                    .filter(|(_, e)| e.kind == kind)
                    .map(|(n, e)| (n.as_str(), e, Some(why.clone())))
                    .collect(),
            };
            for (name, entry, unknown) in entries {
                out.entry(name.to_string()).or_default().push(Use {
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

fn credential(
    name: &str,
    entry: &Entry,
    record: Result<Option<Record>>,
    uses: Vec<Use>,
    kept: &Answers,
    now: u64,
) -> Credential {
    let expires = tokens::ends_at(record.as_ref().ok().and_then(Option::as_ref), entry.expires()).map(|at| {
        let l = tokens::left(at, now);
        Expires { at, days: l.days, expired: l.expired, warn: l.warn }
    });
    let pinned = |v: &Version| uses.iter().any(|u| u.version == v.version);
    let latest = entry.latest_approved().map(|v| v.version.as_str());
    let row = |v: &Version| {
        let latest = latest == Some(v.version.as_str());
        VersionRow { version: v.version.clone(), latest, unused: !latest && !pinned(v) }
    };
    Credential {
        name: name.to_string(),
        kind: entry.kind.clone(),
        source: entry.source.into(),
        token: token(&record),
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
        broken: entry.broken.clone(),
        expires,
        instances: uses,
        rules: entry.rules.clone(),
        answers: kept.answers.iter().filter(|a| a.credential == name).cloned().collect(),
    }
}

fn list_at(
    data: &Path,
    state: &State,
    only: Option<&str>,
    access_of: &mut AccessOf,
    now: u64,
) -> Result<Vec<Credential>> {
    let path = home::path(data);
    let home = home::load(&path)?;
    if let Some(name) = only.filter(|n| !home.contains_key(*n)) {
        bail!("no credential `{name}` in {}", path.display());
    }
    let mut uses = uses(&home, state, access_of);
    let store = Store::in_data(data);
    let kept = answers::load(&answers::path(data))?;
    Ok(home
        .iter()
        .filter(|(n, _)| only.is_none_or(|o| o == n.as_str()))
        .map(|(n, e)| credential(n, e, store.get(n), uses.remove(n).unwrap_or_default(), &kept, now))
        .collect())
}

fn render_token(token: &Token, name: &str, now: u64) -> String {
    let at = |what: &str, past: &str, t: u64| {
        let verb = if t <= now { past } else { what };
        format!("{verb} {}", crate::inbox::rfc3339(t))
    };
    match token {
        Token::Static => "static".into(),
        Token::Missing => format!("none stored: `devsandbox login {name}`"),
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

fn render(style: Style, list: &[Credential], now: u64) -> String {
    if list.is_empty() {
        return style.code("no credentials on this host: `devsandbox login <credential>` adds one\n");
    }
    let mut blocks = Vec::new();
    for c in list {
        let mut out = format!("{}: {}, source {}\n", style.paint(Role::Name, &c.name), c.kind, c.source);
        let line = |out: &mut String, label: &str, role: Role, value: &str| {
            out.push_str(&format!("  {}{}\n", style.dim(&format!("{label:<10}")), if role == Role::Plain { style.code(value) } else { style.paint(role, value) }));
        };
        let all = |l: &Option<Vec<String>>, every: &str| l.as_ref().map_or(every.to_string(), |l| l.join(", "));
        let token_role = match c.token {
            Token::Missing => Role::Warn,
            Token::Unreadable { .. } => Role::Danger,
            _ => Role::Plain,
        };
        line(&mut out, "token", token_role, &render_token(&c.token, &c.name, now));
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
        if let Some(b) = &c.broken {
            line(&mut out, "broken", Role::Danger, &format!("{} (since {}): `devsandbox login {}`", b.reason, b.at, c.name));
        }
        if let Some(e) = &c.expires {
            let left = tokens::Left { days: e.days, expired: e.expired, warn: e.warn };
            let mut text = format!("{} ({})", tokens::in_days(left), crate::inbox::rfc3339(e.at));
            if e.warn || e.expired {
                text = format!("warning: {text}: `devsandbox login {}` replaces it", c.name);
            }
            let role = if e.expired { Role::Danger } else if e.warn { Role::Warn } else { Role::Plain };
            line(&mut out, "expires", role, &text);
        }
        if c.instances.is_empty() {
            line(&mut out, "instances", Role::Plain, "none here");
        } else {
            out.push_str(&format!("  {}\n", style.dim("instances")));
            let width = c.instances.iter().map(|u| u.instance.len()).max().unwrap_or(0);
            for u in &c.instances {
                let approved = match u.approved {
                    true => style.ok("approved"),
                    false => style.warn("not approved"),
                };
                let name = style.paint(Role::Name, &format!("{:<width$}", u.instance));
                out.push_str(&format!("    {name}  {}  {approved}", style.dim(short(&u.version))));
                if let Some(why) = &u.unknown {
                    out.push_str(&format!("  (may take another credential: {why})"));
                }
                out.push('\n');
            }
        }
        if !c.rules.is_empty() {
            out.push_str(&format!("  {}\n", style.dim("rules")));
            for r in &c.rules {
                out.push_str(&format!("    {}  {}\n", rule_fields(r), style.dim(&format!("({})", r.id.as_deref().unwrap_or("by hand")))));
            }
        }
        if !c.answers.is_empty() {
            out.push_str(&format!("  {}\n", style.dim("answers")));
            let width = c.answers.iter().map(|a| a.instance.len()).max().unwrap_or(0);
            for a in &c.answers {
                let answer = match a.answer {
                    Kind::Instance => style.ok("this instance"),
                    Kind::Deny => style.paint(Role::Danger, "deny"),
                };
                let mut scope = on_repo(&a.scope, a.repo.as_deref());
                if let Some(p) = &a.presence {
                    scope.push_str(&format!(" for {}", crate::open::printable(&p.target)));
                }
                let name = style.paint(Role::Name, &format!("{:<width$}", a.instance));
                out.push_str(&format!("    {name}  {scope}  {answer}  {}  {}\n", a.id, style.dim(&a.at.to_string())));
            }
        }
        blocks.push(out);
    }
    blocks.join("\n")
}

fn on_repo(scope: &str, repo: Option<&str>) -> String {
    match repo {
        Some(r) => format!("{scope} on {r}"),
        None => scope.to_string(),
    }
}

fn rule_fields(r: &Rule) -> String {
    let mut out = on_repo(&r.scope, r.repo.as_deref());
    for (field, value) in [("sandbox", &r.sandbox), ("profile", &r.profile)] {
        if let Some(v) = value {
            out.push_str(&format!(", {field} {v}"));
        }
    }
    out
}

pub fn revoke(credential: &str, version: Option<&str>, yes: bool) -> Result<()> {
    let done = revoke_at(&data_dir()?, &State::load()?, credential, version, yes, &mut Stdio, &mut config_access)?;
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
        None => bail!("no rule or kept answer from request {id} on this host"),
    }
}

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

pub(crate) fn revoke_at(
    data: &Path,
    state: &State,
    name: &str,
    version: Option<&str>,
    yes: bool,
    term: &mut dyn Term,
    access_of: &mut AccessOf,
) -> Result<String> {
    let path = home::path(data);
    let home = home::load(&path)?;
    let entry = home.get(name).with_context(|| format!("no credential `{name}` in {}", path.display()))?;
    let uses = uses(&home, state, access_of).remove(name).unwrap_or_default();
    match version {
        None => revoke_credential(data, name, entry, &uses, yes, term),
        Some(v) => revoke_version(&path, name, entry, &uses, v, yes, term),
    }
}

fn revoke_credential(data: &Path, name: &str, entry: &Entry, uses: &[Use], yes: bool, term: &mut dyn Term) -> Result<String> {
    let store = Store::in_data(data);
    let oauth = matches!(store.get(name), Ok(Some(Record::OAuth(_))));
    let mut text = format!("credential `{name}` (`{}`): its secret and its entry in credentials.toml go\n", entry.kind);
    let losing: Vec<&Use> = uses.iter().collect();
    if losing.is_empty() {
        text.push_str("no instance here takes it\n");
    } else {
        text.push_str(&format!("instances that lose it: {}\n", instance_list(&losing)));
    }
    term.show(&text);
    confirm_revoke(term, yes, &format!("Revoke `{name}`?"), Choice::new("Revoke").hotkey('r'))?;
    store.remove_credential(name)?;
    home::update(&home::path(data), |h| Ok(h.remove(name).is_some()))?;
    let mut done = format!("revoked `{name}`");
    if oauth {
        done.push_str(": its OAuth token stays valid at the provider until it expires (revoke the app's access there)");
    }
    Ok(done)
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
    let path = home::path(data);
    let (pending, tree) = review_pending(&path, name, version)?;
    show_origin(term, &pending);
    approve_or_refuse(term, yes, tree, &format!("Approve this claim version for `{name}`?"))?;
    let note = approve_pending(&path, name, &pending)?;
    let done = format!("approved claim version {} for `{name}`", pending.short());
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
    term.show(&format!("approved claim version {} for `{name}`\n", pending.short()));
    if let Some(n) = note {
        term.show(&format!("note: {n}\n"));
    }
    Ok(true)
}

fn show_origin(term: &mut dyn Term, pending: &Version) {
    if let Some(origin) = &pending.origin {
        term.show(&format!("claim version {} was {origin}\n", pending.short()));
    }
}

fn review_pending(path: &Path, name: &str, version: Option<&str>) -> Result<(Version, Vec<Node>)> {
    let entry = home::load(path)?
        .remove(name)
        .with_context(|| format!("no credential `{name}` in {}", path.display()))?;
    let pending = pick_pending(name, &entry.pending, version)?.clone();
    let new = pending.view()?;
    let tree = match entry.latest_approved() {
        Some(latest) => {
            let old = latest.view()?;
            review::diff(&old, &new).fold(&old, &new, pending.short(), latest.short())
        }
        None => new.fold(pending.short()),
    };
    Ok((pending, tree))
}

fn approve_pending(path: &Path, name: &str, pending: &Version) -> Result<Option<String>> {
    let no_orgs = home::update(path, |h| {
        let entry = h.get_mut(name).with_context(|| format!("credential `{name}` is gone"))?;
        if !entry.pending.iter().any(|p| p.version == pending.version) {
            bail!("claim version {} of `{name}` is no longer pending", pending.short());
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
            Answer::Deny => format!("denied login {id}: `{}` {whose}, nothing stored", r.instance),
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
            ("named", trimmed(1), Some("work")),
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
        assert_eq!(gh.answers.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [KEPT]);
        let json = serde_json::to_value(gh).unwrap();
        assert_eq!(
            json["rules"],
            serde_json::json!([
                {"scope": "pr.write", "repo": "o/r", "sandbox": "web", "id": ALWAYS},
                {"scope": "issues.read", "profile": "work"},
            ])
        );
        assert_eq!(
            json["answers"][0],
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
        let json = serde_json::to_value(Envelope::new(&list)).unwrap();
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
        let json = serde_json::to_value(&list[0]).unwrap();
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
            (serde_json::to_value(&list[0]).unwrap()["expires"].clone(), text)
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
        let revoke = |name, yes, term: &mut Script| revoke_at(&data, &state, name, None, yes, term, &mut access_fixture);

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
            revoke_at(&data, &state, "sentry-work", Some(v), yes, term, &mut access_fixture)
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
        revoke_at(&data, &State::default(), "sentry-work", Some(&v1), true, &mut term, &mut access_fixture).unwrap();
        assert!(term.shown.contains(&format!("the latest approved version becomes {}\n", &v0[..12])), "{}", term.shown);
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
