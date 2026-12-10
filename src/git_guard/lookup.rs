//! Check 6's GitHub lookups: which fork network a repo is in, its `source`
//! (`broker::github::fetch_network`, `GET /repos/{owner}/{repo}`), with the
//! instance's GitHub credential when the home has one, else anonymously.
//!
//! No command may wait on the network: a pass that needs an answer it
//! hasn't cached, a repo's network or an ssh alias's host, acts on
//! everything else first and asks in a second pass (`Found::Later`). Each
//! call, `ssh -G` included, is bounded, all of a
//! guard's by one budget, and a call that fails or times out ends the calls
//! for that guard; each checkout gets at most `MAX_LOOKUPS_PER_HOUR`. A repo
//! with no answer (that, a 404, or past the cap) has no network, which the
//! check takes as a finding. Answers are cached by repo and asker for the
//! broker's TTLs, in memory per process and in
//! [`LOOKUPS`](super::LOOKUPS) beside the record, written under the
//! record's lock.

use std::collections::BTreeSet;
use std::path::Path;

pub(crate) const MAX_LOOKUPS_PER_HOUR: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    Network(String),
    NoAnswer,
    Capped,
    Later,
}

pub(crate) trait Networks {
    fn fenced(&self) -> &BTreeSet<String>;
    fn at(&self, _checkout: &Path) {}
    fn ssh_hostname(&self, alias: &str, ask: bool) -> Option<Option<String>>;
    fn network(&self, repo: &str, ask: bool) -> Found;
    fn save(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Default)]
pub(crate) struct Offline {
    pub fence: BTreeSet<String>,
}

impl Networks for Offline {
    fn fenced(&self) -> &BTreeSet<String> {
        &self.fence
    }

    fn ssh_hostname(&self, _: &str, _: bool) -> Option<Option<String>> {
        Some(None)
    }

    fn network(&self, _: &str, _: bool) -> Found {
        Found::NoAnswer
    }
}

#[cfg(unix)]
pub(crate) use live::{token, Lookups};

#[cfg(unix)]
mod live {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use serde::{Deserialize, Serialize};

    use super::{Found, Networks, MAX_LOOKUPS_PER_HOUR};
    use crate::broker::github::{self, Answer, Network, Transport, Via};
    use crate::broker::upstream::{Timeouts, Upstream};
    use crate::credentials::fence;
    use crate::credentials::store::{Record, Secret, Store};

    pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(5);
    pub(crate) const ALIAS_TIMEOUT: Duration = Duration::from_secs(2);
    pub(crate) const BUDGET: Duration = Duration::from_secs(10);
    const HOUR: u64 = 3600;
    const TIMEOUTS: Timeouts = Timeouts { connect: Duration::from_secs(3), idle: Duration::from_secs(4) };
    const MAX_ALIASES: usize = 16;
    const MAX_SSH_OUTPUT: usize = 64 << 10;

    pub(crate) type Shared = Arc<dyn Transport + Send + Sync>;
    pub(crate) type Resolve = fn(&str, Duration) -> Option<String>;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Cached {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        via: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<String>,
        until: u64,
    }

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct Spent {
        since: u64,
        calls: u32,
    }

    #[derive(Debug, Default, Serialize, Deserialize)]
    struct Cache {
        #[serde(default, rename = "repo")]
        repos: BTreeMap<String, Cached>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        spent: BTreeMap<String, Spent>,
    }

    type Memory = Mutex<BTreeMap<(PathBuf, String), Cached>>;

