//! The GitHub repo fence resolved to repository ids and node ids at the home
//! (docs/architecture/credentials/fence.md#ids).
//!
//! Each fence entry is pinned to the repository it named the first time
//! the home resolved it (`State::github_ids`): `GET /repos/{owner}/{repo}`
//! with the credential, a rename's 301 followed once and only on
//! `api.github.com`. From then on the entry stands for that id: a renamed
//! repo matches by its old and its current name, a call naming the old one
//! goes to the current one, `/repositories/{id}` and repository node ids
//! match the pins, and whoever re-registers the old name gets nothing.
//!
//! [`Fence`] is the placement, pure over a [`Lookup`]; [`Live`] is the
//! lookup `serve` runs, cached per credential ([`Cache`]) over a
//! [`Transport`] ([`Https`]: the broker's upstream client, redirects off).
//!
//! [`Lookup::visibility`] is the one lookup of names outside the fence: what
//! it reads (an id and a visibility) only decides whether an item is removed,
//! an object nulled or a search credentialed, and never reaches the tool.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Mutex;

use serde::Deserialize;

use super::head::Header;
use super::route;
use super::upstream::{self, Body, Request, Upstream};
use crate::credentials::fence;
use crate::credentials::store::Secret;
use crate::state::{GithubPin, State};

pub const API: &str = "api.github.com";

pub const TTL: u64 = 3600;
pub const MISSING_TTL: u64 = 300;
pub const FAILED_TTL: u64 = 60;
pub const CACHE_CAP: usize = 4096;
const MAX_BODY: u64 = 1024 * 1024;

const NODE_QUERY: &str = "query($id:ID!){node(id:$id){__typename \
    ...on Repository{databaseId id nameWithOwner} \
    ...on RepositoryNode{repository{databaseId id nameWithOwner}} \
    ...on PullRequestReviewThread{repository{databaseId id nameWithOwner}} \
    ...on Ref{repository{databaseId id nameWithOwner}} \
    ...on Release{repository{databaseId id nameWithOwner}} \
    ...on Milestone{repository{databaseId id nameWithOwner}} \
    ...on Label{repository{databaseId id nameWithOwner}} \
    ...on Commit{repository{databaseId id nameWithOwner}}}}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub id: u64,
    pub node_id: String,
    pub full_name: String,
}

