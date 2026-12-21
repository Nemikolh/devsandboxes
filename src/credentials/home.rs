//! `credentials.toml`, next to `state.toml`: the home's credentials
//! (docs/reference/credentials-cli.md, *`credentials.toml`*). One table
//! per credential, named as `devsandbox login <credential>` named it
//! (`sentry-work`), holding its kind, where its secret is (`source`), its
//! grant, and the claim versions approved for it and pending approval.
//!
//! An approved version keeps the canonical pinned claim
//! ([`Claim::canonical`]) under its hash ([`Claim::version`]): the broker
//! uses this copy, never the instance's, and `access approve` diffs a
//! pending one against it. Each is re-hashed at load, so a hand edit to a
//! claim without its version fails the file instead of approving content
//! nobody saw. `approved` is in approval order: the last is the latest.
//!
//! Written by `login`, a brokered login's exchange and `access approve`
//! (and `run` recording a pending version, a placed sandbox's wiring with
//! its [`Origin`], capped at [`MAX_WIRED_PENDING`]) under the sibling lock,
//! temp file and rename (`serve::locked_file`). A login's secret and its
//! entry are written together by [`store_login`], the store under this
//! file's lock, every check (the entry, the version to record) before the
//! secret is replaced. Kept out of every container by `key_guard`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::SecretKey;
use super::claim::Claim;
use super::review::View;
use super::store::{Record, Store};

