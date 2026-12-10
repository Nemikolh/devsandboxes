//! `presence` on REST routes, GraphQL mutations and pushes
//! (docs/architecture/credentials/broker.md, *Presence*):
//! which of a claim's `presence` routes a call is, and the target each
//! names, pure over the request and its body; a push's targets are the
//! refs its receive-pack commands move ([`push`]). An id target is named as the
//! call holds it ([`Named::Release`], [`Named::RefNode`]) and resolved by
//! the home with the credential (`policy`, over [`super::github::Lookup`]),
//! never taken from the sandbox. A ref target (a `git/refs` route's, a
//! `createRef`/`updateRef`/`deleteRef` input) is presence only when the
//! claim's `ref` entries name its full ref for its operation
//! ([`ref_asked`]): tags and ref deletions, whichever route or push moves
//! them. A push's commands are read only on a claim with `ref` entries
//! ([`reads_push`]).

use serde_json::Value as Json;

use super::graphql::{self, Leaf};
use super::receive_pack::Command;
use super::route;
use crate::credentials::claim::{self, Method, Pinned, Presence, RefOp, Route};

pub const MAX_BODY: u64 = 1024 * 1024;

const RELEASE_ID: &str = "{release_id}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Target(String),
    Release,
    RefNode(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub field: String,
    pub named: Named,
    pub ref_op: Option<RefOp>,
}

pub fn ref_asked(claim: &Pinned, name: &str, op: RefOp) -> bool {
    claim.presence.iter().any(|p| match p {
        Presence::Ref { pattern, on } => claim::ref_pattern_matches(pattern, name) && (on.is_empty() || on.contains(&op)),
        Presence::Route { .. } => false,
    })
}

const GIT_REFS: &str = "/git/refs/";

fn ref_op_of_method(method: Method) -> Option<RefOp> {
    match method {
        Method::Post => Some(RefOp::Create),
        Method::Patch => Some(RefOp::Update),
        Method::Delete => Some(RefOp::Delete),
        _ => None,
    }
}

fn ref_op_of_mutation(name: &str) -> Option<RefOp> {
    match name {
        "createRef" => Some(RefOp::Create),
        "updateRef" => Some(RefOp::Update),
        "deleteRef" => Some(RefOp::Delete),
        _ => None,
    }
}

