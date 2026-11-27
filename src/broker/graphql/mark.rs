//! The read fence's marker pass (docs/architecture/credentials/broker.md,
//! *GraphQL*): [`mark`] rewrites a GraphQL document so every selection
//! set also selects what the prune needs to place its objects against the
//! fence, inserting marker text before each closing `}` and leaving every
//! other byte as sent.
//!
//! The contract the prune reads, for each selection set of type `T`
//! (object or abstract, the roots included):
//!
//! - `dsbx__t: __typename`, always;
//! - `T` = `Repository`: `dsbx__id: databaseId dsbx__vis: visibility`;
//! - `T` an object of class `Owned([f1, …, fn])`: one owner key
//!   `dsbx__T__f1: f1 { … }`, each hop `dsbx__t` plus `dsbx__T__f(i+1)`,
//!   the last hop's selection the full marker set of `fn`'s type, so an
//!   owner (an `Owned` one, an interface or union) is marked by the same
//!   rule;
//! - `T` abstract: for each possible object type `X` needing more than
//!   `dsbx__t`, `... on X { <X's markers but dsbx__t> }`; or, where an
//!   interface `I` has a field `f` and all its possible types are
//!   `Owned([f])`, one `... on I { dsbx__I__f: f { … } }` for the ones it
//!   covers.
//!
//! So an object of `Owned(path)` type `X` holds owner keys
//! `dsbx__<Y>__<path[0]>`, `Y` being `X` or an interface `X` implements,
//! and none for another field. The prune keeps it when at least one is
//! present and every one present holds a kept owner. A marker whose path
//! doesn't resolve through the graph is left out, so its object prunes.
//!
//! The alias names the type it's written for because GraphQL refuses two
//! fields of one response name with different return types, nullability
//! included, even across fragments on different types, and the graph
//! dropped nullability: only a type's own marker, always the same text,
//! may meet itself in a merged selection set.
//!
//! Refused: a name or alias starting with `dsbx__`, a field the graph
//! doesn't have on its parent type, a type condition naming no composite
//! type of the graph, a composite field without a selection set, a leaf
//! with one; a `Ref.compare` whose `headRef`, literal or through
//! `variables`, isn't a string or holds a `:` (`USER:branch` names another
//! fork of the network, its commits placed through the in-fence
//! `baseTarget`); a `Query.search` whose `query`, literal or through
//! `variables`, isn't a string; and whatever [`super::parse`] refuses of
//! the document. Each `Query.search` query is reported
//! ([`Marked::searches`]): one not scoped to the fence is refused once the
//! fence is known.
//! `Query.__schema` and `Query.__type` subtrees are GitHub's public schema:
//! neither walked nor marked; their response names are reported
//! ([`Marked::introspection`]) so the prune keeps them unmarked.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as Json};

use super::{document, operation, resolve, Kind, OpDef, Parsed, Selection, Value};
use crate::broker::github::schema::{self, Class};

/// What every response name the broker adds starts with.
const PREFIX: &str = "dsbx__";
const TYPENAME: &str = "dsbx__t: __typename";
const REPOSITORY: &str = "dsbx__id: databaseId dsbx__vis: visibility";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marked {
    /// The document with the markers inserted.
    pub query: String,
    /// The response names (alias, else name) of the `__schema` and `__type`
    /// fields selected on `Query`, anywhere in the document.
    pub introspection: BTreeSet<String>,
    /// Every `Query.search` field's `query` argument, resolved.
    pub searches: Vec<String>,
}

/// `query` with the markers inserted, or why it's refused; `variables` are
/// the request's.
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

/// Each selection set's closing offset with its marker text.
type Insertions = Vec<(usize, String)>;

/// The document's [`Insertions`], its introspection response names and
/// its searches.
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
    // A fragment's markers depend only on its type condition, wherever
    // it's spread.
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
    /// The operation and request variables a field's arguments resolve by.
    op: &'a OpDef,
    vars: &'a Map<String, Json>,
    /// Each type's markers but `dsbx__t`.
    extra: BTreeMap<String, String>,
    /// The types whose markers are being written, to cut an owner cycle.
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

    /// `Ref.compare`'s `headRef` names a ref of the compared repository.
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
            // The schema tests rule a cycle out; left unmarked, its objects prune.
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

    /// `owned`'s owner key from `cur` along `path`; `None` when the path
    /// doesn't resolve to a field selectable without arguments.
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

/// The field `f` an interface's markers can be written on for all its
/// possible types: each is `Owned([f])` and the interface has `f`, composite
/// and selectable without arguments.
fn group_field(i: &str) -> Option<&'static str> {
    let ps = schema::possible(i);
    let Some(Class::Owned([f])) = ps.first().and_then(|p| schema::class_of(p)) else { return None };
    let all = ps.iter().all(|p| matches!(schema::class_of(p), Some(Class::Owned([g])) if g == f));
    let ok = schema::field_type(i, f).is_some_and(schema::is_composite) && !schema::takes_required_argument(i, f);
    (all && ok).then_some(*f)
}

#[cfg(test)]
mod tests;