    fn memory() -> &'static Memory {
        static MEMORY: OnceLock<Memory> = OnceLock::new();
        MEMORY.get_or_init(Memory::default)
    }

    fn remember(key: (PathBuf, String), cached: Cached, now: u64) {
        let mut memory = memory().lock().unwrap_or_else(|e| e.into_inner());
        if memory.len() >= github::CACHE_CAP {
            memory.retain(|_, c| now < c.until);
            if memory.len() >= github::CACHE_CAP {
                memory.clear();
            }
        }
        memory.insert(key, cached);
    }

    pub(crate) struct Lookups {
        path: PathBuf,
        fence: BTreeSet<String>,
        via: String,
        transport: Shared,
        resolve: Resolve,
        now: u64,
        budget: Duration,
        started: Cell<Option<Instant>>,
        down: Cell<bool>,
        checkout: RefCell<String>,
        disk: RefCell<Option<Cache>>,
        changed: Cell<bool>,
        hosts: RefCell<BTreeMap<String, Option<String>>>,
    }

    impl Lookups {
        pub(crate) fn new(
            path: PathBuf,
            github: &crate::git_guard::Github,
            transport: Shared,
            resolve: Resolve,
            now: u64,
            budget: Duration,
        ) -> Lookups {
            Lookups {
                path,
                fence: github.repos.iter().cloned().collect(),
                via: github.credential.clone().unwrap_or_default(),
                transport,
                resolve,
                now,
                budget,
                started: Cell::new(None),
                down: Cell::new(false),
                checkout: RefCell::new(String::new()),
                disk: RefCell::new(None),
                changed: Cell::new(false),
                hosts: RefCell::new(BTreeMap::new()),
            }
        }

        pub(crate) fn live(path: PathBuf, github: &crate::git_guard::Github, now: u64) -> Lookups {
            let data = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let transport = Arc::new(Live { data, upstream: OnceLock::new() });
            Lookups::new(path, github, transport, ssh_hostname_within, now, BUDGET)
        }

        fn left(&self) -> Option<Duration> {
            let started = self.started.get().unwrap_or_else(Instant::now);
            self.started.set(Some(started));
            self.budget.checked_sub(started.elapsed()).filter(|d| !d.is_zero())
        }

        fn with_disk<T>(&self, f: impl FnOnce(&mut Cache) -> T) -> T {
            let mut disk = self.disk.borrow_mut();
            f(disk.get_or_insert_with(|| load(&self.path)))
        }

        fn hit(&self, repo: &str) -> Option<Option<String>> {
            let fresh = |c: &Cached| c.via == self.via && self.now < c.until;
            let key = (self.path.clone(), repo.to_string());
            if let Some(c) = memory().lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|c| fresh(c)) {
                return Some(c.network.clone());
            }
            let cached = self.with_disk(|cache| cache.repos.get(repo).filter(|c| fresh(c)).cloned())?;
            remember(key, cached.clone(), self.now);
            Some(cached.network)
        }

        fn put(&self, repo: &str, cached: Cached) {
            remember((self.path.clone(), repo.to_string()), cached.clone(), self.now);
            self.with_disk(|cache| cache.repos.insert(repo.to_string(), cached));
            self.changed.set(true);
        }

        fn spend(&self) -> bool {
            let checkout = self.checkout.borrow().clone();
            let now = self.now;
            let spent = self.with_disk(|cache| {
                let spent = cache.spent.entry(checkout).or_default();
                if now >= spent.since + HOUR {
                    *spent = Spent { since: now, calls: 0 };
                }
                if spent.calls >= MAX_LOOKUPS_PER_HOUR {
                    return false;
                }
                spent.calls += 1;
                true
            });
            self.changed.set(true);
            spent
        }

        fn ask(&self, repo: &str) -> Option<Network> {
            let left = self.left()?;
            let (tx, rx) = mpsc::channel();
            let (transport, via, repo) = (self.transport.clone(), self.via.clone(), repo.to_string());
            let spawned = std::thread::Builder::new().name("git-guard-lookup".into()).spawn(move || {
                let _ = tx.send(github::fetch_network(&*transport, &Via { credential: &via, private: false }, &repo));
            });
            spawned.ok()?;
            rx.recv_timeout(left.min(CALL_TIMEOUT)).ok()
        }
    }

    impl Networks for Lookups {
        fn fenced(&self) -> &BTreeSet<String> {
            &self.fence
        }

        fn at(&self, checkout: &Path) {
            *self.checkout.borrow_mut() = checkout.to_string_lossy().into_owned();
        }

        fn ssh_hostname(&self, alias: &str, ask: bool) -> Option<Option<String>> {
            if let Some(host) = self.hosts.borrow().get(alias) {
                return Some(host.clone());
            }
            if !ask {
                return None;
            }
            if self.hosts.borrow().len() >= MAX_ALIASES {
                return Some(None);
            }
            let host = self.left().and_then(|left| (self.resolve)(alias, left.min(ALIAS_TIMEOUT)));
            self.hosts.borrow_mut().insert(alias.to_string(), host.clone());
            Some(host)
        }

        fn network(&self, repo: &str, ask: bool) -> Found {
            if let Some(hit) = self.hit(repo) {
                return hit.map_or(Found::NoAnswer, Found::Network);
            }
            if !ask {
                return Found::Later;
            }
            if self.down.get() {
                return Found::NoAnswer;
            }
            if !self.spend() {
                return Found::Capped;
            }
            let (found, network, ttl) = match self.ask(repo) {
                Some(Network::Of(network)) => (Found::Network(network.clone()), Some(network), github::TTL),
                Some(Network::Missing) => (Found::NoAnswer, None, github::MISSING_TTL),
                Some(Network::Failed) | None => {
                    self.down.set(true);
                    (Found::NoAnswer, None, github::FAILED_TTL)
                }
            };
            self.put(repo, Cached { via: self.via.clone(), network, until: self.now + ttl });
            found
        }

        fn save(&self) -> Option<String> {
            if !self.changed.get() {
                return None;
            }
            let mut disk = self.disk.borrow_mut();
            let cache = disk.as_mut()?;
            cache.repos.retain(|_, c| self.now < c.until);
            cache.spent.retain(|_, s| self.now < s.since + HOUR);
            if cache.repos.len() > github::CACHE_CAP {
                cache.repos.clear();
            }
            write(&self.path, cache).err().map(|e| format!("cannot keep its GitHub answers: {e:#}"))
        }
    }

    fn load(path: &Path) -> Cache {
        std::fs::read_to_string(path).ok().and_then(|text| toml::from_str(&text).ok()).unwrap_or_default()
    }

    fn write(path: &Path, cache: &Cache) -> Result<()> {
        let text = toml::to_string_pretty(cache).context("cannot serialize the git guard's GitHub answers")?;
        let tmp = path.with_file_name(format!(".{}.{}.tmp", super::super::LOOKUPS, std::process::id()));
        std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
    }

    fn ssh_hostname_within(alias: &str, timeout: Duration) -> Option<String> {
        if !fence::ssh_safe_host(alias) {
            return None;
        }
        let mut cmd = Command::new("ssh");
        cmd.args(["-G", "--", alias]).stdin(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let out = crate::runtime::bounded::run(&mut cmd, MAX_SSH_OUTPUT, timeout).ok()?;
        (out.status.success() && !out.truncated).then(|| fence::ssh_g_hostname(&String::from_utf8_lossy(&out.stdout)))?
    }

    struct Live {
        data: PathBuf,
        upstream: OnceLock<std::result::Result<Upstream, String>>,
    }

    impl Transport for Live {
        fn call(&self, via: &Via<'_>, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Answer> {
            let upstream = self.upstream.get_or_init(|| Upstream::from_host_within(TIMEOUTS).map_err(|e| format!("{e:#}")));
            let upstream = upstream.as_ref().map_err(|e| io::Error::other(e.clone()))?;
            match token(&self.data, via.credential) {
                Some(token) => github::Https { upstream, authority: github::API, token: &|_| Some(token.clone()) }
                    .call(via, method, path, body),
                None => github::Anonymous { upstream, authority: github::API }.call(via, method, path, body),
            }
        }
    }

    pub(crate) fn token(data: &Path, name: &str) -> Option<Secret> {
        if name.is_empty() {
            return None;
        }
        let record = Store::in_data(data).get(name).ok()??;
        let now = crate::state::Instance::now();
        let live = match &record {
            Record::OAuth(t) => t.expires_at.is_none_or(|at| now < at),
            Record::Static { .. } => true,
        };
        live.then(|| record.access_token().clone())
    }
}
