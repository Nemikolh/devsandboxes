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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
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
            rules: Vec::new(),
        }
    }

    pub fn rule_for(&self, scope: &str, repo: Option<&str>, sandbox: &str, profile: Option<&str>) -> Option<&Rule> {
        self.rules.iter().find(|r| r.matches(scope, repo, sandbox, profile))
    }

    pub fn expires(&self) -> Option<u64> {
        self.expires_at.as_deref().and_then(crate::broker::lfs::parse_rfc3339)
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

pub fn store_login(data: &Path, name: &str, record: &Record, login: Login<'_>) -> Result<bool> {
    let Login { kind, fresh, expect, expires_at, approve, confirmed } = login;
    super::check_name(name)?;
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
        match (expect, h.get(name)) {
            (Expect::New, Some(_)) => bail!(
                "credential `{name}` was made while this login ran, and a new login never overwrites it: nothing stored, \
                 run the login again"
            ),
            (Expect::Replace, None) => {
                bail!("credential `{name}` was removed while this login ran: nothing stored, run the login again")
            }
            (_, Some(e)) if e.kind != kind => bail!("credential `{name}` is a `{}` credential, not `{kind}`", e.kind),
            _ => {}
        }
        let store = Store::in_data(data);
        match (confirmed, h.get(name)) {
            (Some(c), Some(entry)) => {
                let stored = store.renew(name, |old| {
                    let now = super::tokens::replaced(old, entry, c.read_at);
                    if now == c.replaces { (Some(record.clone()), None) } else { (None, Some(now)) }
                })?;
                if let Some(now) = stored {
                    bail!(
                        "credential `{name}` changed while the login request was pending (it held {}, now {now}): \
                         nothing stored, log in again",
                        c.replaces
                    );
                }
            }
            _ => store.put(name, record)?,
        }
        let entry = h.entry(name.to_string()).or_insert(fresh);
        entry.broken = None;
        entry.expires_at = expires_at.map(crate::inbox::rfc3339);
        Ok(version.is_some_and(|v| entry.approve(v)))
    })
}