impl RepoRef {
    fn new(id: u64, node_id: String, full_name: String) -> Option<RepoRef> {
        let (owner, repo) = full_name.split_once('/')?;
        fence::normalize(owner, repo)?;
        (!node_id.is_empty() && node_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=')))
            .then_some(RepoRef { id, node_id, full_name })
    }

    pub fn name(&self) -> String {
        self.full_name.to_ascii_lowercase()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Via<'a> {
    pub credential: &'a str,
    pub private: bool,
}

pub trait Lookup {
    fn by_name(&self, via: &Via<'_>, repo: &str) -> Option<RepoRef>;
    fn by_id(&self, via: &Via<'_>, id: u64) -> Option<RepoRef>;
    fn node(&self, via: &Via<'_>, node_id: &str) -> Option<RepoRef>;
    fn pin(&self, repo: &str, to: &RepoRef);
    fn release_tag(&self, _via: &Via<'_>, _path: &str) -> Option<String> {
        None
    }
    fn ref_name(&self, _via: &Via<'_>, _node_id: &str) -> Option<String> {
        None
    }
    fn pull_head(&self, _via: &Via<'_>, _node_id: &str) -> Option<Option<u64>> {
        None
    }
    fn parent(&self, _via: &Via<'_>, _repo_id: u64) -> Option<Option<(u64, bool)>> {
        None
    }
    fn visibility(&self, _via: &Via<'_>, _repos: &[String]) -> BTreeMap<String, lists::Visible> {
        BTreeMap::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    In { current: Option<String> },
    Out,
}

pub struct Fence<'a> {
    names: BTreeSet<String>,
    pins: BTreeMap<String, GithubPin>,
    lookup: Option<(&'a dyn Lookup, Via<'a>)>,
}

impl<'a> Fence<'a> {
    pub fn names(&self) -> &BTreeSet<String> {
        &self.names
    }

    pub fn new(
        names: BTreeSet<String>,
        pins: &BTreeMap<String, GithubPin>,
        lookup: Option<(&'a dyn Lookup, Via<'a>)>,
    ) -> Fence<'a> {
        let pins = pins.iter().filter(|(k, _)| names.contains(*k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        Fence { names, pins, lookup }
    }

    fn pin_of(&mut self, entry: &str) -> Option<GithubPin> {
        if let Some(p) = self.pins.get(entry) {
            return Some(p.clone());
        }
        let (lookup, via) = self.lookup?;
        let r = lookup.by_name(&via, entry)?;
        lookup.pin(entry, &r);
        let pin = GithubPin { id: r.id, node_id: r.node_id, pinned_at: crate::state::Instance::now() };
        self.pins.insert(entry.to_string(), pin.clone());
        Some(pin)
    }

    fn current(&mut self, entry: &str) -> Option<RepoRef> {
        let pin = self.pin_of(entry)?;
        let (lookup, via) = self.lookup?;
        lookup.by_id(&via, pin.id).filter(|r| r.id == pin.id)
    }

    pub fn place_name(&mut self, repo: &str) -> Place {
        if self.names.contains(repo) {
            let current = self.current(repo).map(|r| r.full_name).filter(|c| c.to_ascii_lowercase() != repo);
            return Place::In { current };
        }
        let entries: Vec<String> = self.names.iter().cloned().collect();
        for e in entries {
            if self.current(&e).is_some_and(|r| r.name() == repo) {
                return Place::In { current: None };
            }
        }
        Place::Out
    }

    pub fn place_id(&mut self, id: u64) -> bool {
        self.entry_with_id(id).is_some()
    }

    pub fn pinned_ids(&mut self) -> BTreeSet<u64> {
        let entries: Vec<String> = self.names.iter().cloned().collect();
        entries.iter().filter_map(|e| self.pin_of(e)).map(|p| p.id).collect()
    }

    pub fn entry_with_id(&mut self, id: u64) -> Option<String> {
        let entries: Vec<String> = self.names.iter().cloned().collect();
        entries.into_iter().find(|e| self.pin_of(e).is_some_and(|p| p.id == id))
    }

    pub fn place_node(&mut self, node_id: &str) -> Result<RepoRef, Option<RepoRef>> {
        let entries: Vec<String> = self.names.iter().cloned().collect();
        for e in &entries {
            if let Some(p) = self.pin_of(e).filter(|p| p.node_id == node_id) {
                return Ok(RepoRef { id: p.id, node_id: p.node_id, full_name: e.clone() });
            }
        }
        let (lookup, via) = self.lookup.ok_or(None)?;
        let r = lookup.node(&via, node_id).ok_or(None)?;
        match self.place_id(r.id) {
            true => Ok(r),
            false => Err(Some(r)),
        }
    }

    pub fn pull_head(&self, node_id: &str) -> Option<Option<u64>> {
        let (lookup, via) = self.lookup?;
        lookup.pull_head(&via, node_id)
    }

    pub fn parent(&mut self, repo: &str) -> Option<Option<(u64, bool)>> {
        let entry = match self.names.contains(repo) {
            true => repo.to_string(),
            false => {
                let entries: Vec<String> = self.names.iter().cloned().collect();
                entries.into_iter().find(|e| self.current(e).is_some_and(|r| r.name() == repo))?
            }
        };
        let id = self.pin_of(&entry)?.id;
        let (lookup, via) = self.lookup?;
        lookup.parent(&via, id)
    }

    pub fn visibility(&self, repos: &[String]) -> Option<BTreeMap<String, lists::Visible>> {
        let (lookup, via) = self.lookup?;
        Some(lookup.visibility(&via, repos))
    }

    pub fn name_of(&self, id: u64) -> Option<String> {
        let (lookup, via) = self.lookup?;
        lookup.by_id(&via, id).filter(|r| r.id == id).map(|r| r.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub location: Option<Vec<u8>>,
    pub body: Vec<u8>,
}

pub trait Transport {
    fn call(&self, via: &Via<'_>, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Answer>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fetched {
    Found(RepoRef),
    Missing,
    Failed,
}

#[derive(Deserialize)]
struct RestRepo {
    id: u64,
    node_id: String,
    full_name: String,
}

pub fn parse_repo(body: &[u8]) -> Option<RepoRef> {
    let r: RestRepo = serde_json::from_slice(body).ok()?;
    RepoRef::new(r.id, r.node_id, r.full_name)
}

pub fn redirect_path(location: &[u8]) -> Option<String> {
    let t = upstream::Target::parse(std::str::from_utf8(location).ok()?.trim()).ok()?;
    (t.host == API && t.port == 443 && route::check_path(&t.path).is_ok()).then_some(t.path)
}

fn get_following(t: &dyn Transport, via: &Via<'_>, path: &str) -> Option<Answer> {
    let a = t.call(via, "GET", path, None).ok()?;
    if !matches!(a.status, 301 | 302 | 307 | 308) {
        return Some(a);
    }
    let next = a.location.as_deref().and_then(redirect_path)?;
    t.call(via, "GET", &next, None).ok()
}

fn fetch_repo(t: &dyn Transport, via: &Via<'_>, path: &str) -> Fetched {
    let Some(a) = get_following(t, via, path) else { return Fetched::Failed };
    match a.status {
        200 => parse_repo(&a.body).map_or(Fetched::Failed, Fetched::Found),
        404 => Fetched::Missing,
        _ => Fetched::Failed,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Network {
    Of(String),
    Missing,
    Failed,
}

pub fn parse_network(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Source {
        full_name: String,
    }
    #[derive(Deserialize)]
    struct Repo {
        full_name: String,
        #[serde(default)]
        fork: bool,
        source: Option<Source>,
    }
    let r: Repo = serde_json::from_slice(body).ok()?;
    let name = match (r.fork, r.source) {
        (_, Some(source)) => source.full_name,
        (false, None) => r.full_name,
        (true, None) => return None,
    };
    let (owner, repo) = name.split_once('/')?;
    fence::normalize(owner, repo)
}

pub fn fetch_network(t: &dyn Transport, via: &Via<'_>, repo: &str) -> Network {
    let Some((owner, name)) = repo.split_once('/').filter(|(o, r)| fence::normalize(o, r).is_some()) else {
        return Network::Missing;
    };
    let Some(a) = get_following(t, via, &format!("/repos/{owner}/{name}")) else { return Network::Failed };
    match a.status {
        200 => parse_network(&a.body).map_or(Network::Failed, Network::Of),
        404 => Network::Missing,
        _ => Network::Failed,
    }
}

pub fn fetch_name(t: &dyn Transport, via: &Via<'_>, repo: &str) -> Fetched {
    let Some((owner, name)) = repo.split_once('/').filter(|(o, r)| fence::normalize(o, r).is_some()) else {
        return Fetched::Missing;
    };
    fetch_repo(t, via, &format!("/repos/{owner}/{name}"))
}

pub fn fetch_id(t: &dyn Transport, via: &Via<'_>, id: u64) -> Fetched {
    fetch_repo(t, via, &format!("/repositories/{id}"))
}

pub fn fetch_node(t: &dyn Transport, via: &Via<'_>, node_id: &str) -> (Fetched, bool) {
    let body = serde_json::json!({ "query": NODE_QUERY, "variables": { "id": node_id } }).to_string();
    let a = match t.call(via, "POST", "/graphql", Some(body.as_bytes())) {
        Ok(a) if a.status == 200 => a,
        _ => return (Fetched::Failed, false),
    };
    parse_node(&a.body)
}

pub fn parse_node(body: &[u8]) -> (Fetched, bool) {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GqlRepo {
        database_id: u64,
        id: String,
        name_with_owner: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Node {
        #[serde(rename = "__typename")]
        typename: String,
        database_id: Option<u64>,
        id: Option<String>,
        name_with_owner: Option<String>,
        repository: Option<GqlRepo>,
    }
    #[derive(Deserialize)]
    struct Data {
        node: Option<Node>,
    }
    #[derive(Deserialize)]
    struct Reply {
        data: Option<Data>,
    }
    let Ok(reply) = serde_json::from_slice::<Reply>(body) else { return (Fetched::Failed, false) };
    let Some(node) = reply.data.and_then(|d| d.node) else { return (Fetched::Missing, false) };
    let repo = node.typename == "Repository";
    let r = match (repo, node.repository) {
        (true, _) => node
            .database_id
            .zip(node.id)
            .zip(node.name_with_owner)
            .and_then(|((id, node_id), name)| RepoRef::new(id, node_id, name)),
        (false, Some(g)) => RepoRef::new(g.database_id, g.id, g.name_with_owner),
        (false, None) => None,
    };
    (r.map_or(Fetched::Missing, Fetched::Found), repo)
}

const REF_QUERY: &str = "query($id:ID!){node(id:$id){__typename ...on Ref{name prefix}}}";

pub fn fetch_release_tag(t: &dyn Transport, via: &Via<'_>, path: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let a = t.call(via, "GET", path, None).ok().filter(|a| a.status == 200)?;
    let r: Release = serde_json::from_slice(&a.body).ok()?;
    (!r.tag_name.is_empty()).then_some(r.tag_name)
}

pub fn fetch_ref_name(t: &dyn Transport, via: &Via<'_>, node_id: &str) -> Option<String> {
    let body = serde_json::json!({ "query": REF_QUERY, "variables": { "id": node_id } }).to_string();
    let a = t.call(via, "POST", "/graphql", Some(body.as_bytes())).ok().filter(|a| a.status == 200)?;
    parse_ref(&a.body)
}

pub fn parse_ref(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let node = &v["data"]["node"];
    if node["__typename"] != "Ref" {
        return None;
    }
    let (prefix, name) = (node["prefix"].as_str()?, node["name"].as_str()?);
    (prefix.starts_with("refs/") && prefix.ends_with('/') && !name.is_empty()).then(|| format!("{prefix}{name}"))
}

const PULL_HEAD_QUERY: &str = "query($id:ID!){node(id:$id){__typename ...on PullRequest{headRepository{databaseId}}}}";

pub fn fetch_pull_head(t: &dyn Transport, via: &Via<'_>, node_id: &str) -> Option<Option<u64>> {
    let body = serde_json::json!({ "query": PULL_HEAD_QUERY, "variables": { "id": node_id } }).to_string();
    let a = t.call(via, "POST", "/graphql", Some(body.as_bytes())).ok().filter(|a| a.status == 200)?;
    parse_pull_head(&a.body)
}

pub fn parse_pull_head(body: &[u8]) -> Option<Option<u64>> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let node = &v["data"]["node"];
    if node["__typename"] != "PullRequest" {
        return None;
    }
    match node.get("headRepository")? {
        serde_json::Value::Null => Some(None),
        head => head["databaseId"].as_u64().map(Some),
    }
}

pub fn fetch_parent(t: &dyn Transport, via: &Via<'_>, repo_id: u64) -> Option<Option<(u64, bool)>> {
    let a = t.call(via, "GET", &format!("/repositories/{repo_id}"), None).ok().filter(|a| a.status == 200)?;
    parse_parent(&a.body, repo_id)
}

pub fn parse_parent(body: &[u8], repo_id: u64) -> Option<Option<(u64, bool)>> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if v["id"].as_u64() != Some(repo_id) {
        return None;
    }
    match v.get("parent") {
        Some(p @ serde_json::Value::Object(_)) => Some(Some((p["id"].as_u64()?, lists::public(p)))),
        None | Some(serde_json::Value::Null) => match v["fork"] {
            serde_json::Value::Bool(false) => Some(None),
            _ => None,
        },
        Some(_) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Name(String),
    Id(u64),
    Node(String),
}

#[derive(Default)]
pub struct Cache {
    map: HashMap<(String, Key), (Option<RepoRef>, u64)>,
    visibility: HashMap<(String, String), (Option<lists::Visible>, u64)>,
}

fn bounded_put<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, (V, u64)>, key: K, v: V, until: u64, now: u64) {
    if map.len() >= CACHE_CAP {
        map.retain(|_, (_, u)| now < *u);
        if map.len() >= CACHE_CAP {
            map.clear();
        }
    }
    map.insert(key, (v, until));
}

impl Cache {
    fn get(&self, credential: &str, key: &Key, now: u64) -> Option<Option<RepoRef>> {
        self.map.get(&(credential.to_string(), key.clone())).filter(|(_, until)| now < *until).map(|(r, _)| r.clone())
    }

    fn put(&mut self, credential: &str, key: Key, r: Option<RepoRef>, until: u64, now: u64) {
        bounded_put(&mut self.map, (credential.to_string(), key), r, until, now);
    }

    fn found(&mut self, credential: &str, r: &RepoRef, now: u64) {
        let until = now + TTL;
        self.put(credential, Key::Id(r.id), Some(r.clone()), until, now);
        self.put(credential, Key::Node(r.node_id.clone()), Some(r.clone()), until, now);
    }
}

pub struct Live<'a> {
    pub cache: &'a Mutex<Cache>,
    pub transport: &'a dyn Transport,
    pub state: &'a Path,
    pub now: u64,
}

impl Live<'_> {
    fn cached(&self, via: &Via<'_>, key: Key, fetch: impl FnOnce() -> Fetched) -> Option<RepoRef> {
        let lock = || self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = lock().get(via.credential, &key, self.now) {
            return hit;
        }
        let fetched = fetch();
        let mut cache = lock();
        let (r, ttl) = match fetched {
            Fetched::Found(r) => {
                cache.found(via.credential, &r, self.now);
                (Some(r), TTL)
            }
            Fetched::Missing => (None, MISSING_TTL),
            Fetched::Failed => (None, FAILED_TTL),
        };
        cache.put(via.credential, key, r.clone(), self.now + ttl, self.now);
        r
    }
}

impl Lookup for Live<'_> {
    fn by_name(&self, via: &Via<'_>, repo: &str) -> Option<RepoRef> {
        self.cached(via, Key::Name(repo.to_ascii_lowercase()), || fetch_name(self.transport, via, repo))
    }

    fn by_id(&self, via: &Via<'_>, id: u64) -> Option<RepoRef> {
        self.cached(via, Key::Id(id), || fetch_id(self.transport, via, id))
    }

    fn node(&self, via: &Via<'_>, node_id: &str) -> Option<RepoRef> {
        let key = Key::Node(node_id.to_string());
        if let Some(Some(hit)) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(via.credential, &key, self.now) {
            return Some(hit);
        }
        match fetch_node(self.transport, via, node_id) {
            (Fetched::Found(r), repo) => {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.found(via.credential, &r, self.now);
                if repo {
                    cache.put(via.credential, key, Some(r.clone()), self.now + TTL, self.now);
                }
                Some(r)
            }
            _ => None,
        }
    }

    fn release_tag(&self, via: &Via<'_>, path: &str) -> Option<String> {
        fetch_release_tag(self.transport, via, path)
    }

    fn ref_name(&self, via: &Via<'_>, node_id: &str) -> Option<String> {
        fetch_ref_name(self.transport, via, node_id)
    }

    fn pull_head(&self, via: &Via<'_>, node_id: &str) -> Option<Option<u64>> {
        fetch_pull_head(self.transport, via, node_id)
    }

    fn parent(&self, via: &Via<'_>, repo_id: u64) -> Option<Option<(u64, bool)>> {
        fetch_parent(self.transport, via, repo_id)
    }

    fn visibility(&self, via: &Via<'_>, repos: &[String]) -> BTreeMap<String, lists::Visible> {
        let lock = || self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = BTreeMap::new();
        let mut asked = Vec::new();
        {
            let cache = lock();
            for r in repos {
                match cache.visibility.get(&(via.credential.to_string(), r.clone())).filter(|(_, u)| self.now < *u) {
                    Some((v, _)) => out.extend(v.map(|v| (r.clone(), v))),
                    None => asked.push(r.clone()),
                }
            }
        }
        for batch in asked.chunks(lists::MAX_BATCH) {
            let seen = lists::fetch_visibility(self.transport, via, batch);
            let mut cache = lock();
            for (r, s) in seen {
                let (v, ttl) = match s {
                    lists::Seen::Found(v) => (Some(v), TTL),
                    lists::Seen::Missing => (None, MISSING_TTL),
                    lists::Seen::Failed => (None, FAILED_TTL),
                };
                bounded_put(&mut cache.visibility, (via.credential.to_string(), r.clone()), v, self.now + ttl, self.now);
                out.extend(v.map(|v| (r, v)));
            }
        }
        out
    }

    fn pin(&self, repo: &str, to: &RepoRef) {
        let pin = GithubPin { id: to.id, node_id: to.node_id.clone(), pinned_at: self.now };
        let _ = State::update_at(self.state, |s| {
            s.github_ids.entry(repo.to_string()).or_insert(pin);
            Ok(())
        });
    }
}

pub struct Https<'a> {
    pub upstream: &'a Upstream,
    pub authority: &'a str,
    pub token: &'a dyn Fn(&str) -> Option<Secret>,
}

impl Transport for Https<'_> {
    fn call(&self, via: &Via<'_>, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Answer> {
        let token = (self.token)(via.credential)
            .ok_or_else(|| io::Error::other(format!("no token for credential `{}`", via.credential)))?;
        send(self.upstream, self.authority, Some(&token), via, method, path, body)
    }
}

pub struct Anonymous<'a> {
    pub upstream: &'a Upstream,
    pub authority: &'a str,
}

impl Transport for Anonymous<'_> {
    fn call(&self, via: &Via<'_>, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Answer> {
        send(self.upstream, self.authority, None, via, method, path, body)
    }
}

fn send(
    upstream: &Upstream,
    authority: &str,
    token: Option<&Secret>,
    via: &Via<'_>,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> io::Result<Answer> {
    let field = |name: &str, value: &str| Header { name: name.into(), value: value.as_bytes().to_vec() };
    let mut headers: Vec<Header> = token.map(|t| field("Authorization", &format!("Bearer {}", t.expose()))).into_iter().collect();
    headers.extend([
        field("Accept", "application/vnd.github+json"),
        field("User-Agent", "devsandbox-broker"),
        field("X-GitHub-Api-Version", "2022-11-28"),
    ]);
    let mut sent = body.unwrap_or_default();
    let req_body = match body {
        Some(b) => {
            headers.push(field("Content-Type", "application/json"));
            Body::Length(b.len() as u64, &mut sent)
        }
        None => Body::Empty,
    };
    let url = format!("https://{authority}{path}");
    let resp = upstream.send(Request { method, url: &url, headers: &headers, body: req_body, private: via.private, passthrough: None })?;
    let location = super::head::header(&resp.headers, "location").map(<[u8]>::to_vec);
    let mut out = Vec::new();
    resp.body.take(MAX_BODY).read_to_end(&mut out)?;
    Ok(Answer { status: resp.status, location, body: out })
}

pub mod lists;
pub mod prune;
pub mod schema;
pub mod scrub;
pub mod search;

#[cfg(test)]
pub(crate) mod tests;
