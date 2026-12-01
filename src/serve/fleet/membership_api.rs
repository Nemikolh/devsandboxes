//! The `membership.*` methods (docs/architecture/daemon/fleet.md,
//! *Membership log*; docs/reference/api.md): `membership.get`, `adopt` and
//! `sign` over this host's `membership.json` (`super::membership`). Local
//! only, like `member.*`: no link's trust table admits them
//! (`super::lent::admit`).
//!
//! [`adopt_into`], [`can_sign`] and [`sign_into`] are the pure rules, which
//! `machines.add` also runs over both ends' logs before writing anything
//! (`machines::join::logs`); [`call`] does the I/O. An adopt writes
//! `member.toml`'s `control_plane` from the log it accepted: the only way a
//! control plane is set. [`sync`] is the same store for a pushed log, which
//! may revoke this host.
//!
//! A pending key rotation is settled on that path too ([`settle`]): a log
//! that lists this host under the next key is taken, and the next key is
//! promoted to `member.key` once it's stored.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::identity::{FileKeyStore, KeyStore, PublicKey, Signer, SigningKey};
use super::member::{self, ControlPlane, check_member_name};
use super::membership::{self, Compare, Head, Introduction, Op, Stored, Wire};
use crate::serve::api::{ApiError, parse};

type Answer = Result<Value, ApiError>;

/// A key as `summary` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInfo {
    pub key: PublicKey,
    pub fingerprint: String,
}

/// A held introduction as `summary` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntroInfo {
    pub name: String,
    pub introducer: String,
    /// The introduced key's fingerprint.
    pub fingerprint: String,
}

/// What a stored log says, for reading: all empty (`head` the empty log's)
/// in no fleet's log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub authority: Option<String>,
    pub control_plane: Option<String>,
    pub members: BTreeMap<String, KeyInfo>,
    pub introductions: Vec<IntroInfo>,
    pub head: Head,
}

/// `membership.get`'s answer (and `membership.adopt`'s, after it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipInfo {
    /// The log and the introductions held, as stored; `None` in no fleet's
    /// log.
    pub stored: Option<Wire>,
    pub summary: Summary,
    /// The pending rotation's next key (`member.key.next`), until a log
    /// listing it is taken; `None` when none is pending.
    pub next: Option<KeyInfo>,
}

impl KeyInfo {
    pub fn of(key: &PublicKey) -> KeyInfo {
        KeyInfo { key: *key, fingerprint: key.fingerprint() }
    }
}

impl MembershipInfo {
    pub fn of(stored: Option<&Stored>) -> MembershipInfo {
        let m = stored.and_then(|s| s.log.membership());
        let key_info = KeyInfo::of;
        let summary = Summary {
            authority: m.map(|m| m.authority.0.clone()),
            control_plane: m.map(|m| m.control_plane.clone()),
            members: m.map(|m| m.members.iter().map(|(n, k)| (n.clone(), key_info(k))).collect()).unwrap_or_default(),
            introductions: stored
                .map(|s| {
                    s.introductions
                        .iter()
                        .map(|i| IntroInfo { name: i.name.clone(), introducer: i.introducer.clone(), fingerprint: i.key.fingerprint() })
                        .collect()
                })
                .unwrap_or_default(),
            head: m.map_or(Head::EMPTY, |m| m.head),
        };
        MembershipInfo { stored: stored.filter(|s| s.log.membership().is_some()).map(Stored::to_wire), summary, next: None }
    }

    pub fn verified(&self) -> anyhow::Result<Stored> {
        Stored::from_wire(self.stored.clone().unwrap_or_default())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Own<'a> {
    pub name: &'a str,
    pub key: PublicKey,
    pub next: Option<PublicKey>,
}

impl Own<'_> {
    fn listed(&self, stored: &Stored) -> bool {
        lists(stored, self.name, &self.key) || self.next.is_some_and(|n| lists(stored, self.name, &n))
    }
}