pub fn resolve<'a>(
    home: &'a Home,
    kind: &str,
    named: Option<&str>,
    profile: Option<&str>,
) -> Result<Option<(&'a str, &'a Entry)>> {
    if let Some(name) = named {
        return match home.get_key_value(name) {
            None => Ok(None),
            Some((_, e)) if e.kind != kind => {
                bail!("`access.{}.credential` names `{name}`, a `{}` credential", super::toml_key(kind), e.kind)
            }
            Some((n, e)) => Ok(Some((n.as_str(), e))),
        };
    }
    let granted = |e: &Entry| match &e.profiles {
        None => true,
        Some(list) => profile.is_some_and(|p| list.iter().any(|l| l == p)),
    };
    let found: Vec<(&String, &Entry)> = home.iter().filter(|(_, e)| e.kind == kind && granted(e)).collect();
    match found[..] {
        [] => Ok(None),
        [(n, e)] => Ok(Some((n.as_str(), e))),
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

pub fn mark_broken(path: &Path, name: &str, broken: Broken) -> Result<()> {
    update(path, |h| {
        if let Some(e) = h.get_mut(name)
            && e.broken.is_none()
        {
            e.broken = Some(broken);
        }
        Ok(())
    })
}

pub fn set_expires_at(path: &Path, name: &str, at: u64) -> Result<()> {
    update(path, |h| {
        if let Some(e) = h.get_mut(name) {
            e.expires_at = Some(crate::inbox::rfc3339(at));
        }
        Ok(())
    })
}

pub fn clear_broken(path: &Path, name: &str) -> Result<()> {
    update(path, |h| {
        if let Some(e) = h.get_mut(name) {
            e.broken = None;
        }
        Ok(())
    })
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
    fn resolve_takes_the_named_entry_else_the_one_granted() {
        let mut work = Entry::new("sentry", Some(vec!["work".into()]));
        work.approve(Version::of(&sentry()));
        let home = Home::from([
            ("sentry-work".to_string(), work),
            ("sentry-oss".to_string(), Entry::new("sentry", Some(vec!["oss".into()]))),
            ("gh".to_string(), Entry::new("github", None)),
        ]);
        let name = |r: Result<Option<(&str, &Entry)>>| r.unwrap().map(|(n, _)| n.to_string());
        assert_eq!(name(resolve(&home, "sentry", None, Some("work"))), Some("sentry-work".into()));
        assert_eq!(name(resolve(&home, "sentry", None, Some("home"))), None);
        assert_eq!(name(resolve(&home, "sentry", None, None)), None);
        assert_eq!(name(resolve(&home, "github", None, None)), Some("gh".into()));
        assert_eq!(name(resolve(&home, "sentry", Some("sentry-oss"), Some("work"))), Some("sentry-oss".into()));
        assert_eq!(name(resolve(&home, "sentry", Some("nope"), None)), None);
        let err = resolve(&home, "sentry", Some("gh"), None).unwrap_err().to_string();
        assert!(err.contains("a `github` credential"), "{err}");

        let mut both = home.clone();
        both.get_mut("sentry-oss").unwrap().profiles = None;
        let err = resolve(&both, "sentry", None, Some("work")).unwrap_err().to_string();
        assert!(err.contains("`sentry-oss`, `sentry-work`") && err.contains("access.sentry.credential"), "{err}");
    }

    #[test]
    fn broken_is_marked_once_and_cleared() {
        let dir = std::env::temp_dir().join(format!("dsv-cred-home-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        update(&p, |h| Ok(h.insert("s".into(), Entry::new("sentry", None)))).unwrap();
        let broken = |reason: &str| Broken { at: "2026-11-21T10:00:00Z".into(), reason: reason.into() };
        mark_broken(&p, "s", broken("refused")).unwrap();
        mark_broken(&p, "s", broken("later")).unwrap();
        mark_broken(&p, "nope", broken("x")).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("[s.broken]\nat = \"2026-11-21T10:00:00Z\"\nreason = \"refused\"\n"), "{text}");
        assert_eq!(load(&p).unwrap()["s"].broken, Some(broken("refused")));
        clear_broken(&p, "s").unwrap();
        assert_eq!(load(&p).unwrap()["s"].broken, None);
        set_expires_at(&p, "s", 1_800_000_000).unwrap();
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

        let err = store_login(&dir, "claude", &record("t0"), builtin(Expect::Replace)).unwrap_err().to_string();
        assert!(err.contains("credential `claude` was removed while this login ran"), "{err}");
        assert_eq!(secret("claude"), None);
        assert!(store_login(&dir, "claude", &record("t1"), builtin(Expect::New)).unwrap(), "the built-in recorded");
        let home = load(&path(&dir)).unwrap();
        assert_eq!(home["claude"].profiles, Some(vec!["work".to_string()]));
        assert_eq!(home["claude"].approved[0].version, shipped.version());
        assert_eq!(secret("claude").as_deref(), Some("t1"));

        let err = store_login(&dir, "claude", &record("t2"), builtin(Expect::New)).unwrap_err().to_string();
        assert!(err.contains("was made while this login ran") && err.contains("run the login again"), "{err}");
        assert_eq!(secret("claude").as_deref(), Some("t1"), "never overwritten unconfirmed");
        update(&path(&dir), |h| {
            h.get_mut("claude").unwrap().broken = Some(Broken { at: "2026-11-21T10:00:00Z".into(), reason: "x".into() });
            Ok(())
        })
        .unwrap();
        assert!(!store_login(&dir, "claude", &record("t3"), builtin(Expect::Replace)).unwrap(), "recorded once");
        assert_eq!((secret("claude").as_deref(), load(&path(&dir)).unwrap()["claude"].broken.clone()), (Some("t3"), None));

        update(&path(&dir), |h| Ok(h.insert("s".into(), Entry::new("sentry", None)))).unwrap();
        let err = store_login(&dir, "s", &record("t4"), builtin(Expect::Replace)).unwrap_err().to_string();
        assert!(err.contains("a `sentry` credential, not `anthropic`"), "{err}");
        assert_eq!(secret("s"), None);
        assert!(store_login(&dir, "Bad Name", &record("t5"), builtin(Expect::New)).is_err());

        let mut older = shipped.clone();
        older.pinned.other = crate::credentials::claim::Other::Ask;
        let older = older.canonical();
        for (name, expect) in [("claude", Expect::Replace), ("fresh", Expect::New)] {
            let unshipped = Login { approve: Approve::Builtin(&older), ..builtin(expect) };
            let err = store_login(&dir, name, &record("t6"), unshipped).unwrap_err().to_string();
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
        let err = store_login(&dir, "claude", &record("t1"), replace("a pasted token")).unwrap_err().to_string();
        assert_eq!(
            err,
            "credential `claude` changed while the login request was pending (it held a pasted token, now nothing stored): \
             nothing stored, log in again"
        );
        assert_eq!(secret(), None);
        assert!(!store_login(&dir, "claude", &record("t1"), replace("nothing stored")).unwrap());
        assert_eq!(secret().as_deref(), Some("t1"));
        assert!(!store_login(&dir, "claude", &record("t2"), replace("a pasted token")).unwrap());
        assert_eq!(secret().as_deref(), Some("t2"));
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
