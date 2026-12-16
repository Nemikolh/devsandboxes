//! The read fence's marker pass (docs/architecture/credentials/broker.md,
//! *GraphQL*): [`mark`] inserts, before each selection set's closing `}`,
//! the markers `broker::github::prune` needs to place its objects against
//! the fence, every other byte of the document as sent.
//!
//! The markers are the contract the prune reads: `dsbx__t: __typename` in
//! every selection set, a `Repository`'s id and visibility, an `Owned`
//! object's owner keys `dsbx__<Y>__<f>` along its path, and for an
//! abstract type the markers of each possible type, in inline fragments. A
//! marker whose path doesn't resolve through the graph is left out, so its
//! object prunes. Each alias names the type it's written for, so markers
//! meeting in one merged selection set never conflict.
//!
//! Refused: a name or alias starting with `dsbx__`, a field or type
//! condition the graph doesn't have, a composite field without a selection
//! set or a leaf with one, a `Ref.compare` whose `headRef` names another
//! fork (`USER:branch`), a `Query.search` whose `query` isn't a string, and
//! whatever [`super::parse`] refuses. Each search query is reported
//! ([`Marked::searches`]) for the fence check; `__schema` and `__type`
//! subtrees are neither walked nor marked ([`Marked::introspection`]).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as Json};

use super::{document, operation, resolve, Kind, OpDef, Parsed, Selection, Value};
use crate::broker::github::schema::{self, Class};

const PREFIX: &str = "dsbx__";
const TYPENAME: &str = "dsbx__t: __typename";
const REPOSITORY: &str = "dsbx__id: databaseId dsbx__vis: visibility";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marked {
    pub query: String,
    pub introspection: BTreeSet<String>,
    pub searches: Vec<String>,
}

pub fn mark(query: &str, variables: &Map<String, Json>) -> Result<Marked, String> {
    let (mut at, introspection, searches) = insertions(query, variables)?;
    at.sort_by_key(|(o, _)| *o);
    let mut out = String::with_capacity(query.len() + at.iter().map(|(_, m)| m.len() + 1).sum::<usize>());
    let mut from = 0;
    for (o, m) in at {
        out.push_str(&query[from..o]);
        out.push(' ');
        out.push_str(&m);
        from = o;
    }
    out.push_str(&query[from..]);
    Ok(Marked { query: out, introspection, searches })
}

type Insertions = Vec<(usize, String)>;

fn insertions(query: &str, vars: &Map<String, Json>) -> Parsed<(Insertions, BTreeSet<String>, Vec<String>)> {
    let doc = document(query).map_err(|e| format!("a GraphQL document that doesn't parse: {e}"))?;
    operation(&doc, None, &Map::new())?;
    let op = &doc.ops[0];
    names(&op.selection)?;
    for f in doc.fragments.values() {
        names(&f.selection)?;
    }
    let root = match op.kind {
        Kind::Mutation => "Mutation",
        _ => "Query",
    };
    let mut m = Markers::new(op, vars);
    let mut at = Vec::new();
    m.set(root, &op.selection, op.close, &mut at)?;
    for f in doc.fragments.values() {
        m.set(known(&f.on)?, &f.selection, f.close, &mut at)?;
    }
    Ok((at, m.introspection, m.searches))
}

fn names(sel: &[Selection]) -> Parsed<()> {
    for s in sel {
        match s {
            Selection::Field { alias, name, selection, .. } => {
                if let Some(n) = alias.iter().chain([name]).find(|n| n.starts_with(PREFIX)) {
                    return Err(format!(
                        "a GraphQL document naming `{n}`: names starting with `{PREFIX}` are the broker's"
                    ));
                }
                names(selection)?;
            }
            Selection::Inline { selection, .. } => names(selection)?,
            Selection::Spread(_) => {}
        }
    }
    Ok(())
}

fn known(ty: &str) -> Parsed<&str> {
    match schema::is_composite(ty) {
        true => Ok(ty),
        false => Err(format!(
            "a type condition `on {ty}`: `{ty}` isn't an object, interface or union of the broker's GitHub schema"
        )),
    }
}

struct Markers<'a> {
    op: &'a OpDef,
    vars: &'a Map<String, Json>,
    extra: BTreeMap<String, String>,
    stack: Vec<String>,
    introspection: BTreeSet<String>,
    searches: Vec<String>,
}