pub fn lists(stored: &Stored, name: &str, key: &PublicKey) -> bool {
    stored.log.membership().is_some_and(|m| m.key_of(name) == Some(*key))
        || stored.introductions.iter().any(|i| i.name == name && i.key == *key)
}

pub fn adopt_into(ours: &Stored, theirs: &Stored, own: &Own) -> Result<Stored, ApiError> {
    take_into(ours, theirs, own, false)
}

pub fn sync_into(ours: &Stored, theirs: &Stored, own: &Own) -> Result<Stored, ApiError> {
    take_into(ours, theirs, own, true)
}

fn take_into(ours: &Stored, theirs: &Stored, own: &Own, revoked_ok: bool) -> Result<Stored, ApiError> {
    if theirs.log.membership().is_none() {
        return Err(ApiError::invalid("no membership log to adopt"));
    }
    let mut next = ours.clone();
    if ours.log.membership().is_none() {
        next.log = theirs.log.clone();
    } else {
        match membership::compare(&ours.log, theirs.log.head()) {
            Compare::Behind => {
                let newer = theirs.log.entries_after(ours.log.head().len).to_vec();
                next.log.extend(newer).map_err(|e| ApiError::denied(format!("{e:#}")))?;
            }
            Compare::Same | Compare::Ahead => {}
            fork @ Compare::Fork { .. } => return Err(ApiError::denied(format!("{fork}: not adopted"))),
        }
    }
    let m = next.log.membership().expect("a log taken or kept").clone();
    m.drop_settled(&mut next.introductions);
    for i in &theirs.introductions {
        if m.settles(i) {
            continue;
        }
        next.introduce(i.clone())
            .map_err(|e| ApiError::denied(format!("introduction of `{}` by `{}`: {e:#}", i.name, i.introducer)))?;
    }
    let revoked_here = revoked_ok && next.log.membership().is_some_and(|m| m.revoked.contains(&own.key));
    if !own.listed(&next) && !revoked_here {
        return Err(ApiError::denied(format!(
            "this membership log doesn't list this host (`{}`, {}): a host takes only a fleet that contains it",
            own.name,
            own.key.fingerprint()
        )));
    }
    Ok(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signs {
    Add,
    Introduction,
    Already,
}

pub fn can_sign(ours: &Stored, own: &Own, name: &str, key: &PublicKey) -> Result<Signs, ApiError> {
    let Some(m) = ours.log.membership() else {
        return Err(ApiError::denied(format!("`{}` is in no fleet's membership log: it lets no one in", own.name)));
    };
    check_member_name(name).map_err(|e| ApiError::invalid(format!("member name `{name}`: {e:#}")))?;
    if m.key_of(name) == Some(*key) || ours.introductions.iter().any(|i| i.name == name && i.key == *key) {
        return Ok(Signs::Already);
    }
    if m.members.contains_key(name) || ours.introductions.iter().any(|i| i.name == name) {
        return Err(ApiError::invalid(format!("`{name}` is already in `{}`'s fleet", m.control_plane)));
    }
    if m.is_member_key(key) || m.revoked.contains(key) || ours.introductions.iter().any(|i| i.key == *key) {
        return Err(ApiError::invalid(format!("key {} is already known to `{}`'s fleet", key.fingerprint(), m.control_plane)));
    }
    if m.authority.0 == own.name && m.is_authority(&own.key) {
        return Ok(Signs::Add);
    }
    if m.key_of(own.name) == Some(own.key) {
        return Ok(Signs::Introduction);
    }
    if let Some(i) = ours.introductions.iter().find(|i| i.name == own.name && i.key == own.key) {
        return Err(ApiError::denied(format!(
            "`{}` is introduced by `{}`, not added by the authority `{}`: a capped member introduces no one",
            own.name, i.introducer, m.authority.0
        )));
    }
    Err(ApiError::denied(format!("`{}` (this key) isn't a member of its fleet's membership log", own.name)))
}

pub fn sign_into(ours: &Stored, own: &Own, signer: &impl Signer, name: &str, key: &PublicKey) -> Result<Stored, ApiError> {
    let signs = can_sign(ours, own, name, key)?;
    let mut next = ours.clone();
    let invalid = |e: anyhow::Error| ApiError::invalid(format!("{e:#}"));
    match signs {
        Signs::Add => {
            next.log.append(Op::Add { name: name.to_string(), key: *key }, own.name, signer).map_err(invalid)?;
        }
        Signs::Introduction => {
            let genesis = next.log.membership().expect("can_sign checked").genesis;
            next.introduce(Introduction::sign(&genesis, name, *key, own.name, signer)).map_err(invalid)?;
        }
        Signs::Already => {}
    }
    Ok(next)
}

pub fn own(member_toml: &Path, hostname: &str) -> Result<(String, SigningKey), ApiError> {
    let (name, key, _) = own_keys(member_toml, hostname)?;
    Ok((name, key))
}

fn own_keys(member_toml: &Path, hostname: &str) -> Result<(String, SigningKey, Option<SigningKey>), ApiError> {
    let m = member::load(member_toml).map_err(ApiError::internal)?.unwrap_or_default();
    let name = m.name_or(hostname).map_err(|e| ApiError::failed(format!("{e:#}")))?;
    let store = FileKeyStore::new(member::key_path(member_toml));
    let Settled { key, next, .. } = settle(&store, &name, load(member_toml)?.as_ref()).map_err(ApiError::internal)?;
    let key = match key {
        Some(key) => key,
        None => store.signing_key().map_err(ApiError::internal)?,
    };
    Ok((name, key, next))
}

#[derive(Debug)]
pub struct Settled {
    pub key: Option<SigningKey>,
    pub next: Option<SigningKey>,
    pub promoted: bool,
}

pub fn settle(store: &FileKeyStore, name: &str, stored: Option<&Stored>) -> anyhow::Result<Settled> {
    let Some(next) = store.pending()? else {
        return Ok(Settled { key: store.load()?, next: None, promoted: false });
    };
    if stored.is_some_and(|s| lists(s, name, &next.public_key())) {
        let promoted = store.promote(&next.public_key())?;
        return Ok(Settled { key: Some(next), next: None, promoted });
    }
    Ok(Settled { key: store.load()?, next: Some(next), promoted: false })
}

pub fn pending_next(member_toml: &Path) -> Result<Option<KeyInfo>, ApiError> {
    let next = FileKeyStore::new(member::key_path(member_toml)).pending().map_err(ApiError::internal)?;
    Ok(next.map(|k| KeyInfo::of(&k.public_key())))
}

pub fn load(member_toml: &Path) -> Result<Option<Stored>, ApiError> {
    membership::load(&membership::path(member_toml)).map_err(ApiError::internal)
}

#[derive(Debug)]
pub struct Taken {
    pub stored: Stored,
    pub control_plane: ControlPlane,
    pub changed: bool,
    pub rotated: bool,
}

pub fn adopt(member_toml: &Path, hostname: &str, theirs: &Stored) -> Result<Taken, ApiError> {
    take(member_toml, hostname, theirs, adopt_into)
}

pub fn sync(member_toml: &Path, hostname: &str, theirs: &Stored) -> Result<Taken, ApiError> {
    take(member_toml, hostname, theirs, sync_into)
}

type Take = fn(&Stored, &Stored, &Own) -> Result<Stored, ApiError>;

fn take(member_toml: &Path, hostname: &str, theirs: &Stored, rule: Take) -> Result<Taken, ApiError> {
    let (name, key, next) = own_keys(member_toml, hostname)?;
    let own = Own { name: &name, key: key.public_key(), next: next.as_ref().map(Signer::public_key) };
    let (after, changed) = membership::update(&membership::path(member_toml), |cur| -> Result<(Stored, bool), ApiError> {
        let next = rule(cur, theirs, &own)?;
        let changed = next != *cur;
        *cur = next;
        Ok((cur.clone(), changed))
    })
    .map_err(ApiError::internal)??;
    let settled = settle(&FileKeyStore::new(member::key_path(member_toml)), &name, Some(&after)).map_err(ApiError::internal)?;
    let control_plane = membership::control_plane_for(after.log.membership().expect("adopted"), &name);
    member::set_fleet(member_toml, Some(&name), &control_plane).map_err(ApiError::internal)?;
    Ok(Taken { stored: after, control_plane, changed, rotated: settled.promoted })
}

pub fn sign(member_toml: &Path, hostname: &str, name: &str, key: &PublicKey) -> Result<Wire, ApiError> {
    let (own_name, signer) = own(member_toml, hostname)?;
    let own = Own { name: &own_name, key: signer.public_key(), next: None };
    let after = membership::update(&membership::path(member_toml), |cur| -> Result<Stored, ApiError> {
        *cur = sign_into(cur, &own, &signer, name, key)?;
        Ok(cur.clone())
    })
    .map_err(ApiError::internal)??;
    Ok(after.to_wire())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignParams {
    name: String,
    key: PublicKey,
}

fn to_value(x: impl Serialize) -> Answer {
    serde_json::to_value(x).map_err(|e| ApiError::internal(e.into()))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Follow {
    pub control_plane: ControlPlane,
    pub rotated: bool,
}

pub fn call(method: &str, params: Value, member_toml: &Path, hostname: &str) -> Option<(Answer, Option<Follow>)> {
    let answer = match method {
        "membership.get" => {
            let info = load(member_toml).and_then(|s| Ok(MembershipInfo { next: pending_next(member_toml)?, ..MembershipInfo::of(s.as_ref()) }));
            (info.and_then(to_value), None)
        }
        "membership.adopt" => {
            let adopted = parse::<Wire>(params)
                .and_then(|w| Stored::from_wire(w).map_err(|e| ApiError::invalid(format!("{e:#}"))))
                .and_then(|theirs| adopt(member_toml, hostname, &theirs))
                .and_then(|t| Ok((MembershipInfo { next: pending_next(member_toml)?, ..MembershipInfo::of(Some(&t.stored)) }, t)));
            match adopted {
                Ok((info, t)) => (to_value(info), Some(Follow { control_plane: t.control_plane, rotated: t.rotated })),
                Err(e) => (Err(e), None),
            }
        }
        "membership.sign" => (parse::<SignParams>(params).and_then(|p| sign(member_toml, hostname, &p.name, &p.key)).and_then(to_value), None),
        _ => return None,
    };
    Some(answer)
}

#[cfg(test)]
pub mod test_support {
    use std::path::Path;

    use super::*;
    use crate::serve::fleet::membership::Log;

    pub fn key_of(member_toml: &Path) -> SigningKey {
        FileKeyStore::new(member::key_path(member_toml)).signing_key().unwrap()
    }

    pub fn fleet(authority: &str, key: &SigningKey, control_plane: &str, members: &[(&str, PublicKey)]) -> Stored {
        let mut log = Log::default();
        log.append(Op::genesis(authority, key.public_key(), control_plane).unwrap(), authority, key).unwrap();
        for (name, k) in members {
            log.append(Op::Add { name: name.to_string(), key: *k }, authority, key).unwrap();
        }
        Stored { log, introductions: vec![] }
    }

    pub fn write(member_toml: &Path, stored: &Stored) {
        membership::update(&membership::path(member_toml), |s| *s = stored.clone()).unwrap();
    }

    pub fn fleet_of(control_plane: &str, members: &[(&str, &Path)]) -> Stored {
        for (name, toml) in members {
            let mut m = member::load(toml).unwrap().unwrap_or_default();
            m.name = name.to_string();
            member::write_for_test(toml, &m);
        }
        let (authority, first) = members[0];
        let added: Vec<(&str, PublicKey)> = members[1..].iter().map(|(n, t)| (*n, key_of(t).public_key())).collect();
        let stored = fleet(authority, &key_of(first), control_plane, &added);
        for (_, toml) in members {
            write(toml, &stored);
        }
        stored
    }

    pub fn read(member_toml: &Path) -> Option<Stored> {
        membership::load(&membership::path(member_toml)).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::test_support::fleet;
    use super::*;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_seed([n; 32])
    }

    fn pk(n: u8) -> PublicKey {
        key(n).public_key()
    }

    fn own(name: &str, n: u8) -> Own<'_> {
        Own { name, key: pk(n), next: None }
    }

    fn three() -> Stored {
        fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", pk(3))])
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-membership-api-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_authority_adds_a_member_introduces_a_capped_one_refuses() {
        let s = three();
        assert_eq!(can_sign(&s, &own("lap", 1), "new", &pk(5)), Ok(Signs::Add));
        let added = sign_into(&s, &own("lap", 1), &key(1), "new", &pk(5)).unwrap();
        assert_eq!(added.log.membership().unwrap().key_of("new"), Some(pk(5)));
        assert_eq!(can_sign(&s, &own("pi", 3), "new", &pk(5)), Ok(Signs::Introduction));
        let introduced = sign_into(&s, &own("pi", 3), &key(3), "new", &pk(5)).unwrap();
        assert_eq!(introduced.log, s.log);
        assert_eq!((introduced.introductions[0].name.as_str(), introduced.introductions[0].introducer.as_str()), ("new", "pi"));
        assert!(lists(&introduced, "new", &pk(5)) && !lists(&introduced, "new", &pk(6)));
        let e = can_sign(&introduced, &own("new", 5), "other", &pk(6)).unwrap_err();
        assert_eq!(e.code, "denied");
        assert!(e.message.contains("introduced by `pi`") && e.message.contains("capped"), "{}", e.message);
        for (name, k) in [("pi", 9), ("x", 3), ("new", 9), ("x", 5)] {
            let e = can_sign(&introduced, &own("lap", 1), name, &pk(k)).unwrap_err();
            assert_eq!(e.code, "invalid", "{name} {k}: {}", e.message);
        }
        assert_eq!(can_sign(&s, &own("lap", 1), "self", &pk(5)).unwrap_err().code, "invalid");
        assert_eq!(can_sign(&added, &own("lap", 1), "new", &pk(5)), Ok(Signs::Already));
        assert_eq!(sign_into(&introduced, &own("pi", 3), &key(3), "new", &pk(5)).unwrap(), introduced);
        assert_eq!(can_sign(&Stored::default(), &own("lap", 1), "new", &pk(5)).unwrap_err().code, "denied");
        assert_eq!(can_sign(&s, &own("pi", 9), "new", &pk(5)).unwrap_err().code, "denied");
        assert_eq!(can_sign(&s, &own("zed", 9), "new", &pk(5)).unwrap_err().code, "denied");
    }

    #[test]
    fn adopt_takes_extends_keeps_or_refuses() {
        let s = three();
        assert_eq!(adopt_into(&Stored::default(), &s, &own("pi", 3)).unwrap(), s);
        let e = adopt_into(&Stored::default(), &s, &own("zed", 9)).unwrap_err();
        assert!(e.code == "denied" && e.message.contains("doesn't list this host"), "{}", e.message);
        assert_eq!(adopt_into(&Stored::default(), &s, &own("pi", 9)).unwrap_err().code, "denied", "its name, another key");
        assert_eq!(adopt_into(&s, &Stored::default(), &own("pi", 3)).unwrap_err().code, "invalid", "nothing to adopt");
        let longer = sign_into(&s, &own("lap", 1), &key(1), "new", &pk(5)).unwrap();
        assert_eq!(adopt_into(&s, &longer, &own("pi", 3)).unwrap(), longer);
        assert_eq!(adopt_into(&longer, &s, &own("pi", 3)).unwrap(), longer);
        assert_eq!(adopt_into(&s, &s, &own("pi", 3)).unwrap(), s);
        let intro = sign_into(&s, &own("pi", 3), &key(3), "new", &pk(5)).unwrap();
        let held = adopt_into(&s, &intro, &own("lap", 1)).unwrap();
        assert_eq!(held.introductions, intro.introductions);
        assert_eq!(adopt_into(&Stored::default(), &intro, &own("new", 5)).unwrap(), intro, "listed as introduced");
        assert_eq!(adopt_into(&longer, &intro, &own("lap", 1)).unwrap(), longer, "added since: settled");
        assert_eq!(adopt_into(&intro, &longer, &own("lap", 1)).unwrap(), longer, "ours settled by theirs");
        let other = fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", pk(3))]);
        let e = adopt_into(&s, &other, &own("pi", 3)).unwrap_err();
        assert!(e.code == "denied" && e.message.contains("another fleet"), "{}", e.message);
        let fork = sign_into(&s, &own("lap", 1), &key(1), "other", &pk(6)).unwrap();
        let e = adopt_into(&longer, &fork, &own("pi", 3)).unwrap_err();
        assert!(e.code == "denied" && e.message.contains("fork"), "{}", e.message);
        let rival = sign_into(&s, &own("box", 2), &key(2), "new", &pk(6)).unwrap();
        let e = adopt_into(&intro, &rival, &own("lap", 1)).unwrap_err();
        assert!(e.code == "denied" && e.message.contains("introduction of `new` by `box`"), "{}", e.message);
    }

    #[test]
    fn a_sync_takes_a_log_revoking_this_host() {
        let s = three();
        let mut revoked = s.clone();
        revoked.log.append(Op::Revoke { name: "pi".into(), key: pk(3) }, "lap", &key(1)).unwrap();
        assert_eq!(sync_into(&s, &revoked, &own("pi", 3)).unwrap(), revoked);
        assert_eq!(adopt_into(&s, &revoked, &own("pi", 3)).unwrap_err().code, "denied");
        assert_eq!(sync_into(&s, &revoked, &own("zed", 9)).unwrap_err().code, "denied");
        assert_eq!(sync_into(&revoked, &s, &own("lap", 1)).unwrap(), revoked, "ahead: ours kept");
        let other = fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", pk(3))]);
        assert!(sync_into(&s, &other, &own("pi", 3)).unwrap_err().message.contains("another fleet"));
    }

    #[test]
    fn a_log_listing_the_next_key_is_taken() {
        let s = three();
        let mut rotated = s.clone();
        let g = s.log.membership().unwrap().genesis;
        let by_old = membership::countersign_rotate(&g, "pi", &pk(9), &key(3));
        rotated.log.append(Op::Rotate { name: "pi".into(), old: pk(3), new: pk(9), by_old }, "lap", &key(1)).unwrap();
        let pending = Own { name: "pi", key: pk(3), next: Some(pk(9)) };
        assert_eq!(adopt_into(&s, &rotated, &pending).unwrap(), rotated);
        assert_eq!(adopt_into(&Stored::default(), &rotated, &pending).unwrap(), rotated);
        assert_eq!(adopt_into(&Stored::default(), &rotated, &own("pi", 3)).unwrap_err().code, "denied", "no next key here");
        let other = Own { name: "pi", key: pk(3), next: Some(pk(8)) };
        assert_eq!(adopt_into(&Stored::default(), &rotated, &other).unwrap_err().code, "denied", "another next key");
        assert_eq!(adopt_into(&Stored::default(), &s, &pending).unwrap(), s);
    }

    #[test]
    fn the_adopt_path_promotes_the_next_key() {
        let dir = scratch("promote");
        let member_toml = dir.join("member.toml");
        member::write_for_test(&member_toml, &member::Member { name: "pi".into(), ..Default::default() });
        let mine = test_support::key_of(&member_toml);
        let store = FileKeyStore::new(member::key_path(&member_toml));
        let s = fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", mine.public_key())]);
        test_support::write(&member_toml, &s);
        let next = store.next_key().unwrap();
        let call = |m: &str, p: Value| super::call(m, p, &member_toml, "host").unwrap().0.unwrap();
        let got = call("membership.get", Value::Null);
        assert_eq!(got["next"], json!({"key": next.public_key(), "fingerprint": next.public_key().fingerprint()}));
        assert_eq!(call("membership.adopt", serde_json::to_value(s.to_wire()).unwrap())["next"]["key"], json!(next.public_key()));
        assert_eq!(super::own(&member_toml, "host").unwrap().1.public_key(), mine.public_key());

        let mut rotated = s.clone();
        let g = s.log.membership().unwrap().genesis;
        let by_old = membership::countersign_rotate(&g, "pi", &next.public_key(), &mine);
        rotated.log.append(Op::Rotate { name: "pi".into(), old: mine.public_key(), new: next.public_key(), by_old }, "lap", &key(1)).unwrap();
        let (got, follow) = super::call("membership.adopt", serde_json::to_value(rotated.to_wire()).unwrap(), &member_toml, "host").unwrap();
        assert_eq!(got.unwrap()["next"], Value::Null);
        assert!(follow.unwrap().rotated, "the daemon ends its links");
        assert_eq!(store.load().unwrap().unwrap().public_key(), next.public_key(), "promoted");
        assert!(!store.next_path().exists());
        assert_eq!(super::own(&member_toml, "host").unwrap().1.public_key(), next.public_key());
        let (_, follow) = super::call("membership.adopt", serde_json::to_value(rotated.to_wire()).unwrap(), &member_toml, "host").unwrap();
        assert!(!follow.unwrap().rotated);
        assert_eq!(store.load().unwrap().unwrap().public_key(), next.public_key());

        let later = store.next_key().unwrap();
        let mut again = rotated.clone();
        let by_old = membership::countersign_rotate(&g, "pi", &later.public_key(), &next);
        again.log.append(Op::Rotate { name: "pi".into(), old: next.public_key(), new: later.public_key(), by_old }, "lap", &key(1)).unwrap();
        test_support::write(&member_toml, &again);
        assert_eq!(super::own(&member_toml, "host").unwrap().1.public_key(), later.public_key());
        assert!(!store.next_path().exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_calls_go_through_the_files() {
        let dir = scratch("calls");
        let member_toml = dir.join("member.toml");
        member::write_for_test(&member_toml, &member::Member { name: "pi".into(), ..Default::default() });
        let mine = test_support::key_of(&member_toml);
        let call = |m: &str, p: Value| super::call(m, p, &member_toml, "host").unwrap();
        let (got, control_plane) = call("membership.get", Value::Null);
        assert_eq!(control_plane, None);
        let head = serde_json::to_value(Head::EMPTY).unwrap();
        assert_eq!(got.unwrap(), json!({"stored": null, "summary": {"authority": null, "control_plane": null, "members": {}, "introductions": [], "head": head}, "next": null}));
        let (e, _) = call("membership.sign", json!({"name": "new", "key": pk(5)}));
        assert_eq!(e.unwrap_err().code, "denied", "in no fleet");

        let s = fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", mine.public_key())]);
        let (got, control_plane) = call("membership.adopt", serde_json::to_value(s.to_wire()).unwrap());
        let got = got.unwrap();
        assert_eq!(control_plane, Some(Follow { control_plane: ControlPlane::Other("box".into()), rotated: false }));
        assert_eq!((&got["summary"]["authority"], &got["summary"]["control_plane"]), (&json!("lap"), &json!("box")));
        assert_eq!(got["summary"]["members"]["pi"]["fingerprint"], mine.public_key().fingerprint());
        assert_eq!(test_support::read(&member_toml).unwrap(), s);
        assert_eq!(member::load(&member_toml).unwrap().unwrap().control_plane(), ControlPlane::Other("box".into()));
        assert_eq!(call("membership.get", Value::Null).0.unwrap(), got);

        let (signed, _) = call("membership.sign", json!({"name": "new", "key": pk(5)}));
        let signed: Wire = serde_json::from_value(signed.unwrap()).unwrap();
        assert_eq!((signed.introductions.len(), signed.introductions[0].introducer.as_str()), (1, "pi"));
        assert_eq!(test_support::read(&member_toml).unwrap().to_wire(), signed);
        let (again, _) = call("membership.sign", json!({"name": "new", "key": pk(5)}));
        assert_eq!(serde_json::from_value::<Wire>(again.unwrap()).unwrap(), signed, "already introduced: unchanged");
        let (e, _) = call("membership.sign", json!({"name": "new", "key": pk(6)}));
        assert_eq!(e.unwrap_err().code, "invalid", "the name under another key");

        let other = fleet("lap", &key(1), "box", &[("box", pk(2)), ("pi", mine.public_key())]);
        let (e, control_plane) = call("membership.adopt", serde_json::to_value(other.to_wire()).unwrap());
        assert_eq!((e.unwrap_err().code, control_plane), ("denied", None));
        let without = fleet("lap", &key(1), "lap", &[]);
        assert_eq!(call("membership.adopt", serde_json::to_value(without.to_wire()).unwrap()).0.unwrap_err().code, "denied");
        let mut bad = serde_json::to_value(s.to_wire()).unwrap();
        bad["entries"][1]["name"] = json!("bix");
        assert_eq!(call("membership.adopt", bad).0.unwrap_err().code, "invalid");
        assert_eq!(call("membership.adopt", json!({"entries": [], "later": 1})).0.unwrap_err().code, "invalid");
        assert_eq!(test_support::read(&member_toml).unwrap().to_wire(), signed, "unchanged");
        assert!(super::call("membership.nope", Value::Null, &member_toml, "host").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wire_matches_the_typings() {
        use crate::serve::dts::{assert_matches, prop_type};
        let s = sign_into(&three(), &own("pi", 3), &key(3), "new", &pk(5)).unwrap();
        let info = serde_json::to_value(MembershipInfo::of(Some(&s))).unwrap();
        assert_matches("MembershipInfo", &info);
        assert_matches("MembershipSummary", &info["summary"]);
        assert_matches("MembershipKey", &info["summary"]["members"]["pi"]);
        assert_matches("MembershipIntroduced", &info["summary"]["introductions"][0]);
        assert_matches("MembershipHead", &info["summary"]["head"]);
        assert_matches("MembershipStored", &info["stored"]);
        assert_matches("MembershipIntroduction", &info["stored"]["introductions"][0]);
        assert_matches("MembershipStatement", &info["stored"]["introductions"][0]["statement"]);
        for e in info["stored"]["entries"].as_array().unwrap() {
            let ty = match e["op"].as_str().unwrap() {
                "genesis" => "MembershipGenesis",
                _ => "MembershipAdd",
            };
            assert_matches(ty, e);
        }
        for (method, result) in [("membership.get", "MembershipInfo"), ("membership.adopt", "MembershipInfo"), ("membership.sign", "MembershipStored")] {
            let ty = prop_type("ApiMethods", method).unwrap_or_else(|| panic!("ApiMethods lacks `{method}`"));
            assert!(ty.contains(&format!("result: {result} ")), "{method}: {ty}");
        }
    }
}