fn path_ref(route_path: &str, path: &str) -> Option<String> {
    let (_, rest) = route_path.split_once(GIT_REFS)?;
    let segs: Option<Vec<String>> = rest
        .split('/')
        .map(|seg| match seg.starts_with('{') {
            true => route::var_value(route_path, path, seg),
            false => Some(seg.to_string()),
        })
        .collect();
    Some(format!("refs/{}", segs?.join("/")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unnamed {
    pub field: String,
    pub why: String,
}

fn http_routes<'a>(claim: &'a Pinned, method: &'a str, path: &'a str) -> impl Iterator<Item = (&'a Route, &'a str)> {
    claim.presence.iter().filter_map(move |p| match p {
        Presence::Route { route, target } if route::is(route, method, path) => Some((route, target.as_str())),
        _ => None,
    })
}

fn body_field(target: &str) -> bool {
    !target.starts_with('{')
}

fn release(route: &Route) -> Option<Method> {
    match route {
        Route::Http { method, path } if path.ends_with("/releases") || path.ends_with("/releases/{release_id}") => {
            Some(*method)
        }
        _ => None,
    }
}

pub fn reads_body(claim: &Pinned, method: &str, path: &str) -> bool {
    http_routes(claim, method, path).any(|(r, t)| body_field(t) || release(r).is_some())
}

const RECEIVE_PACK: &str = "git-receive-pack";

pub const PUSH_FIELD: &str = "commands";

pub fn reads_push(claim: &Pinned, method: &str, path: &str) -> bool {
    method == "POST"
        && route::git_service(method, path) == Some(RECEIVE_PACK)
        && claim.presence.iter().any(|p| matches!(p, Presence::Ref { .. }))
}

pub fn push(commands: &[Command]) -> Vec<Found> {
    let found = |c: &Command| Found { field: PUSH_FIELD.into(), named: Named::Target(c.name.clone()), ref_op: Some(c.op()) };
    commands.iter().map(found).collect()
}

fn draft_exempt(route: &Route, body: Option<&Json>) -> bool {
    let draft = body.and_then(|b| b.get("draft"));
    match release(route) {
        Some(Method::Post) => draft == Some(&Json::Bool(true)),
        Some(Method::Patch) => draft != Some(&Json::Bool(false)),
        _ => false,
    }
}

pub fn http(claim: &Pinned, method: &str, path: &str, body: Option<&Json>) -> Result<Vec<Found>, Unnamed> {
    let mut out = Vec::new();
    for (r, target) in http_routes(claim, method, path) {
        if draft_exempt(r, body) {
            continue;
        }
        let unnamed = |why: &str| Unnamed { field: target.to_string(), why: why.to_string() };
        let Route::Http { method: rm, path: rp } = r else { unreachable!("an HTTP presence route") };
        let ref_op = rp.contains(GIT_REFS.trim_end_matches('/')).then(|| ref_op_of_method(*rm)).flatten();
        let named = if target == RELEASE_ID {
            vec![Named::Release]
        } else if !body_field(target) {
            let value = match ref_op {
                Some(_) => path_ref(rp, path),
                None => route::var_value(rp, path, target),
            };
            vec![Named::Target(value.ok_or_else(|| unnamed("the path holds none"))?)]
        } else {
            let body = body.ok_or_else(|| unnamed("its body wasn't read"))?;
            strings(graphql::json_inputs(body, target), &unnamed)?.into_iter().map(Named::Target).collect()
        };
        for named in named {
            out.push(full_ref(Found { field: target.to_string(), named, ref_op })?);
        }
    }
    Ok(out)
}

pub fn mutation(claim: &Pinned, field: &graphql::Field) -> Result<Vec<Found>, Unnamed> {
    let mut out = Vec::new();
    for p in &claim.presence {
        let Presence::Route { route: Route::GraphqlMutation(name), target } = p else { continue };
        if *name != field.name {
            continue;
        }
        let unnamed = |why: &str| Unnamed { field: target.clone(), why: why.to_string() };
        let last = target.rsplit('.').next().unwrap_or(target).trim_end_matches("[]");
        let ref_op = ref_op_of_mutation(name);
        for s in strings(graphql::inputs(field, target), &unnamed)? {
            let named = if last.ends_with("Id") { Named::RefNode(s) } else { Named::Target(s) };
            out.push(full_ref(Found { field: target.clone(), named, ref_op })?);
        }
    }
    Ok(out)
}

fn full_ref(f: Found) -> Result<Found, Unnamed> {
    match (&f.named, f.ref_op) {
        (Named::Target(s), Some(_)) if !s.starts_with("refs/") => {
            Err(Unnamed { field: f.field, why: format!("`{s}` isn't a full ref (`refs/…`)") })
        }
        _ => Ok(f),
    }
}

fn strings(read: Result<Vec<Leaf>, String>, unnamed: &dyn Fn(&str) -> Unnamed) -> Result<Vec<String>, Unnamed> {
    let leaves = read.map_err(|why| unnamed(&why))?;
    if leaves.is_empty() {
        return Err(unnamed("the call holds none"));
    }
    leaves
        .into_iter()
        .map(|l| match l {
            Leaf::Str(s) if !s.is_empty() => Ok(s),
            Leaf::Str(_) => Err(unnamed("it's empty")),
            Leaf::Int(i) => Err(unnamed(&format!("it holds {i}, not a name"))),
        })
        .collect()
}

#[cfg(test)]
mod tests;
