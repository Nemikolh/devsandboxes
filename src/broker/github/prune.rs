//! The read fence's prune (docs/architecture/credentials/broker.md,
//! *GraphQL*): a GraphQL response to a document [`graphql::mark`] marked,
//! with every object of a non-public repository outside the fence, and
//! every object placed by one, replaced by `null`, and the markers gone.
//!
//! An object is decided by its `dsbx__t` ([`schema::class_of`]); one
//! without is pruned unless it's an introspection field's answer on
//! `Query`: every other selection set is marked, so GitHub only sends an
//! unmarked object where the document wasn't. A pruned object isn't
//! walked; a kept one's other values are. `errors` and `extensions` stay
//! as GitHub sent them.
//!
//! [`graphql::mark`]: crate::broker::graphql::mark

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{Map, Value};

use super::schema::{self, Class};

const PREFIX: &str = "dsbx__";
const TYPENAME: &str = "dsbx__t";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pruned {
    pub body: Vec<u8>,
    /// The objects replaced by `null`, not counting what they held.
    pub pruned: usize,
}

/// `body` pruned against the fence's pinned repository ids;
/// `introspection` the `Query` response names left unmarked. `Err` when it
/// isn't a JSON object.
pub fn prune(body: &[u8], fence_ids: &BTreeSet<u64>, introspection: &BTreeSet<String>) -> Result<Pruned, String> {
    let mut v: Value = serde_json::from_slice(body).map_err(|e| format!("a GraphQL response that isn't JSON: {e}"))?;
    let Value::Object(top) = &mut v else {
        return Err("a GraphQL response that isn't a JSON object".into());
    };
    let mut p = Prune { fence_ids, introspection, pruned: 0 };
    if let Some(data) = top.get_mut("data") {
        p.walk(data);
    }
    let body = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
    Ok(Pruned { body, pruned: p.pruned })
}

struct Prune<'a> {
    fence_ids: &'a BTreeSet<u64>,
    introspection: &'a BTreeSet<String>,
    pruned: usize,
}

impl Prune<'_> {
    fn walk(&mut self, v: &mut Value) {
        match v {
            Value::Array(items) => items.iter_mut().for_each(|i| self.walk(i)),
            Value::Object(o) if self.kept(o) => self.children(o),
            Value::Object(_) => {
                *v = Value::Null;
                self.pruned += 1;
            }
            _ => {}
        }
    }

    fn children(&mut self, o: &mut Map<String, Value>) {
        let query = o.get(TYPENAME).and_then(Value::as_str) == Some("Query");
        o.retain(|k, _| !k.starts_with(PREFIX));
        for (k, v) in o.iter_mut() {
            if query && self.introspection.contains(k) && !marked(v) {
                continue;
            }
            self.walk(v);
        }
    }

    fn kept(&self, o: &Map<String, Value>) -> bool {
        let Some(ty) = o.get(TYPENAME).and_then(Value::as_str) else { return false };
        match schema::class_of(ty) {
            Some(Class::Repository) => {
                let id = o.get("dsbx__id").and_then(Value::as_u64);
                id.is_some_and(|id| self.fence_ids.contains(&id))
                    || o.get("dsbx__vis").and_then(Value::as_str) == Some("PUBLIC")
            }
            Some(Class::Owned(path)) => {
                let Some((first, rest)) = path.split_first() else { return false };
                let owners: Vec<&Value> =
                    owner_types(ty).into_iter().filter_map(|y| o.get(&format!("{PREFIX}{y}__{first}"))).collect();
                !owners.is_empty() && owners.iter().all(|v| self.owner_kept(ty, v, rest))
            }
            Some(Class::Free) => true,
            Some(Class::Denied) | None => false,
        }
    }

    /// `v`, a hop of `owned`'s owner key with `rest` of its path still to
    /// follow: its last hop decided as any object is.
    fn owner_kept(&self, owned: &str, v: &Value, rest: &[&str]) -> bool {
        let Value::Object(o) = v else { return false };
        match rest.split_first() {
            None => self.kept(o),
            Some((f, rest)) => o.get(&format!("{PREFIX}{owned}__{f}")).is_some_and(|v| self.owner_kept(owned, v, rest)),
        }
    }
}

/// An object with `dsbx__t`, or a list holding one: never an introspection
/// answer.
fn marked(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key(TYPENAME),
        Value::Array(items) => items.iter().any(marked),
        _ => false,
    }
}

/// `ty` and the interfaces it implements: the types an owner key of an
/// object of `ty` can be written for.
fn owner_types(ty: &str) -> Vec<&str> {
    static IMPLEMENTS: OnceLock<BTreeMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    let map = IMPLEMENTS.get_or_init(|| {
        let mut m: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
        for i in schema::interfaces() {
            for p in schema::possible(i) {
                m.entry(p.as_str()).or_default().push(i);
            }
        }
        m
    });
    let mut out = vec![ty];
    out.extend(map.get(ty).into_iter().flatten().copied());
    out
}

#[cfg(test)]
mod tests;
