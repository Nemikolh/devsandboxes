//! The read fence's REST lists (docs/architecture/credentials/broker.md,
//! *REST lists*): the answer of a fenced claim's repo-less `GET` that lists
//! objects of any repository ([`LISTS`]) keeps an item only when its
//! repository is in the fence (a pinned id, else an entry's name) or public;
//! the others are removed, `total_count` left as GitHub sent it.
//!
//! An item whose repository field is missing or doesn't read is removed.
//! `/search/issues` items name their repository only by `repository_url`,
//! and a received event's `public` is the repository's visibility when it
//! happened, so the home looks up every repository of those two, entries
//! included ([`super::Lookup::visibility`], [`fetch_visibility`]): one
//! GraphQL call per answer, kept by a pinned id or `PUBLIC`, unresolved
//! meaning removed. A name is never enough: another repository may hold an
//! entry's old name. An entry whose pin didn't resolve has no id, so its
//! private issues are removed (fail closed).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{Transport, Via};
use crate::credentials::claim::Route;
use crate::credentials::fence;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    /// `{"items": [repository]}`.
    SearchRepositories,
    /// `{"items": [{"repository": repository}]}`.
    SearchItems,
    /// `{"items": [{"repository_url": url}]}`.
    SearchIssues,
    /// `[{"repository": repository}]`.
    Notifications,
    /// `[{"repo": {"id", "name"}}]`.
    ReceivedEvents,
}

impl List {
    /// A `/search/*` route's, its `q` checked by [`super::search::scoped`].
    pub fn is_search(self) -> bool {
        matches!(self, List::SearchRepositories | List::SearchItems | List::SearchIssues)
    }
}

pub const LISTS: &[(&str, List)] = &[
    ("GET /search/repositories", List::SearchRepositories),
    ("GET /search/code", List::SearchItems),
    ("GET /search/commits", List::SearchItems),
    ("GET /search/issues", List::SearchIssues),
    ("GET /notifications", List::Notifications),
    ("GET /users/{user}/received_events", List::ReceivedEvents),
];

/// The repo-less `GET` routes whose answers hold no repository's data, so
/// they pass whole. Only the completeness test reads it.
#[cfg(test)]
pub const NO_REPO_DATA: &[(&[&str], &str)] = &[
    (&["GET /", "GET /rate_limit", "GET /meta"], "the API's index, rate limits and addresses"),
    (&["GET /user", "GET /users/{user}"], "a profile: repository counts at most"),
    (
        &["GET /licenses", "GET /licenses/{license}", "GET /gitignore/templates", "GET /gitignore/templates/{template}"],
        "GitHub's own public catalogs",
    ),
    (&["GET /gists/{gist_id}"], "a gist is in no repository"),
];

/// GitHub's own spelling of a repository's API URL in a search answer.
const REPO_URL: &str = "https://api.github.com/repos/";
/// Aliases per visibility call: a search or events page holds at most 100
/// items.
pub const MAX_BATCH: usize = 100;

pub fn list_of(route: &Route) -> Option<List> {
    let r = route.to_string();
    LISTS.iter().find(|(l, _)| *l == r).map(|(_, list)| *list)
}

/// A repository outside the fence as the visibility lookup answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Visible {
    pub id: u64,
    pub public: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filtered {
    pub body: Vec<u8>,
    pub removed: usize,
}

/// What an item names its repository by.
enum Named {
    Repo { id: Option<u64>, name: String, public: bool },
    /// A normalized `owner/name`, its visibility unknown; `id`, when the
    /// item gives one, must be the lookup's.
    Lookup { name: String, id: Option<u64> },
}

/// `body` cut to the fence: `ids` its pinned repository ids, `names` its
/// entries. `visibility` is asked once, for the distinct names items give
/// without a visibility, and only when there are some. `Err` when the
/// body isn't the list `list` answers.
pub fn filter(
    list: List,
    body: &[u8],
    ids: &BTreeSet<u64>,
    names: &BTreeSet<String>,
    visibility: &dyn Fn(&[String]) -> BTreeMap<String, Visible>,
) -> Result<Filtered, String> {
    let mut doc: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    let items = match (list, &mut doc) {
        (List::Notifications | List::ReceivedEvents, Value::Array(items)) => items,
        (List::Notifications | List::ReceivedEvents, _) => return Err("not a JSON array".into()),
        (_, Value::Object(o)) => match o.get_mut("items") {
            Some(Value::Array(items)) => items,
            _ => return Err("no `items` array".into()),
        },
        _ => return Err("not a JSON object".into()),
    };
    let named: Vec<Option<Named>> = items.iter().map(|i| named(list, i)).collect();
    let asked: BTreeSet<&String> = named
        .iter()
        .filter_map(|n| match n {
            Some(Named::Lookup { name, .. }) => Some(name),
            _ => None,
        })
        .collect();
    let seen = match asked.is_empty() {
        true => BTreeMap::new(),
        false => visibility(&asked.into_iter().cloned().collect::<Vec<_>>()),
    };
    let mut keep = named.iter().map(|n| match n {
        None => false,
        // An id is matched against the pins only: whoever takes an entry's
        // old name isn't the pinned repository.
        Some(Named::Repo { id: Some(id), public, .. }) => *public || ids.contains(id),
        Some(Named::Repo { id: None, name, public }) => *public || names.contains(name),
        // An id other than the lookup's: the name is now another repository's.
        Some(Named::Lookup { name, id }) => seen
            .get(name)
            .is_some_and(|v| id.is_none_or(|id| id == v.id) && (v.public || ids.contains(&v.id))),
    });
    let before = items.len();
    items.retain(|_| keep.next().unwrap_or(false));
    let removed = before - items.len();
    let body = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    Ok(Filtered { body, removed })
}

