//! The read fence's scrub of REST answers (docs/architecture/credentials/broker.md,
//! *REST answers*): a fenced claim's JSON answer from `api.github.com`
//! with every object of a non-public repository outside the fence, and
//! every object owned by one, replaced by `null`. A route naming an
//! in-fence repo still answers other repositories' objects: a timeline's
//! cross-referencing issues, a private fork's `head.repo`, a repo's
//! `parent`.
//!
//! A repository object is any object with a string `full_name`, a boolean
//! `private` and an integer `id`: kept by a pinned id or when public
//! ([`lists::public`]). Any other object is owned by the repository its
//! `repository` holds, or its `repository_url` names, looked up
//! ([`super::Lookup::visibility`]) once per answer for every distinct name
//! in it; kept by a pinned id or `PUBLIC`, a name unresolved or a URL that
//! isn't GitHub's API spelling of a repository meaning `null`. A nulled
//! object isn't walked; a kept one's values are.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::lists::{self, Visible};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scrubbed {
    /// `body` as sent when nothing was nulled.
    pub body: Vec<u8>,
    /// The objects replaced by `null`, not counting what they held.
    pub nulled: usize,
}

/// `body` scrubbed against the fence's pinned repository ids. `Err` when
/// it isn't JSON.
pub fn scrub(
    body: &[u8],
    ids: &BTreeSet<u64>,
    visibility: &dyn Fn(&[String]) -> BTreeMap<String, Visible>,
) -> Result<Scrubbed, String> {
    let mut v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    let mut names = BTreeSet::new();
    urls(&v, &mut names);
    let seen = match names.is_empty() {
        true => BTreeMap::new(),
        false => visibility(&names.into_iter().collect::<Vec<_>>()),
    };
    let mut s = Scrub { ids, seen: &seen, nulled: 0 };
    s.walk(&mut v);
    if s.nulled == 0 {
        return Ok(Scrubbed { body: body.to_vec(), nulled: 0 });
    }
    let nulled = s.nulled;
    let body = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
    Ok(Scrubbed { body, nulled })
}

fn urls(v: &Value, names: &mut BTreeSet<String>) {
    match v {
        Value::Array(items) => items.iter().for_each(|i| urls(i, names)),
        Value::Object(o) => {
            if let Some(name) = o.get("repository_url").and_then(Value::as_str).and_then(lists::url_name) {
                names.insert(name);
            }
            o.values().for_each(|v| urls(v, names));
        }
        _ => {}
    }
}

struct Scrub<'a> {
    ids: &'a BTreeSet<u64>,
    seen: &'a BTreeMap<String, Visible>,
    nulled: usize,
}

impl Scrub<'_> {
    fn walk(&mut self, v: &mut Value) {
        if matches!(v, Value::Object(_)) && !self.kept(v) {
            *v = Value::Null;
            self.nulled += 1;
            return;
        }
        match v {
            Value::Array(items) => items.iter_mut().for_each(|i| self.walk(i)),
            Value::Object(o) => o.values_mut().for_each(|v| self.walk(v)),
            _ => {}
        }
    }

    fn kept(&self, v: &Value) -> bool {
        let Value::Object(o) = v else { return true };
        if is_repository(o) {
            return self.repository_kept(v);
        }
        if let Some(r) = o.get("repository").filter(|r| r.as_object().is_some_and(is_repository))
            && !self.repository_kept(r)
        {
            return false;
        }
        match o.get("repository_url") {
            None => true,
            Some(url) => url
                .as_str()
                .and_then(lists::url_name)
                .and_then(|name| self.seen.get(&name))
                .is_some_and(|v| v.public || self.ids.contains(&v.id)),
        }
    }

    fn repository_kept(&self, r: &Value) -> bool {
        r.get("id").and_then(Value::as_u64).is_some_and(|id| self.ids.contains(&id)) || lists::public(r)
    }
}

fn is_repository(o: &Map<String, Value>) -> bool {
    o.get("full_name").is_some_and(Value::is_string)
        && o.get("private").is_some_and(Value::is_boolean)
        && o.get("id").is_some_and(|id| id.is_u64() || id.is_i64())
}

#[cfg(test)]
mod tests;