impl<'a> Markers<'a> {
    fn new(op: &'a OpDef, vars: &'a Map<String, Json>) -> Markers<'a> {
        Markers { op, vars, extra: BTreeMap::new(), stack: Vec::new(), introspection: BTreeSet::new(), searches: Vec::new() }
    }

    fn set(&mut self, ty: &str, sel: &[Selection], close: usize, at: &mut Vec<(usize, String)>) -> Parsed<()> {
        for s in sel {
            match s {
                Selection::Field { alias, name, args, selection, close: inner } => {
                    let Some(ft) = schema::field_type(ty, name) else {
                        return Err(format!("`{ty}.{name}` isn't in the broker's GitHub schema"));
                    };
                    if (ty, name.as_str()) == ("Ref", "compare") {
                        self.same_fork(args)?;
                    }
                    if (ty, name.as_str()) == ("Query", "search") {
                        self.search(args)?;
                    }
                    match (schema::is_composite(ft), inner) {
                        (true, Some(c)) => self.set(ft, selection, *c, at)?,
                        (true, None) => return Err(format!("`{ty}.{name}` is a `{ft}`: it needs a selection set")),
                        (false, Some(_)) if matches!((ty, name.as_str()), ("Query", "__schema" | "__type")) => {
                            self.introspection.insert(alias.as_ref().unwrap_or(name).clone());
                        }
                        (false, Some(_)) => return Err(format!("`{ty}.{name}` is a leaf: it takes no selection set")),
                        (false, None) => {}
                    }
                }
                Selection::Inline { on, selection, close } => {
                    let t = match on {
                        Some(t) => known(t)?,
                        None => ty,
                    };
                    self.set(t, selection, *close, at)?;
                }
                Selection::Spread(_) => {}
            }
        }
        at.push((close, self.full(ty)));
        Ok(())
    }

    fn same_fork(&self, args: &[(String, Value)]) -> Parsed<()> {
        let head = args.iter().find(|(n, _)| n == "headRef").map(|(_, v)| resolve(v, self.op, self.vars)).transpose()?;
        match head {
            Some(Value::Str(s)) if !s.contains(':') => Ok(()),
            Some(Value::Str(s)) => Err(format!(
                "a `Ref.compare` with `headRef` `{s}`: a `USER:branch` names another fork of the network, which the repo fence can't place"
            )),
            _ => Err("a `Ref.compare` whose `headRef` isn't a string".into()),
        }
    }

    fn search(&mut self, args: &[(String, Value)]) -> Parsed<()> {
        match args.iter().find(|(n, _)| n == "query").map(|(_, v)| resolve(v, self.op, self.vars)).transpose()? {
            Some(Value::Str(q)) => {
                self.searches.push(q);
                Ok(())
            }
            _ => Err("a `Query.search` whose `query` isn't a string".into()),
        }
    }

    fn full(&mut self, ty: &str) -> String {
        match self.extra(ty) {
            e if e.is_empty() => TYPENAME.to_string(),
            e => format!("{TYPENAME} {e}"),
        }
    }

    fn extra(&mut self, ty: &str) -> String {
        if let Some(e) = self.extra.get(ty) {
            return e.clone();
        }
        if self.stack.iter().any(|t| t == ty) {
            debug_assert!(false, "an owner cycle through `{ty}`");
            return String::new();
        }
        self.stack.push(ty.to_string());
        let e = match schema::is_abstract(ty) {
            true => self.abstract_extra(ty),
            false => match schema::class_of(ty) {
                Some(Class::Repository) => REPOSITORY.to_string(),
                Some(Class::Owned(path)) => self.hop(ty, ty, path).unwrap_or_default(),
                _ => String::new(),
            },
        };
        self.stack.pop();
        self.extra.insert(ty.to_string(), e.clone());
        e
    }

    fn hop(&mut self, owned: &str, cur: &str, path: &[&str]) -> Option<String> {
        let (f, rest) = path.split_first()?;
        let next = schema::field_type(cur, f).filter(|t| schema::is_composite(t))?;
        if schema::takes_required_argument(cur, f) {
            return None;
        }
        let inner = match rest.is_empty() {
            true => self.full(next),
            false => format!("{TYPENAME} {}", self.hop(owned, next, rest)?),
        };
        Some(format!("{PREFIX}{owned}__{f}: {f} {{ {inner} }}"))
    }

    fn abstract_extra(&mut self, ty: &str) -> String {
        let mut need: Vec<&'static str> = Vec::new();
        for x in schema::possible(ty) {
            if !self.extra(x).is_empty() {
                need.push(x);
            }
        }
        let groups: Vec<(&str, &str, Vec<&str>)> = schema::interfaces()
            .filter_map(|i| Some((i, group_field(i)?)))
            .map(|(i, f)| (i, f, need.iter().copied().filter(|x| schema::possible(i).iter().any(|p| p == x)).collect()))
            .collect();
        let mut parts = Vec::new();
        let mut covered: Vec<&str> = Vec::new();
        loop {
            let best = groups
                .iter()
                .map(|(i, f, cover)| (*i, *f, cover.iter().filter(|x| !covered.contains(x)).count()))
                .filter(|(_, _, n)| *n >= 2)
                .max_by(|a, b| a.2.cmp(&b.2).then(b.0.cmp(a.0)));
            let Some((i, f, _)) = best else { break };
            let owner = schema::field_type(i, f).expect("group_field checked it");
            parts.push(format!("... on {i} {{ {PREFIX}{i}__{f}: {f} {{ {} }} }}", self.full(owner)));
            covered.extend(groups.iter().find(|g| g.0 == i).expect("a group").2.iter().copied());
        }
        for x in need.into_iter().filter(|x| !covered.contains(x)) {
            parts.push(format!("... on {x} {{ {} }}", self.extra(x)));
        }
        parts.join(" ")
    }
}

fn group_field(i: &str) -> Option<&'static str> {
    let ps = schema::possible(i);
    let Some(Class::Owned([f])) = ps.first().and_then(|p| schema::class_of(p)) else { return None };
    let all = ps.iter().all(|p| matches!(schema::class_of(p), Some(Class::Owned([g])) if g == f));
    let ok = schema::field_type(i, f).is_some_and(schema::is_composite) && !schema::takes_required_argument(i, f);
    (all && ok).then_some(*f)
}

#[cfg(test)]
mod tests;