fn named(list: List, item: &Value) -> Option<Named> {
    match list {
        List::SearchRepositories => repository(item),
        List::SearchItems | List::Notifications => repository(item.get("repository")?),
        List::SearchIssues => Some(Named::Lookup { name: url_name(item.get("repository_url")?.as_str()?)?, id: None }),
        List::ReceivedEvents => {
            let repo = item.get("repo")?;
            let name = full_name(repo.get("name")?.as_str()?)?;
            Some(Named::Lookup { name, id: repo.get("id").and_then(Value::as_u64) })
        }
    }
}

fn repository(r: &Value) -> Option<Named> {
    let name = full_name(r.get("full_name")?.as_str()?)?;
    Some(Named::Repo { id: r.get("id").and_then(Value::as_u64), name, public: public(r) })
}

/// A REST repository: public only when GitHub says both `private: false`
/// and, if it says one, visibility `public` (an internal one is neither).
pub(super) fn public(r: &Value) -> bool {
    r.get("private") == Some(&Value::Bool(false))
        && r.get("visibility").is_none_or(|v| v.as_str().is_some_and(|v| v.eq_ignore_ascii_case("public")))
}

/// The normalized `owner/name` of a `repository_url`; `None` for any other
/// URL.
pub(super) fn url_name(url: &str) -> Option<String> {
    full_name(url.strip_prefix(REPO_URL)?)
}

fn full_name(s: &str) -> Option<String> {
    let (owner, repo) = s.split_once('/')?;
    fence::normalize(owner, repo)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Found(Visible),
    /// `null`: no such repository for this credential.
    Missing,
    Failed,
}

/// One aliased `repository(owner:, name:) { databaseId visibility }` per
/// name of `repos` (at most [`MAX_BATCH`]), in one credentialed GraphQL
/// call; a name [`fence::normalize`] doesn't read is answered `Missing`
/// unasked, so nothing but `[A-Za-z0-9._-]` reaches the document.
pub fn fetch_visibility(t: &dyn Transport, via: &Via<'_>, repos: &[String]) -> Vec<(String, Seen)> {
    let repos = &repos[..repos.len().min(MAX_BATCH)];
    let valid: Vec<(&String, String, String)> = repos
        .iter()
        .filter_map(|r| {
            let (o, n) = r.split_once('/')?;
            fence::normalize(o, n)?;
            Some((r, o.to_string(), n.to_string()))
        })
        .collect();
    let mut out: Vec<(String, Seen)> =
        repos.iter().filter(|r| !valid.iter().any(|(v, _, _)| v == r)).map(|r| (r.clone(), Seen::Missing)).collect();
    if valid.is_empty() {
        return out;
    }
    let fields: Vec<String> = valid
        .iter()
        .enumerate()
        .map(|(i, (_, o, n))| format!("r{i}:repository(owner:\"{o}\",name:\"{n}\"){{databaseId visibility}}"))
        .collect();
    let query = format!("query{{{}}}", fields.join(" "));
    let body = serde_json::json!({ "query": query }).to_string();
    let answer = t.call(via, "POST", "/graphql", Some(body.as_bytes())).ok().filter(|a| a.status == 200);
    let seen = parse_visibility(answer.as_ref().map(|a| a.body.as_slice()), valid.len());
    out.extend(valid.into_iter().map(|(r, _, _)| r.clone()).zip(seen));
    out
}

/// `n` aliases' answers, in order; no `data` object: every one `Failed`.
pub fn parse_visibility(body: Option<&[u8]>, n: usize) -> Vec<Seen> {
    let v: Option<Value> = body.and_then(|b| serde_json::from_slice(b).ok());
    let Some(data) = v.as_ref().and_then(|v| v.get("data")).and_then(Value::as_object) else {
        return vec![Seen::Failed; n];
    };
    (0..n)
        .map(|i| match data.get(&format!("r{i}")) {
            Some(Value::Null) => Seen::Missing,
            Some(r) => {
                let id = r.get("databaseId").and_then(Value::as_u64);
                let vis = r.get("visibility").and_then(Value::as_str);
                match id.zip(vis) {
                    Some((id, vis)) => Seen::Found(Visible { id, public: vis == "PUBLIC" }),
                    None => Seen::Failed,
                }
            }
            None => Seen::Failed,
        })
        .collect()
}

#[cfg(test)]
mod tests;