pub type Home = BTreeMap<String, Entry>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: String,
    #[serde(default)]
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegate: Vec<String>,
    #[serde(default, rename = "as", skip_serializing_if = "Vec::is_empty")]
    pub as_: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub broad: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orgs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved: Vec<Version>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<Version>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken: Option<Broken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, rename = "for", skip_serializing_if = "BTreeMap::is_empty")]
    pub for_: BTreeMap<String, ProfileSecret>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSecret {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken: Option<Broken>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl Rule {
    pub fn matches(&self, scope: &str, repo: Option<&str>, sandbox: &str, profile: Option<&str>) -> bool {
        self.scope == scope
            && self.repo.as_deref().is_none_or(|r| repo.is_some_and(|c| r.eq_ignore_ascii_case(c)))
            && self.sandbox.as_deref().is_none_or(|s| s == sandbox)
            && self.profile.as_deref().is_none_or(|p| profile == Some(p))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Broken {
    pub at: String,
    pub reason: String,
}

impl Entry {
    pub fn new(kind: &str, profiles: Option<Vec<String>>) -> Entry {
        Entry {
            kind: kind.to_string(),
            source: Source::File,
            profiles,
            max: None,
            members: Vec::new(),
            approvers: Vec::new(),
            delegate: Vec::new(),
            as_: Vec::new(),
            broad: false,
            orgs: Vec::new(),
            approved: Vec::new(),
            pending: Vec::new(),
            broken: None,
            expires_at: None,
            for_: BTreeMap::new(),
            rules: Vec::new(),
        }
    }

    pub fn rule_for(&self, scope: &str, repo: Option<&str>, sandbox: &str, profile: Option<&str>) -> Option<&Rule> {
        self.rules.iter().find(|r| r.matches(scope, repo, sandbox, profile))
    }

    pub fn expires(&self) -> Option<u64> {
        self.expires_at.as_deref().and_then(crate::broker::lfs::parse_rfc3339)
    }

    pub fn expires_of(&self, profile: Option<&str>) -> Option<u64> {
        let at = match profile {
            None => self.expires_at.as_deref(),
            Some(p) => self.for_.get(p)?.expires_at.as_deref(),
        };
        at.and_then(crate::broker::lfs::parse_rfc3339)
    }

    fn secret_mut(&mut self, profile: Option<&str>) -> Option<(&mut Option<String>, &mut Option<Broken>)> {
        match profile {
            None => Some((&mut self.expires_at, &mut self.broken)),
            Some(p) => self.for_.get_mut(p).map(|s| (&mut s.expires_at, &mut s.broken)),
        }
    }

    pub fn approved_claim(&self, version: &str) -> Option<&str> {
        self.approved.iter().find(|v| v.version == version).map(|v| v.claim.as_str())
    }

    pub fn latest_approved(&self) -> Option<&Version> {
        self.approved.last()
    }

    pub fn approve(&mut self, version: Version) -> bool {
        self.pending.retain(|p| p.version != version.version);
        if self.approved_claim(&version.version).is_some() {
            return false;
        }
        self.approved.push(Version { origin: None, ..version });
        true
    }

    fn check(&self, name: &str) -> Result<()> {
        super::check_name(name)?;
        super::claim::check_kind(&self.kind).context("`kind`")?;
        super::check_name_of(name, &self.kind)?;
        for p in self.profiles.iter().flatten() {
            crate::config::check_profile_name(p).context("`profiles`")?;
        }
        super::tokens::offered(&self.as_).context("`as`")?;
        if let Some(at) = &self.expires_at
            && self.expires().is_none()
        {
            bail!("`expires_at`: `{at}` isn't an RFC 3339 date-time");
        }
        for (p, secret) in &self.for_ {
            crate::config::check_profile_name(p).context("`for`")?;
            if let Some(at) = &secret.expires_at
                && crate::broker::lfs::parse_rfc3339(at).is_none()
            {
                bail!("`for.{p}.expires_at`: `{at}` isn't an RFC 3339 date-time");
            }
        }
        for r in &self.rules {
            if let Some(id) = &r.id
                && !crate::broker::asks::is_request_id(id)
            {
                bail!("`rules`: `{id}` isn't a request id");
            }
            if let Some(p) = &r.profile {
                crate::config::check_profile_name(p).context("`rules`")?;
            }
        }
        for (field, versions) in [("approved", &self.approved), ("pending", &self.pending)] {
            for v in versions {
                v.check(&self.kind).with_context(|| format!("`{field}` version {}", v.short()))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Source {
    #[default]
    File,
}

impl TryFrom<String> for Source {
    type Error = String;

    fn try_from(s: String) -> Result<Source, String> {
        match s.as_str() {
            "file" => Ok(Source::File),
            "keyring" => Err(format!("`source = \"keyring\"`: {} (only \"file\" for now)", crate::NOT_SUPPORTED_YET)),
            s if s.contains("://") => {
                Err(format!("`source = \"{s}\"`: external stores: {} (only \"file\" for now)", crate::NOT_SUPPORTED_YET))
            }
            s => Err(format!("unknown `source` `{s}` (only \"file\")")),
        }
    }
}

impl From<Source> for String {
    fn from(s: Source) -> String {
        match s {
            Source::File => "file".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub version: String,
    pub claim: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub member: String,
    pub placement: String,
    pub instance: String,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "asked by `{}` on `{}` (placement {})", self.instance, self.member, self.placement)
    }
}

pub const MAX_WIRED_PENDING: usize = 4;

#[derive(Debug)]
pub struct TooManyPending(pub String);

impl std::fmt::Display for TooManyPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TooManyPending {}

impl Version {
    pub fn of(claim: &Claim) -> Version {
        Version { version: claim.version(), claim: claim.canonical(), origin: None }
    }

    pub fn from_canonical(claim: &str) -> Version {
        Version { version: hash(claim), claim: claim.to_string(), origin: None }
    }

    pub fn short(&self) -> &str {
        &self.version[..self.version.len().min(12)]
    }

    pub fn view(&self) -> Result<View> {
        View::parse(&self.claim)
    }

    fn check(&self, kind: &str) -> Result<()> {
        if hash(&self.claim) != self.version {
            bail!("its claim doesn't hash to its version");
        }
        let view = self.view()?;
        if view.kind != kind {
            bail!("a `{}` claim, not `{kind}`", view.kind);
        }
        Ok(())
    }
}

fn hash(canonical: &str) -> String {
    hex::encode(&Sha256::digest(canonical.as_bytes())[..])
}

#[cfg(test)]
pub fn record_pending(home: &mut Home, name: &str, claim: &str) -> Result<bool> {
    record_pending_from(home, name, claim, None)
}

pub fn record_pending_from(home: &mut Home, name: &str, claim: &str, origin: Option<&Origin>) -> Result<bool> {
    let entry = home.get_mut(name).with_context(|| format!("no credential `{name}`"))?;
    let version = Version { origin: origin.cloned(), ..Version::from_canonical(claim) };
    version.check(&entry.kind)?;
    if entry.approved_claim(&version.version).is_some() || entry.pending.iter().any(|p| p.version == version.version) {
        return Ok(false);
    }
    if origin.is_some() && entry.pending.iter().filter(|p| p.origin.is_some()).count() >= MAX_WIRED_PENDING {
        return Err(TooManyPending(format!(
            "credential `{name}` already has {MAX_WIRED_PENDING} claim versions pending from placed sandboxes, the most \
             recorded from them: approve or revoke one (`devsandbox access ls {name}`) before another is recorded"
        ))
        .into());
    }
    entry.pending.push(version);
    Ok(true)
}

pub fn record_builtin(home: &mut Home, name: &str, claim: &str) -> Result<bool> {
    let entry = home.get_mut(name).with_context(|| format!("no credential `{name}`"))?;
    let version = shipped_version(&entry.kind, claim)?;
    Ok(entry.approve(version))
}

fn shipped_version(kind: &str, claim: &str) -> Result<Version> {
    let version = Version::from_canonical(claim);
    version.check(kind)?;
    let shipped = super::builtin::by_kind(kind).map(Claim::version);
    if shipped.as_deref() != Some(version.version.as_str()) {
        bail!("version {} isn't the built-in `{kind}` claim this devsandbox ships", version.short());
    }
    Ok(version)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    New,
    Add,
    Replace,
}

#[derive(Debug, Clone, Copy)]
pub enum Approve<'a> {
    Nothing,
    Version(&'a Version),
    Builtin(&'a str),
}

pub struct Login<'a> {
    pub kind: &'a str,
    pub fresh: Entry,
    pub expect: Expect,
    pub expires_at: Option<u64>,
    pub approve: Approve<'a>,
    pub confirmed: Option<Confirmed<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct Confirmed<'a> {
    pub replaces: &'a str,
    pub read_at: u64,
}

pub fn store_login(data: &Path, key: &SecretKey, record: &Record, login: Login<'_>) -> Result<bool> {
    let Login { kind, fresh, expect, expires_at, approve, confirmed } = login;
    let (name, profile) = (key.name.as_str(), key.profile.as_deref());
    super::check_name(name)?;
    if let Some(p) = profile {
        crate::config::check_profile_name(p)?;
    }
    if expect == Expect::Add && profile.is_none() {
        bail!("credential `{name}`: only a profile's secret is added to an existing credential");
    }
    if fresh.kind != kind {
        bail!("a new `{kind}` credential's entry is a `{}` one", fresh.kind);
    }
    let version = match approve {
        Approve::Nothing => None,
        Approve::Version(v) => {
            v.check(kind)?;
            Some(v.clone())
        }
        Approve::Builtin(claim) => Some(shipped_version(kind, claim)?),
    };
    update(&path(data), |h| {
        let held = h.get(name).is_some_and(|e| profile.is_none_or(|p| e.for_.contains_key(p)));
        match (expect, held, h.get(name)) {
            (Expect::Add, _, None) => {
                bail!("credential `{name}` was removed while this login ran: nothing stored, run the login again")
            }
            (Expect::New | Expect::Add, true, _) => bail!(
                "credential `{key}` was made while this login ran, and a new login never overwrites it: nothing stored, \
                 run the login again"
            ),
            (Expect::Replace, false, _) => {
                bail!("credential `{key}` was removed while this login ran: nothing stored, run the login again")
            }
            (_, _, Some(e)) if e.kind != kind => bail!("credential `{name}` is a `{}` credential, not `{kind}`", e.kind),
            _ => {}
        }
        let store = Store::in_data(data);
        let secret = key.to_string();
        match (confirmed, h.get(name)) {
            (Some(c), Some(entry)) => {
                let stored = store.renew(&secret, |old| {
                    let now = super::tokens::replaced(old, entry.expires_of(profile), c.read_at);
                    if now == c.replaces { (Some(record.clone()), None) } else { (None, Some(now)) }
                })?;
                if let Some(now) = stored {
                    bail!(
                        "credential `{key}` changed while the login request was pending (it held {}, now {now}): \
                         nothing stored, log in again",
                        c.replaces
                    );
                }
            }
            _ => store.put(&secret, record)?,
        }
        let entry = h.entry(name.to_string()).or_insert(fresh);
        let expires_at = expires_at.map(crate::inbox::rfc3339);
        match profile {
            None => {
                entry.broken = None;
                entry.expires_at = expires_at;
            }
            Some(p) => {
                entry.for_.insert(p.to_string(), ProfileSecret { expires_at, broken: None });
            }
        }
        Ok(version.is_some_and(|v| entry.approve(v)))
    })
}

#[derive(Debug)]
pub struct Resolved<'a> {
    pub name: &'a str,
    pub key: SecretKey,
    pub entry: &'a Entry,
}

pub fn resolve<'a>(home: &'a Home, kind: &str, named: Option<&str>, profile: Option<&str>) -> Result<Option<Resolved<'a>>> {
    let resolved = |name: &'a String, entry: &'a Entry| {
        let key = match profile.filter(|p| entry.for_.contains_key(*p)) {
            Some(p) => SecretKey::of_profile(name, p),
            None => SecretKey::shared(name),
        };
        Resolved { name: name.as_str(), key, entry }
    };
    let granted = |e: &Entry| match &e.profiles {
        None => true,
        Some(list) => profile.is_some_and(|p| list.iter().any(|l| l == p)),
    };
    let own = |e: &Entry| profile.is_some_and(|p| e.for_.contains_key(p));
    if let Some(name) = named {
        return match home.get_key_value(name) {
            None => Ok(None),
            Some((_, e)) if e.kind != kind => {
                bail!("`access.{}.credential` names `{name}`, a `{}` credential", super::toml_key(kind), e.kind)
            }
            Some((n, e)) if own(e) || granted(e) => Ok(Some(resolved(n, e))),
            Some(_) => Ok(None),
        };
    }
    let of_kind = || home.iter().filter(|(_, e)| e.kind == kind);
    let own: Vec<(&String, &Entry)> = match profile {
        Some(p) => of_kind().filter(|(_, e)| e.for_.contains_key(p)).collect(),
        None => Vec::new(),
    };
    let found = if own.is_empty() { of_kind().filter(|(_, e)| granted(e)).collect() } else { own };
    match found[..] {
        [] => Ok(None),
        [(n, e)] => Ok(Some(resolved(n, e))),
        _ => {
            let names: Vec<String> = found.iter().map(|(n, _)| format!("`{n}`")).collect();
            bail!(
                "credentials {} are all `{kind}` credentials granted here: name one in `access.{}.credential`",
                names.join(", "),
                super::toml_key(kind)
            )
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    pub profiles: std::collections::BTreeSet<String>,
    pub profileless: bool,
}

impl Known {
    pub fn of_instances<'a>(profiles: impl IntoIterator<Item = Option<&'a str>>) -> Known {
        let mut known = Known::default();
        for p in profiles {
            match p {
                Some(p) => {
                    known.profiles.insert(p.to_string());
                }
                None => known.profileless = true,
            }
        }
        known
    }

    pub fn of_state(state: &crate::state::State) -> Known {
        let mut known = Known::of_instances(state.instances.values().map(|i| i.profile.as_deref()));
        known.profiles.extend(state.last_profile.values().flat_map(|by_sandbox| by_sandbox.values().cloned()));
        known
    }

    pub fn of_host(data: &Path, state: &crate::state::State) -> Known {
        use crate::serve::fleet::{cred_state, placements};
        let mut known = Known::of_state(state);
        let placed = placements::load(&placements::path_next_to(&data.join("state.toml"))).unwrap_or_default();
        let placed = Known::of_instances(cred_state::settled_with_claims(&placed).map(|e| e.profile.as_deref()));
        known.profiles.extend(placed.profiles);
        known.profileless |= placed.profileless;
        known
    }

    pub fn shared_users(&self, entry: &Entry) -> Vec<String> {
        let mut all = self.profiles.clone();
        all.extend(entry.profiles.iter().flatten().cloned());
        all.into_iter()
            .filter(|p| entry.profiles.as_ref().is_none_or(|l| l.contains(p)) && !entry.for_.contains_key(p))
            .collect()
    }

    pub fn shared_by_profileless(&self, entry: &Entry) -> bool {
        self.profileless && entry.profiles.is_none()
    }

    pub fn shared_only_by(&self, entry: &Entry, profile: &str) -> bool {
        entry.profiles.as_ref().is_none_or(|l| l.iter().any(|l| l == profile))
            && !self.shared_by_profileless(entry)
            && self.shared_users(entry).iter().all(|p| p == profile)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub key: SecretKey,
    pub expect: Expect,
    pub profiles: Option<Vec<String>>,
}

pub fn login_target(home: &Home, kind: &str, named: Option<&str>, profile: Option<&str>, known: &Known) -> Result<Target> {
    let target = |key: SecretKey, expect: Expect| Target { key, expect, profiles: None };
    if let Some(r) = resolve(home, kind, named, profile)? {
        return Ok(match (r.key.profile.as_deref(), profile) {
            (Some(_), _) | (None, None) => target(r.key, Expect::Replace),
            (None, Some(p)) if known.shared_only_by(r.entry, p) => target(r.key, Expect::Replace),
            (None, Some(p)) => target(SecretKey::of_profile(r.name, p), Expect::Add),
        });
    }
    let name = named.unwrap_or(kind);
    let instead = format!("or name another in `access.{}.credential`", super::toml_key(kind));
    match (home.get(name), profile) {
        (Some(e), _) if e.kind != kind => bail!(
            "a `{kind}` login or refresh is for credential `{name}`, which is a `{}` credential: {instead}",
            e.kind
        ),
        (Some(_), Some(p)) => Ok(target(SecretKey::of_profile(name, p), Expect::Add)),
        (Some(_), None) => bail!(
            "a `{kind}` login or refresh is for credential `{name}`, which exists and isn't granted to \
             instances without a profile: grant it (`profiles` of [{}] in credentials.toml) {instead}",
            super::toml_key(name)
        ),
        (None, _) => Ok(Target {
            key: SecretKey::shared(name),
            expect: Expect::New,
            profiles: profile.map(|p| vec![p.to_string()]),
        }),
    }
}

pub fn path(data: &Path) -> PathBuf {
    data.join(crate::daemon_config::CREDENTIALS)
}

pub fn parse(text: &str) -> Result<Home> {
    let home: Home = toml::from_str(text)?;
    for (name, entry) in &home {
        entry.check(name).with_context(|| format!("credential `{name}`"))?;
    }
    Ok(home)
}

pub fn serialize(home: &Home) -> Result<String> {
    toml::to_string_pretty(home).context("cannot serialize credentials")
}

pub fn load(path: &Path) -> Result<Home> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).with_context(|| format!("invalid {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Home::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn update<T>(path: &Path, f: impl FnOnce(&mut Home) -> Result<T>) -> Result<T> {
    crate::serve::locked_file::update(path, load, serialize, |home| {
        let before = home.clone();
        let out = f(home);
        if out.is_err() {
            *home = before;
        }
        out
    })?
}

fn update_secret(path: &Path, key: &SecretKey, f: impl FnOnce(&mut Option<String>, &mut Option<Broken>)) -> Result<()> {
    update(path, |h| {
        if let Some((expires_at, broken)) = h.get_mut(&key.name).and_then(|e| e.secret_mut(key.profile.as_deref())) {
            f(expires_at, broken);
        }
        Ok(())
    })
}

pub fn mark_broken(path: &Path, key: &SecretKey, broken: Broken) -> Result<()> {
    update_secret(path, key, |_, b| {
        if b.is_none() {
            *b = Some(broken);
        }
    })
}

pub fn set_expires_at(path: &Path, key: &SecretKey, at: u64) -> Result<()> {
    update_secret(path, key, |e, _| *e = Some(crate::inbox::rfc3339(at)))
}

pub fn clear_broken(path: &Path, key: &SecretKey) -> Result<()> {
    update_secret(path, key, |_, b| *b = None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::credentials::claim;

    pub(crate) fn sentry() -> Claim {
        fixture("sentry", "sentry")
    }

    pub(crate) fn sentry_cli() -> Claim {
        fixture("sentry-cli", "sentry")
    }

    pub(crate) fn github() -> Claim {
        fixture("github", "github")
    }

    fn fixture(dir: &str, kind: &str) -> Claim {
        let path = format!("{}/tests/fixtures/features/{dir}/devcontainer-feature.json", env!("CARGO_MANIFEST_DIR"));
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        claim::parse(kind, &v["customizations"]["devsandbox"]["credentials"][kind]).unwrap()
    }

    #[test]
    fn round_trips_and_rehashes() {
        let mut entry = Entry::new("sentry", Some(vec!["work".into()]));
        entry.max = Some(vec!["releases.write".into()]);
        entry.approvers = vec!["laptop".into()];
        entry.as_ = vec!["user".into()];
        entry.broad = true;
        entry.orgs = vec!["acme".into()];
        assert!(entry.approve(Version::of(&sentry())));
        assert!(!entry.approve(Version::of(&sentry())), "approved once");
        let home = Home::from([("sentry-work".to_string(), entry)]);
        let text = serialize(&home).unwrap();
        assert!(text.starts_with("[sentry-work]\nkind = \"sentry\"\nsource = \"file\"\nprofiles = [\"work\"]\n"), "{text}");
        assert!(text.contains("as = [\"user\"]\nbroad = true\norgs = [\"acme\"]\n"), "{text}");
        let narrow = Home::from([("s".to_string(), Entry::new("sentry", None))]);
        let narrow_text = serialize(&narrow).unwrap();
        assert!(!narrow_text.contains("broad") && !narrow_text.contains("orgs"), "unset is left out");
        assert!(!text.contains("pending") && !text.contains("\nmembers"), "{text}");
        assert_eq!(parse(&text).unwrap(), home);
        let v = &home["sentry-work"].approved[0];
        assert_eq!(v.version, sentry().version());
        assert_eq!(home["sentry-work"].approved_claim(&v.version), Some(sentry().canonical().as_str()));

        let tampered = text.replace("de.sentry.io", "evil.example");
        let err = format!("{:#}", parse(&tampered).unwrap_err());
        assert!(err.contains("doesn't hash to its version"), "{err}");
        let other_kind = text.replace("kind = \"sentry\"", "kind = \"github\"");
        let err = format!("{:#}", parse(&other_kind).unwrap_err());
        assert!(err.contains("a `sentry` claim, not `github`"), "{err}");
    }

    #[test]
    fn an_mcp_credential_round_trips_quoted() {
        let v = serde_json::json!({
            "upstreams": ["mcp.linear.app"],
            "mode": "intercept",
            "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
            "login": [{ "method": "paste" }],
        });
        let linear = claim::parse_test_builtin("mcp:linear", &v).unwrap();
        let mut entry = Entry::new("mcp:linear", None);
        assert!(entry.approve(Version::of(&linear)));
        let home = Home::from([("mcp:linear".to_string(), entry)]);
        let text = serialize(&home).unwrap();
        assert!(text.starts_with("[\"mcp:linear\"]\nkind = \"mcp:linear\"\n"), "{text}");
        assert_eq!(parse(&text).unwrap(), home);
    }

    #[test]
    fn fields_and_sources_are_checked() {
        assert_eq!(parse("").unwrap(), Home::new());
        let min = parse("[sentry-work]\nkind = \"sentry\"\n").unwrap();
        assert_eq!(min["sentry-work"], Entry::new("sentry", None));
        for (bad, wants) in [
            ("[x]\nkind = \"sentry\"\nsource = \"keyring\"\n", "keyring\"`: not supported yet!"),
            ("[x]\nkind = \"sentry\"\nsource = \"op://Private/x\"\n", "external stores: not supported yet!"),
            ("[x]\nkind = \"sentry\"\nsource = \"vault\"\n", "unknown `source`"),
            ("[x]\nkind = \"sentry\"\nbogus = 1\n", "bogus"),
            ("[x]\nsource = \"file\"\n", "kind"),
            ("[x]\nkind = \"Sentry\"\n", "the kind must be"),
            ("[X]\nkind = \"sentry\"\n", "credential name"),
            ("[\"mcp:work\"]\nkind = \"sentry\"\n", "a name in the `mcp:` namespace is for an `mcp:` kind"),
            ("[x]\nkind = \"sentry\"\nprofiles = [\"Work\"]\n", "profile name"),
            ("[x]\nkind = \"github\"\nas = [\"bot\"]\n", "`as`"),
            ("[x]\nkind = \"github\"\nexpires_at = \"soon\"\n", "`expires_at`"),
        ] {
            let err = format!("{:#}", parse(bad).unwrap_err());
            assert!(err.contains(wants), "{bad}: {err}");
        }
    }

    #[test]
    fn rules_round_trip_and_match_each_field_they_set() {
        let text = "[gh]\nkind = \"github\"\nsource = \"file\"\n\n[[gh.rules]]\nscope = \"pr.write\"\nrepo = \"O/R\"\nsandbox = \"web\"\nid = \"R-0123456789AB\"\n\n[[gh.rules]]\nscope = \"issues.read\"\nprofile = \"work\"\n";
        let home = parse(text).unwrap();
        assert_eq!(serialize(&home).unwrap(), text);
        let e = &home["gh"];
        assert_eq!(e.rule_for("pr.write", Some("o/r"), "web", None).and_then(|r| r.id.as_deref()), Some("R-0123456789AB"));
        assert!(e.rule_for("pr.write", None, "web", None).is_none(), "a rule naming a repo needs the call's");
        assert!(e.rule_for("pr.write", Some("o/s"), "web", None).is_none());
        assert!(e.rule_for("pr.write", Some("o/r"), "api", None).is_none());
        assert!(e.rule_for("pr.read", Some("o/r"), "web", None).is_none());
        assert!(e.rule_for("issues.read", Some("any/repo"), "any", Some("work")).is_some());
        assert!(e.rule_for("issues.read", None, "any", Some("home")).is_none());
        assert!(e.rule_for("issues.read", None, "any", None).is_none());
        for (bad, wants) in [
            ("[gh]\nkind = \"github\"\n[[gh.rules]]\nscope = \"x\"\nid = \"gh\"\n", "isn't a request id"),
            ("[gh]\nkind = \"github\"\n[[gh.rules]]\nscope = \"x\"\nprofile = \"Work\"\n", "profile name"),
            ("[gh]\nkind = \"github\"\n[[gh.rules]]\nscope = \"x\"\nmember = \"m\"\n", "member"),
        ] {
            let err = format!("{:#}", parse(bad).unwrap_err());
            assert!(err.contains(wants), "{bad}: {err}");
        }
    }

    #[test]
    fn pending_versions_are_recorded_once_and_move_on_approval() {
        let mut home = Home::from([("s".to_string(), Entry::new("sentry", None))]);
        let canonical = sentry().canonical();
        assert!(record_pending(&mut home, "nope", &canonical).is_err());
        assert!(record_pending(&mut home, "s", &canonical).unwrap());
        assert!(!record_pending(&mut home, "s", &canonical).unwrap());
        assert!(record_pending(&mut home, "s", "{\"kind\":\"github\",\"claim\":{}}").is_err());
        let v = home["s"].pending[0].clone();
        assert_eq!(v.version, sentry().version());
        let entry = home.get_mut("s").unwrap();
        assert!(entry.approve(v));
        assert!(entry.pending.is_empty());
        assert!(!record_pending(&mut home, "s", &canonical).unwrap(), "already approved");
    }

    #[test]
    fn versions_pending_from_placed_sandboxes_are_capped_per_credential() {
        let mut home = Home::from([("s".to_string(), Entry::new("sentry", None))]);
        let origin = Origin { member: "box".into(), placement: "P-0123456789AB".into(), instance: "web-2".into() };
        let version = |n: usize| {
            let mut c = sentry();
            c.pinned.never.truncate(n);
            c.canonical()
        };
        assert!(sentry().pinned.never.len() > MAX_WIRED_PENDING, "enough distinct versions to fill the cap");
        for n in 0..MAX_WIRED_PENDING {
            assert!(record_pending_from(&mut home, "s", &version(n), Some(&origin)).unwrap());
        }
        assert!(!record_pending_from(&mut home, "s", &version(0), Some(&origin)).unwrap(), "one already pending isn't counted again");
        let e = record_pending_from(&mut home, "s", &version(MAX_WIRED_PENDING), Some(&origin)).unwrap_err();
        assert!(e.is::<TooManyPending>(), "{e}");
        assert!(e.to_string().starts_with(&format!("credential `s` already has {MAX_WIRED_PENDING} claim versions pending from placed sandboxes")), "{e}");
        assert!(record_pending(&mut home, "s", &version(MAX_WIRED_PENDING)).unwrap(), "a local run's isn't capped");
        assert_eq!(home["s"].pending.len(), MAX_WIRED_PENDING + 1);
    }

    #[test]
    fn only_the_shipped_builtin_version_is_recorded_approved() {
        let shipped = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
        let mut home = Home::from([
            ("claude".to_string(), Entry::new("anthropic", None)),
            ("s".to_string(), Entry::new("sentry", None)),
        ]);
        assert!(record_builtin(&mut home, "claude", &shipped.canonical()).unwrap());
        assert!(!record_builtin(&mut home, "claude", &shipped.canonical()).unwrap(), "once");
        let mut other = shipped.clone();
        other.pinned.other = crate::credentials::claim::Other::Ask;
        let err = record_builtin(&mut home, "claude", &other.canonical()).unwrap_err().to_string();
        assert!(err.contains("isn't the built-in `anthropic` claim this devsandbox ships"), "{err}");
        assert!(record_builtin(&mut home, "s", &sentry().canonical()).is_err(), "a feature's claim is no built-in");
        assert!(record_builtin(&mut home, "nope", &shipped.canonical()).is_err());
        assert_eq!(home["claude"].approved.len(), 1);
        assert!(home["s"].approved.is_empty());
    }

    #[test]
    fn resolve_takes_the_named_entry_if_granted_else_the_one_granted() {
        let mut work = Entry::new("sentry", Some(vec!["work".into()]));
        work.approve(Version::of(&sentry()));
        let home = Home::from([
            ("sentry-work".to_string(), work),
            ("sentry-oss".to_string(), Entry::new("sentry", Some(vec!["oss".into()]))),
            ("gh".to_string(), Entry::new("github", None)),
        ]);
        let name = |r: Result<Option<Resolved>>| r.unwrap().map(|r| r.key.to_string());
        assert_eq!(name(resolve(&home, "sentry", None, Some("work"))), Some("sentry-work".into()));
        assert_eq!(name(resolve(&home, "sentry", None, Some("home"))), None);
        assert_eq!(name(resolve(&home, "sentry", None, None)), None);
        assert_eq!(name(resolve(&home, "github", None, None)), Some("gh".into()));
        assert_eq!(name(resolve(&home, "sentry", Some("sentry-oss"), Some("oss"))), Some("sentry-oss".into()));
        assert_eq!(name(resolve(&home, "sentry", Some("sentry-oss"), Some("work"))), None, "named, not granted to `work`");
        assert_eq!(name(resolve(&home, "sentry", Some("sentry-oss"), None)), None, "named, not granted without a profile");
        assert_eq!(name(resolve(&home, "sentry", Some("nope"), None)), None);
        let err = resolve(&home, "sentry", Some("gh"), None).unwrap_err().to_string();
        assert!(err.contains("a `github` credential"), "{err}");

        let mut both = home.clone();
        both.get_mut("sentry-oss").unwrap().profiles = None;
        let err = resolve(&both, "sentry", None, Some("work")).unwrap_err().to_string();
        assert!(err.contains("`sentry-oss`, `sentry-work`") && err.contains("access.sentry.credential"), "{err}");
    }

    #[test]
    fn a_profile_secret_is_resolved_before_any_shared_grant() {
        let mut shared = Entry::new("anthropic", None);
        shared.for_.insert("personal".into(), ProfileSecret::default());
        let home = Home::from([
            ("anthropic".to_string(), shared),
            ("claude-work".to_string(), Entry::new("anthropic", Some(vec!["work".into(), "personal".into()]))),
        ]);
        let key = |h: &Home, named: Option<&str>, profile: Option<&str>| {
            resolve(h, "anthropic", named, profile).unwrap().map(|r| (r.name.to_string(), r.key.to_string()))
        };
        let pair = |n: &str, k: &str| Some((n.to_string(), k.to_string()));
        assert_eq!(key(&home, None, Some("personal")), pair("anthropic", "anthropic@personal"), "beats `claude-work`'s grant");
        let err = resolve(&home, "anthropic", None, Some("work")).unwrap_err().to_string();
        assert!(err.contains("`anthropic`, `claude-work`"), "no `@work` secret: today's rule, {err}");
        assert_eq!(key(&home, None, None), pair("anthropic", "anthropic"));
        assert_eq!(key(&home, Some("anthropic"), Some("personal")), pair("anthropic", "anthropic@personal"));
        assert_eq!(key(&home, Some("anthropic"), Some("work")), pair("anthropic", "anthropic"));
        assert_eq!(key(&home, Some("anthropic"), None), pair("anthropic", "anthropic"), "a profile-less instance takes the shared secret");
        assert_eq!(key(&home, Some("claude-work"), Some("personal")), pair("claude-work", "claude-work"));

        let mut only = home.clone();
        only.get_mut("claude-work").unwrap().profiles = Some(vec!["work".into()]);
        assert_eq!(key(&only, None, None), pair("anthropic", "anthropic"), "`for` is never read without a profile");
        assert_eq!(key(&only, None, Some("oss")), pair("anthropic", "anthropic"));
        assert_eq!(key(&only, Some("claude-work"), Some("personal")), None, "named, its grant leaves `personal` out");
        let mut own_only = only.clone();
        own_only.get_mut("claude-work").unwrap().for_.insert("personal".into(), ProfileSecret::default());
        assert_eq!(key(&own_only, Some("claude-work"), Some("personal")), pair("claude-work", "claude-work@personal"), "its own secret, whatever the grant");

        let mut two = home.clone();
        two.get_mut("claude-work").unwrap().for_.insert("personal".into(), ProfileSecret::default());
        let err = resolve(&two, "anthropic", None, Some("personal")).unwrap_err().to_string();
        assert!(
            err.contains("credentials `anthropic`, `claude-work` are all `anthropic` credentials granted here: name one in `access.anthropic.credential`"),
            "{err}"
        );
    }

    #[test]
    fn a_login_writes_the_secret_only_its_profile_uses() {
        let tk = |home: &Home, named: Option<&str>, profile: Option<&str>, known: &Known| {
            let t = login_target(home, "anthropic", named, profile, known).unwrap();
            (t.key.to_string(), t.expect, t.profiles)
        };
        let t = |home: &Home, named: Option<&str>, profile: Option<&str>| tk(home, named, profile, &Known::default());
        let work_in_use = Known::of_instances([Some("work")]);
        let profileless = Known::of_instances([None]);
        let new = |key: &str, profile: Option<&str>| (key.to_string(), Expect::New, profile.map(|p| vec![p.to_string()]));
        let add = |key: &str| (key.to_string(), Expect::Add, None);
        let replace = |key: &str| (key.to_string(), Expect::Replace, None);
        let one = |e: Entry| Home::from([("anthropic".to_string(), e)]);
        let granted = |profiles: &[&str]| Entry::new("anthropic", Some(profiles.iter().map(|p| p.to_string()).collect()));

        let empty = Home::new();
        assert_eq!(t(&empty, None, Some("personal")), new("anthropic", Some("personal")));
        assert_eq!(t(&empty, None, None), new("anthropic", None));
        assert_eq!(t(&empty, Some("claude"), Some("personal")), new("claude", Some("personal")));
        assert_eq!(t(&empty, Some("claude"), None), new("claude", None));
        assert_eq!(t(&one(granted(&["work"])), Some("claude"), Some("work")), new("claude", Some("work")), "the named one, absent");

        let shared = one(Entry::new("anthropic", None));
        assert_eq!(t(&shared, None, Some("personal")), replace("anthropic"), "no other profile known: a single-profile re-login");
        assert_eq!(t(&shared, Some("anthropic"), Some("personal")), replace("anthropic"));
        assert_eq!(tk(&shared, None, Some("personal"), &work_in_use), add("anthropic@personal"), "`work` uses the shared secret");
        assert_eq!(tk(&shared, Some("anthropic"), Some("personal"), &work_in_use), add("anthropic@personal"));
        assert_eq!(tk(&shared, None, Some("personal"), &profileless), add("anthropic@personal"), "a profile-less instance uses it");
        assert_eq!(tk(&shared, None, None, &work_in_use), replace("anthropic"), "a profile-less login replaces the shared secret");
        assert_eq!(t(&shared, None, None), replace("anthropic"), "a profile-less login replaces the shared secret");
        assert_eq!(t(&shared, Some("anthropic"), None), replace("anthropic"));

        let work = one(granted(&["work"]));
        assert_eq!(t(&work, None, Some("work")), replace("anthropic"), "only `work` uses it");
        assert_eq!(tk(&work, None, Some("work"), &profileless), replace("anthropic"), "a profile-less instance isn't granted it");
        assert_eq!(tk(&work, None, Some("work"), &Known::of_instances([Some("personal")])), replace("anthropic"));
        assert_eq!(
            t(&work, Some("anthropic"), Some("work")),
            replace("anthropic"),
            "named, its shared secret reaches only the profiles its grant does: `work` alone"
        );
        assert_eq!(t(&work, None, Some("personal")), add("anthropic@personal"), "exists, not granted to `personal`");
        assert_eq!(t(&work, Some("anthropic"), Some("personal")), add("anthropic@personal"), "named, not granted to `personal`");
        assert_eq!(t(&one(granted(&["work", "personal"])), None, Some("work")), add("anthropic@work"));
        let mut work_own = granted(&["work"]);
        work_own.for_.insert("work".into(), ProfileSecret::default());
        let work_own = one(work_own);
        assert_eq!(
            t(&work_own, Some("anthropic"), Some("personal")),
            add("anthropic@personal"),
            "named, its shared secret reaches no profile but isn't `personal`'s: replacing it would lose the login"
        );
        assert_eq!(t(&work_own, None, Some("personal")), add("anthropic@personal"));
        let nobody = one(granted(&[]));
        assert_eq!(t(&nobody, Some("anthropic"), Some("personal")), add("anthropic@personal"), "`profiles = []` reaches no profile");
        assert_eq!(t(&nobody, None, Some("personal")), add("anthropic@personal"));

        let mut own = Entry::new("anthropic", None);
        own.for_.insert("personal".into(), ProfileSecret::default());
        let own = Home::from([("anthropic".to_string(), own), ("claude".to_string(), granted(&["personal"]))]);
        assert_eq!(t(&own, None, Some("personal")), replace("anthropic@personal"), "before `claude`'s grant");
        assert_eq!(t(&own, Some("anthropic"), Some("personal")), replace("anthropic@personal"));
        assert_eq!(t(&own, Some("claude"), Some("personal")), replace("claude"));
        assert_eq!(t(&own, None, Some("work")), replace("anthropic"), "`personal` holds its own: only `work` uses the shared secret");
        let both = Known::of_instances([Some("work"), Some("personal")]);
        assert_eq!(tk(&own, None, Some("work"), &both), replace("anthropic"));
        assert_eq!(tk(&own, None, Some("work"), &Known::of_instances([Some("oss")])), add("anthropic@work"));
        assert_eq!(tk(&own, None, Some("work"), &profileless), add("anthropic@work"));
        assert_eq!(t(&own, None, None), replace("anthropic"), "`for` is never read without a profile");

        let err = |home: &Home, named: Option<&str>, profile: Option<&str>| {
            login_target(home, "anthropic", named, profile, &Known::default()).unwrap_err().to_string()
        };
        let sentry = one(Entry::new("sentry", None));
        for profile in [Some("work"), None] {
            assert_eq!(
                err(&sentry, None, profile),
                "a `anthropic` login or refresh is for credential `anthropic`, which is a `sentry` credential: \
                 or name another in `access.anthropic.credential`"
            );
        }
        assert!(err(&sentry, Some("anthropic"), Some("work")).contains("names `anthropic`, a `sentry` credential"));
        assert_eq!(
            err(&work, None, None),
            "a `anthropic` login or refresh is for credential `anthropic`, which exists and isn't granted to \
             instances without a profile: grant it (`profiles` of [anthropic] in credentials.toml) or name another in \
             `access.anthropic.credential`"
        );
        assert_eq!(err(&work, Some("anthropic"), None), err(&work, None, None), "named, its grant leaves profile-less instances out");
        let two = Home::from([("a".to_string(), Entry::new("anthropic", None)), ("b".to_string(), Entry::new("anthropic", None))]);
        assert!(err(&two, None, Some("work")).contains("name one in `access.anthropic.credential`"));
    }

    #[test]
    fn an_added_secret_needs_its_credential_and_never_overwrites_one() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-add-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let record = |t: &str| Record::token(super::super::store::Secret::new(t.into()));
        let secret = |key: &str| Store::in_data(&dir).token_now(key).unwrap().map(|s| s.expose().to_string());
        let personal = SecretKey::of_profile("anthropic", "personal");
        let add = || Login {
            kind: "anthropic",
            fresh: Entry::new("anthropic", Some(vec!["personal".into()])),
            expect: Expect::Add,
            expires_at: None,
            approve: Approve::Nothing,
            confirmed: None,
        };

        let err = store_login(&dir, &personal, &record("p0"), add()).unwrap_err().to_string();
        assert_eq!(err, "credential `anthropic` was removed while this login ran: nothing stored, run the login again");
        assert!(!load(&path(&dir)).unwrap().contains_key("anthropic"), "never made again");
        assert_eq!(secret("anthropic@personal"), None);

        update(&path(&dir), |h| Ok(h.insert("anthropic".into(), Entry::new("anthropic", None)))).unwrap();
        store_login(&dir, &SecretKey::shared("anthropic"), &record("w1"), Login { expect: Expect::Replace, ..add() }).unwrap();
        let err = store_login(&dir, &SecretKey::shared("anthropic"), &record("x"), add()).unwrap_err().to_string();
        assert!(err.contains("only a profile's secret is added"), "{err}");
        assert!(!store_login(&dir, &personal, &record("p1"), add()).unwrap());
        let e = &load(&path(&dir)).unwrap()["anthropic"];
        assert_eq!((e.profiles.clone(), e.for_.keys().map(String::as_str).collect::<Vec<_>>()), (None, vec!["personal"]), "the entry's own fields kept");
        assert_eq!((secret("anthropic@personal").as_deref(), secret("anthropic").as_deref()), (Some("p1"), Some("w1")));

        let err = store_login(&dir, &personal, &record("p2"), add()).unwrap_err().to_string();
        assert!(err.contains("credential `anthropic@personal` was made while this login ran, and a new login never overwrites it"), "{err}");
        assert_eq!(secret("anthropic@personal").as_deref(), Some("p1"));
        update(&path(&dir), |h| Ok(h.insert("anthropic".into(), Entry::new("sentry", None)))).unwrap();
        let err = store_login(&dir, &SecretKey::of_profile("anthropic", "oss"), &record("o1"), add()).unwrap_err().to_string();
        assert!(err.contains("a `sentry` credential, not `anthropic`"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_secrets_round_trip_and_are_checked() {
        let text = "[anthropic]\nkind = \"anthropic\"\nsource = \"file\"\nprofiles = [\"work\"]\nexpires_at = \"2027-01-15T08:00:00Z\"\n\n\
                    [anthropic.for.personal]\nexpires_at = \"2027-02-01T00:00:00Z\"\n\n\
                    [anthropic.for.personal.broken]\nat = \"2026-11-21T10:00:00Z\"\nreason = \"refused\"\n\n\
                    [anthropic.for.oss]\n";
        let home = parse(text).unwrap();
        let e = &home["anthropic"];
        assert_eq!(e.for_.len(), 2);
        assert_eq!(e.for_["personal"].broken.as_ref().map(|b| b.reason.as_str()), Some("refused"));
        assert_eq!(e.for_["oss"], ProfileSecret::default());
        assert_eq!(e.expires_of(None), Some(1_800_000_000));
        assert_eq!(e.expires_of(Some("personal")), crate::broker::lfs::parse_rfc3339("2027-02-01T00:00:00Z"));
        assert_eq!((e.expires_of(Some("oss")), e.expires_of(Some("work"))), (None, None), "a secret's own, never the shared one's");
        assert_eq!(parse(&serialize(&home).unwrap()).unwrap(), home);
        assert!(!serialize(&parse("[s]\nkind = \"sentry\"\n").unwrap()).unwrap().contains("for"), "none, not written");
        for (bad, wants) in [
            ("[x]\nkind = \"sentry\"\n[x.for.Work]\n", "`for`: profile name `Work`"),
            ("[x]\nkind = \"sentry\"\n[x.for.work]\nbogus = 1\n", "bogus"),
            ("[x]\nkind = \"sentry\"\n[x.for.work]\nexpires_at = \"soon\"\n", "`for.work.expires_at`"),
        ] {
            let err = format!("{:#}", parse(bad).unwrap_err());
            assert!(err.contains(wants), "{bad}: {err}");
        }
    }

    #[test]
    fn broken_is_marked_once_and_cleared() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        update(&p, |h| Ok(h.insert("s".into(), Entry::new("sentry", None)))).unwrap();
        let broken = |reason: &str| Broken { at: "2026-11-21T10:00:00Z".into(), reason: reason.into() };
        mark_broken(&p, &SecretKey::shared("s"), broken("refused")).unwrap();
        mark_broken(&p, &SecretKey::shared("s"), broken("later")).unwrap();
        mark_broken(&p, &SecretKey::shared("nope"), broken("x")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("[s.broken]\nat = \"2026-11-21T10:00:00Z\"\nreason = \"refused\"\n"), "{text}");
        assert_eq!(load(&p).unwrap()["s"].broken, Some(broken("refused")));
        clear_broken(&p, &SecretKey::shared("s")).unwrap();
        assert_eq!(load(&p).unwrap()["s"].broken, None);
        set_expires_at(&p, &SecretKey::shared("s"), 1_800_000_000).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("expires_at = \"2027-01-15T08:00:00Z\""), "{text}");
        assert_eq!(load(&p).unwrap()["s"].expires(), Some(1_800_000_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_login_is_stored_with_its_entry_and_refused_before_the_secret_when_the_entry_doesnt_fit() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shipped = crate::credentials::builtin::by_kind("anthropic").unwrap();
        let record = |t: &str| Record::token(super::super::store::Secret::new(t.into()));
        let secret = |name: &str| Store::in_data(&dir).token_now(name).unwrap().map(|s| s.expose().to_string());
        let canonical = shipped.canonical();
        let builtin = |expect: Expect| Login {
            kind: "anthropic",
            fresh: Entry::new("anthropic", Some(vec!["work".into()])),
            expect,
            expires_at: None,
            approve: Approve::Builtin(&canonical),
            confirmed: None,
        };

        let err = store_login(&dir, &SecretKey::shared("claude"), &record("t0"), builtin(Expect::Replace)).unwrap_err().to_string();
        assert!(err.contains("credential `claude` was removed while this login ran"), "{err}");
        assert_eq!(secret("claude"), None);
        assert!(store_login(&dir, &SecretKey::shared("claude"), &record("t1"), builtin(Expect::New)).unwrap(), "the built-in recorded");
        let home = load(&path(&dir)).unwrap();
        assert_eq!(home["claude"].profiles, Some(vec!["work".to_string()]));
        assert_eq!(home["claude"].approved[0].version, shipped.version());
        assert_eq!(secret("claude").as_deref(), Some("t1"));

        let err = store_login(&dir, &SecretKey::shared("claude"), &record("t2"), builtin(Expect::New)).unwrap_err().to_string();
        assert!(err.contains("was made while this login ran") && err.contains("run the login again"), "{err}");
        assert_eq!(secret("claude").as_deref(), Some("t1"), "never overwritten unconfirmed");
        update(&path(&dir), |h| {
            h.get_mut("claude").unwrap().broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "x".into() });
            Ok(())
        })
        .unwrap();
        assert!(!store_login(&dir, &SecretKey::shared("claude"), &record("t3"), builtin(Expect::Replace)).unwrap(), "recorded once");
        assert_eq!((secret("claude").as_deref(), load(&path(&dir)).unwrap()["claude"].broken.clone()), (Some("t3"), None));

        update(&path(&dir), |h| Ok(h.insert("s".into(), Entry::new("sentry", None)))).unwrap();
        let err = store_login(&dir, &SecretKey::shared("s"), &record("t4"), builtin(Expect::Replace)).unwrap_err().to_string();
        assert!(err.contains("a `sentry` credential, not `anthropic`"), "{err}");
        assert_eq!(secret("s"), None);
        assert!(store_login(&dir, &SecretKey::shared("Bad Name"), &record("t5"), builtin(Expect::New)).is_err());

        let mut older = shipped.clone();
        older.pinned.other = crate::credentials::claim::Other::Ask;
        let older = older.canonical();
        for (name, expect) in [("claude", Expect::Replace), ("fresh", Expect::New)] {
            let unshipped = Login { approve: Approve::Builtin(&older), ..builtin(expect) };
            let err = store_login(&dir, &SecretKey::shared(name), &record("t6"), unshipped).unwrap_err().to_string();
            assert!(err.contains("isn't the built-in `anthropic` claim this devsandbox ships"), "{err}");
        }
        assert_eq!((secret("claude").as_deref(), secret("fresh")), (Some("t3"), None), "the store untouched");
        assert!(!load(&path(&dir)).unwrap().contains_key("fresh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replace_stores_only_over_what_was_confirmed() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-confirmed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let record = |t: &str| Record::token(super::super::store::Secret::new(t.into()));
        let secret = || Store::in_data(&dir).token_now("claude").unwrap().map(|s| s.expose().to_string());
        let replace = |replaces| Login {
            kind: "anthropic",
            fresh: Entry::new("anthropic", None),
            expect: Expect::Replace,
            expires_at: None,
            approve: Approve::Nothing,
            confirmed: Some(Confirmed { replaces, read_at: 1_800_000_000 }),
        };
        update(&path(&dir), |h| Ok(h.insert("claude".into(), Entry::new("anthropic", None)))).unwrap();
        let err = store_login(&dir, &SecretKey::shared("claude"), &record("t1"), replace("a pasted token")).unwrap_err().to_string();
        assert_eq!(
            err,
            "credential `claude` changed while the login request was pending (it held a pasted token, now nothing stored): \
             nothing stored, log in again"
        );
        assert_eq!(secret(), None);
        assert!(!store_login(&dir, &SecretKey::shared("claude"), &record("t1"), replace("nothing stored")).unwrap());
        assert_eq!(secret().as_deref(), Some("t1"));
        assert!(!store_login(&dir, &SecretKey::shared("claude"), &record("t2"), replace("a pasted token")).unwrap());
        assert_eq!(secret().as_deref(), Some("t2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_login_is_judged_and_stored_on_its_own_secret() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let record = |t: &str| Record::token(super::super::store::Secret::new(t.into()));
        let secret = |key: &str| Store::in_data(&dir).token_now(key).unwrap().map(|s| s.expose().to_string());
        let personal = SecretKey::of_profile("claude", "personal");
        let login = |expect, expires_at, confirmed| Login {
            kind: "anthropic",
            fresh: Entry::new("anthropic", Some(vec!["work".into()])),
            expect,
            expires_at,
            approve: Approve::Nothing,
            confirmed,
        };

        let err = store_login(&dir, &personal, &record("t0"), login(Expect::Replace, None, None)).unwrap_err().to_string();
        assert!(err.contains("credential `claude@personal` was removed while this login ran"), "{err}");
        assert!(!store_login(&dir, &personal, &record("p1"), login(Expect::New, Some(1_800_000_000), None)).unwrap());
        let home = load(&path(&dir)).unwrap();
        let e = &home["claude"];
        assert_eq!((e.profiles.clone(), e.expires_at.clone()), (Some(vec!["work".to_string()]), None), "the fresh entry, its own fields untouched");
        assert_eq!(e.for_["personal"], ProfileSecret { expires_at: Some("2027-01-15T08:00:00Z".into()), broken: None });
        assert_eq!((secret("claude@personal").as_deref(), secret("claude")), (Some("p1"), None));

        let err = store_login(&dir, &personal, &record("p2"), login(Expect::New, None, None)).unwrap_err().to_string();
        assert!(err.contains("credential `claude@personal` was made while this login ran"), "{err}");
        let work_secret = SecretKey::shared("claude");
        assert!(!store_login(&dir, &work_secret, &record("w1"), login(Expect::Replace, Some(1_700_000_000), None)).unwrap());
        let oss = SecretKey::of_profile("claude", "oss");
        let err = store_login(&dir, &oss, &record("o1"), login(Expect::Replace, None, None)).unwrap_err().to_string();
        assert!(err.contains("credential `claude@oss` was removed while this login ran"), "an entry without `for.oss`: {err}");
        assert!(!store_login(&dir, &oss, &record("o1"), login(Expect::New, None, None)).unwrap(), "added on the existing entry");

        let shared_at = crate::inbox::rfc3339(1_700_000_000);
        let says = format!("a pasted token, expires {}", crate::inbox::rfc3339(1_800_000_000));
        let confirmed = |replaces| Some(Confirmed { replaces, read_at: 1_600_000_000 });
        let stale = format!("a pasted token, expires {shared_at}");
        let err = store_login(&dir, &personal, &record("p3"), login(Expect::Replace, None, confirmed(&stale)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("credential `claude@personal` changed while the login request was pending") && err.contains(&says), "{err}");
        update(&path(&dir), |h| {
            h.get_mut("claude").unwrap().broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "shared".into() });
            h.get_mut("claude").unwrap().for_.get_mut("personal").unwrap().broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "own".into() });
            Ok(())
        })
        .unwrap();
        assert!(!store_login(&dir, &personal, &record("p3"), login(Expect::Replace, None, confirmed(&says))).unwrap());
        let e = &load(&path(&dir)).unwrap()["claude"];
        assert_eq!(e.for_["personal"], ProfileSecret::default(), "its own expiry and mark replaced");
        assert_eq!((e.expires_at.as_deref(), e.broken.as_ref().map(|b| b.reason.as_str())), (Some(shared_at.as_str()), Some("shared")), "the shared secret's untouched");
        assert_eq!((secret("claude@personal").as_deref(), secret("claude").as_deref(), secret("claude@oss").as_deref()), (Some("p3"), Some("w1"), Some("o1")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marks_on_a_profile_key_touch_only_its_secret() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-profile-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        let mut entry = Entry::new("anthropic", None);
        entry.for_.insert("personal".into(), ProfileSecret::default());
        update(&p, |h| Ok(h.insert("claude".into(), entry.clone()))).unwrap();
        let personal = SecretKey::of_profile("claude", "personal");
        let broken = Broken { at: "2026-11-21T10:00:00Z".into(), reason: "refused".into() };
        mark_broken(&p, &personal, broken.clone()).unwrap();
        set_expires_at(&p, &personal, 1_800_000_000).unwrap();
        mark_broken(&p, &SecretKey::of_profile("claude", "work"), broken.clone()).unwrap();
        set_expires_at(&p, &SecretKey::of_profile("claude", "work"), 1_800_000_000).unwrap();
        let e = &load(&p).unwrap()["claude"];
        assert_eq!(e.for_["personal"], ProfileSecret { expires_at: Some("2027-01-15T08:00:00Z".into()), broken: Some(broken) });
        assert_eq!((e.broken.clone(), e.expires_at.clone(), e.for_.len()), (None, None, 1), "no `for.work` made, the shared secret untouched");
        clear_broken(&p, &personal).unwrap();
        assert_eq!(load(&p).unwrap()["claude"].for_["personal"].broken, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_is_locked_and_atomic() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        update(&p, |h| Ok(h.insert("s".into(), Entry::new("sentry", None)))).unwrap();
        assert!(update(&p, |h| -> Result<()> {
            h.clear();
            bail!("no")
        })
        .is_err());
        assert_eq!(load(&p).unwrap().len(), 1, "a failed update leaves the file");
        assert!(dir.join("credentials.lock").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
