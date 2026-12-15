use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{gitfile_points, hash, Back, Budget, Checkout, Collect, Flag, Networks, Scope, PASS_BUDGET};
use crate::commands::run::git::{self, Entry, MAX_CONFIG, PUSH_DEFAULT};
use crate::credentials::fence;
use crate::git_guard::fs::Kind;
use crate::git_guard::lookup::Found;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Url,
    Lfs,
    Remote,
}

fn value_of(section: &str, subsection: Option<&str>, key: &str) -> Option<Value> {
    match (section, subsection, key) {
        ("remote", Some(_), "url" | "pushurl") | ("submodule", Some(_), "url") => Some(Value::Url),
        ("lfs", None, "url" | "pushurl") => Some(Value::Lfs),
        ("branch", Some(_), "remote" | "pushremote") | ("remote", None, "pushdefault") => Some(Value::Remote),
        _ => None,
    }
}

fn value_of_name(name: &str) -> Option<Value> {
    let (section, rest) = name.split_once('.')?;
    match rest.rsplit_once('.') {
        Some((sub, key)) => value_of(section, Some(sub), key),
        None => value_of(section, None, rest),
    }
}

fn submodule_name(key: &str) -> Option<&str> {
    key.strip_prefix("submodule.")?.strip_suffix(".url")
}

pub(super) type Pooled = Vec<(PathBuf, Entry)>;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct View {
    gitdir: PathBuf,
    common: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Context {
    views: Vec<View>,
    pub(super) units: BTreeMap<PathBuf, PathBuf>,
    pub(super) entries: BTreeMap<PathBuf, Pooled>,
    pub(super) asking: bool,
}

#[derive(Default)]
struct Held {
    repos: BTreeMap<PathBuf, BTreeSet<String>>,
    later: bool,
}

enum Verdict {
    Pass,
    Later,
    Finding,
}

pub(crate) const ORIGIN_URL: &str = "remote.origin.url";

pub(crate) fn origin_passes(scope: &Scope, record: &Checkout, net: &dyn Networks, value: &str) -> bool {
    let budget = Budget::new(PASS_BUDGET);
    let mut c = Collect::new(scope, record, &budget, false, net);
    let common = scope.common.clone();
    c.view(&common, &common);
    let mut module_roots = vec![common.clone()];
    module_roots.extend(c.embedded());
    for root in module_roots {
        let mut found = Vec::new();
        c.modules(&root.join("modules"), &mut found, 0);
        for sub in std::iter::once(root).chain(found) {
            c.view(&sub, &sub);
        }
    }
    let held = c.held();
    let view = View { gitdir: common.clone(), common: common.clone() };
    matches!(c.verdict(&view, &common.join("config"), ORIGIN_URL, value, Value::Url, &held), Verdict::Pass)
}

impl Collect<'_> {
    pub(super) fn top_of(&self, file: &Path) -> PathBuf {
        self.ctx.units.get(file).cloned().unwrap_or_else(|| file.to_path_buf())
    }

    pub(super) fn pool(&mut self, file: &Path, top: &Path, bytes: &[u8]) {
        self.ctx.units.insert(file.to_path_buf(), top.to_path_buf());
        let Ok(entries) = git::parse_config(&String::from_utf8_lossy(bytes)) else { return };
        self.ctx.entries.entry(top.to_path_buf()).or_default().extend(entries.into_iter().map(|e| (file.to_path_buf(), e)));
    }

    pub(super) fn view(&mut self, gitdir: &Path, common: &Path) {
        let view = View { gitdir: gitdir.to_path_buf(), common: common.to_path_buf() };
        if !self.ctx.views.contains(&view) {
            self.ctx.views.push(view);
        }
    }

    fn tops_read_by(&self, view: &View) -> Vec<PathBuf> {
        let config = view.common.join("config");
        let entries = self.ctx.entries.get(&config).into_iter().flatten().filter(|(f, _)| *f == config).map(|(_, e)| e);
        match git::worktree_config(entries) {
            true => vec![config, view.gitdir.join("config.worktree")],
            false => vec![config],
        }
    }

    fn pooled(&self, tops: &[PathBuf]) -> Pooled {
        tops.iter().flat_map(|top| self.ctx.entries.get(top).cloned().unwrap_or_default()).collect()
    }

    fn read_by(&self, view: &View) -> Pooled {
        self.pooled(&self.tops_read_by(view))
    }

    pub(super) fn urls(&mut self) {
        let held = if self.recording { Held::default() } else { self.held() };
        let mut read = BTreeSet::new();
        for view in self.ctx.views.clone() {
            let tops = self.tops_read_by(&view);
            let entries = self.pooled(&tops);
            read.extend(tops);
            let names = git::remote_names(entries.iter().map(|(_, e)| e));
            self.values(&view, &entries, &names, &held);
            self.empty_remotes(&entries);
        }
        let unread: Vec<PathBuf> = self.ctx.entries.keys().filter(|top| !read.contains(*top)).cloned().collect();
        for top in unread {
            let common = self.unit_of_path(&top);
            let view = View { gitdir: top.parent().unwrap_or(&top).to_path_buf(), common: common.clone() };
            let own = self.pooled(std::slice::from_ref(&top));
            let once_read = self.pooled(&[common.join("config"), top]);
            let names = git::remote_names(once_read.iter().map(|(_, e)| e));
            self.values(&view, &own, &names, &held);
        }
        if self.recording {
            self.gitmodules();
        }
    }

    fn unit_of_path(&self, file: &Path) -> PathBuf {
        let units = self.ctx.views.iter().map(|v| &v.common).filter(|u| file.starts_with(u));
        units.max_by_key(|u| u.components().count()).cloned().unwrap_or_else(|| self.scope.common.clone())
    }

    fn unit_for(&self, view: &View, key: &str) -> PathBuf {
        match submodule_name(key) {
            Some(name) => view.common.join("modules").join(name),
            None => view.common.clone(),
        }
    }

    fn held(&self) -> Held {
        let mut held = Held::default();
        for k in &self.record.keys {
            let (Some(kind), Some(value)) = (value_of_name(&k.key), &k.value) else { continue };
            let repo = match self.repo_of(value, kind) {
                None => {
                    held.later = true;
                    continue;
                }
                Some(None) => continue,
                Some(Some(repo)) => repo,
            };
            let owner = self.unit_of_path(&k.file);
            let unit = match submodule_name(&k.key) {
                Some(name) => owner.join("modules").join(name),
                None => owner,
            };
            held.repos.entry(unit).or_default().insert(repo);
        }
        held
    }

    fn held_at(&self, file: &Path, key: &str, value: &str) -> bool {
        let gitmodules = |k: &Path| {
            k.file_name().is_some_and(|n| n == ".gitmodules")
                && submodule_name(key).is_some()
                && self.unit_of_path(file) == self.scope.common
        };
        let same = |held: &str| held == value || key != PUSH_DEFAULT && remote_url(held).is_some_and(|h| remote_url(value) == Some(h));
        self.record.keys.iter().any(|k| k.key == key && k.value.as_deref().is_some_and(same) && (k.file == file || gitmodules(&k.file)))
    }

    fn values(&mut self, view: &View, entries: &[(PathBuf, Entry)], names: &BTreeSet<String>, held: &Held) {
        for (file, e) in entries {
            if self.only.as_ref().is_some_and(|only| only != file) {
                continue;
            }
            let name = e.name();
            let value = e.value.as_deref();
            let key = |value: Option<&str>| Flag::Key { key: name.clone(), value: value.map(str::to_string) };
            match (e.section.as_str(), e.subsection.as_deref(), e.key.as_str()) {
                ("remote", Some(_), "mirror") if git::git_bool(value) => {
                    self.flag(file, key(value), Back::LastCopy);
                    continue;
                }
                ("push", None, "default") if value.is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "upstream" | "tracking")) => {
                    self.flag(file, key(value), Back::LastCopy);
                    continue;
                }
                _ => {}
            }
            let Some(kind) = value_of(&e.section, e.subsection.as_deref(), &e.key) else { continue };
            let Some(value) = value.filter(|v| !v.is_empty()) else { continue };
            if kind == Value::Remote && git::names_a_remote(value, names) {
                continue;
            }
            if self.recording {
                self.flag(file, key(Some(value)), Back::LastCopy);
                continue;
            }
            match self.verdict(view, file, &name, value, kind, held) {
                Verdict::Pass => {}
                Verdict::Later => {
                    self.deferred = true;
                    self.unsettled.insert(file.clone());
                }
                Verdict::Finding => self.flag_unheld(file, key(Some(value)), Back::LastCopy),
            }
        }
    }

    fn verdict(&mut self, view: &View, file: &Path, key: &str, value: &str, kind: Value, held: &Held) -> Verdict {
        let exact = self.held_at(file, key, value);
        let bound = self.bound(value);
        if bound && exact {
            self.bound_values.insert(value.to_string());
        }
        if key == PUSH_DEFAULT {
            return if exact && !bound { Verdict::Pass } else { Verdict::Finding };
        }
        let repo = match self.repo_of(value, kind) {
            None if exact && !bound => return Verdict::Pass,
            None => return Verdict::Later,
            Some(None) => return if exact && !bound { Verdict::Pass } else { Verdict::Finding },
            Some(Some(repo)) => repo,
        };
        let unit = self.unit_for(view, key);
        let net = self.net;
        let homes: BTreeSet<&String> = net.fenced().iter().chain(held.repos.get(&unit).into_iter().flatten()).collect();
        if exact || homes.contains(&repo) {
            return Verdict::Pass;
        }
        if self.items.get(file).is_some_and(|item| item.back == Back::LastCopy) {
            return Verdict::Pass;
        }
        if held.later {
            return Verdict::Later;
        }
        let asking = self.ctx.asking;
        let network = match net.network(&repo, asking) {
            Found::Network(network) => network,
            Found::Later => return Verdict::Later,
            Found::NoAnswer => {
                self.unanswered.insert(repo);
                return Verdict::Finding;
            }
            Found::Capped => {
                self.capped.insert(repo);
                return Verdict::Finding;
            }
        };
        if homes.contains(&network) {
            return Verdict::Pass;
        }
        let (mut unanswered, mut capped) = (Vec::new(), Vec::new());
        for home in homes {
            match net.network(home, asking) {
                Found::Network(of) if of == network => return Verdict::Pass,
                Found::Network(_) => {}
                Found::Later => return Verdict::Later,
                Found::NoAnswer => unanswered.push(home.clone()),
                Found::Capped => capped.push(home.clone()),
            }
        }
        self.unanswered.extend(unanswered);
        self.capped.extend(capped);
        Verdict::Finding
    }

    fn bound(&self, value: &str) -> bool {
        let path = match value.strip_prefix("file://") {
            Some(rest) => rest,
            None if local(value) => value,
            None => return false,
        };
        let path = Path::new(path);
        let candidates: Vec<PathBuf> = match path.is_absolute() {
            true => vec![path.to_path_buf()],
            false => self.scope.trees.iter().chain(&self.scope.bases).map(|t| t.join(path)).collect(),
        };
        let under = |p: &Path| self.scope.roots.iter().any(|r| p.starts_with(r));
        candidates.iter().any(|c| under(&crate::key_guard::lexical(c)) || c.canonicalize().is_ok_and(|p| under(&p)))
    }

    fn empty_remotes(&mut self, entries: &[(PathBuf, Entry)]) {
        for (name, urls) in git::remote_urls(entries.iter().map(|(_, e)| e)) {
            if !urls.is_empty() {
                continue;
            }
            let of = |e: &&(PathBuf, Entry)| e.1.section == "remote" && e.1.subsection.as_deref() == Some(name.as_str());
            let reset = entries.iter().rev().filter(of).find(|(_, e)| e.key == "url");
            let Some((file, _)) = reset.or_else(|| entries.iter().find(of)) else { continue };
            if self.only.as_ref().is_some_and(|only| only != file) {
                continue;
            }
            self.flag(file, Flag::Key { key: format!("remote.{name}.url"), value: None }, Back::LastCopy);
        }
    }

    fn repo_of(&self, value: &str, kind: Value) -> Option<Option<String>> {
        let url = match kind {
            Value::Lfs => match value.strip_suffix('/').unwrap_or(value).strip_suffix("/info/lfs") {
                Some(url) => url,
                None => return Some(None),
            },
            Value::Url | Value::Remote => value,
        };
        let (net, asking) = (self.net, self.ctx.asking);
        let mut later = false;
        let repo = fence::github_repo(url, &mut |alias| {
            net.ssh_hostname(alias, asking).unwrap_or_else(|| {
                later = true;
                None
            })
        });
        (!later).then_some(repo)
    }

    fn gitmodules(&mut self) {
        for tree in self.scope.trees.clone() {
            let file = tree.join(".gitmodules");
            if self.tree.kind(&file) != Kind::File {
                continue;
            }
            let Ok((bytes, _)) = self.read(&file, MAX_CONFIG) else { continue };
            let Ok(modules) = git::parse_config(&String::from_utf8_lossy(&bytes)) else { continue };
            let (gitdir, branch) = self.head_of(&tree).unwrap_or_else(|| (self.scope.common.clone(), None));
            let entries = self.read_by(&View { gitdir, common: self.scope.common.clone() });
            let upstream = default_remote_url(&entries, branch.as_deref()).unwrap_or_else(|| tree.to_string_lossy().into_owned());
            for e in modules.iter().filter(|e| e.section == "submodule" && e.subsection.is_some() && e.key == "url") {
                let Some(url) = e.value.as_deref().filter(|v| !v.is_empty()) else { continue };
                if let Some(resolved) = submodule_url(&upstream, url) {
                    self.flag(&file, Flag::Key { key: e.name(), value: Some(resolved) }, Back::Nothing);
                }
            }
        }
    }

    fn head_of(&self, tree: &Path) -> Option<(PathBuf, Option<String>)> {
        let dotgit = tree.join(".git");
        let gitdir = match self.tree.kind(&dotgit) {
            Kind::Dir => dotgit.canonicalize().ok()?,
            Kind::File => gitfile_points(&dotgit, &self.read(&dotgit, MAX_CONFIG).ok()?.0)?,
            _ => return None,
        };
        let branch = self.read(&gitdir.join("HEAD"), MAX_CONFIG).ok().and_then(|(head, _)| {
            String::from_utf8_lossy(&head).trim().strip_prefix("ref: refs/heads/").map(str::to_string)
        });
        Some((gitdir, branch))
    }

    pub(super) fn legacy_remotes(&mut self, gitdir: &Path) {
        for sub in ["remotes", "branches"] {
            let dir = gitdir.join(sub);
            if self.tree.kind(&dir) != Kind::Dir {
                continue;
            }
            let what = format!("a legacy `{sub}/` remote file");
            for path in self.list(&dir) {
                match self.tree.kind(&path) {
                    Kind::Missing => {}
                    Kind::File => match self.read(&path, MAX_CONFIG) {
                        Ok((bytes, _)) => self.flag(&path, Flag::File { what: what.clone(), hash: hash(&bytes) }, Back::Nothing),
                        Err(e) => self.missed(&path, &e, &what, Back::Nothing),
                    },
                    Kind::Symlink => {
                        let flag = self.symlink_flag(&path);
                        self.flag(&path, flag, Back::Nothing)
                    }
                    _ => {
                        let flag = self.odd(&path, &format!("not a file, in `{sub}/`"));
                        self.flag(&path, flag, Back::Nothing)
                    }
                }
            }
        }
    }
}

fn local(value: &str) -> bool {
    match value.find(':') {
        None => true,
        Some(colon) => value.find('/').is_some_and(|slash| slash < colon),
    }
}

fn remote_url(value: &str) -> Option<(Option<&str>, String, &str)> {
    if value.contains(['%', '?', '#', '\\', '[']) {
        return None;
    }
    let scheme = value.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).unwrap_or(value.len());
    let rest = &value[scheme..];
    if rest.starts_with("::") {
        return None;
    }
    let (ssh, authority, path) = match rest.strip_prefix("://") {
        Some(after) => {
            let ssh = match value[..scheme].to_ascii_lowercase().as_str() {
                "https" => false,
                "ssh" => true,
                _ => return None,
            };
            let (authority, path) = after.split_once('/')?;
            (ssh, authority, path)
        }
        None if local(value) => return None,
        None => {
            let (authority, path) = value.split_once(':')?;
            (true, authority, path)
        }
    };
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    let user = match user {
        _ if !ssh => None,
        Some("git") => None,
        user => Some(user.unwrap_or_default()),
    };
    if host.is_empty() || host.contains(':') {
        return None;
    }
    let path = path.trim_start_matches('/').trim_end_matches('/');
    let path = match path.strip_suffix(".git") {
        Some(p) if p.ends_with('/') => return None,
        Some(p) => p,
        None => path,
    };
    if path.is_empty() {
        return None;
    }
    Some((user, host.to_ascii_lowercase(), path))
}

fn default_remote_url(entries: &[(PathBuf, Entry)], branch: Option<&str>) -> Option<String> {
    let of_branch = branch.and_then(|b| {
        let set = |e: &&(PathBuf, Entry)| e.1.section == "branch" && e.1.subsection.as_deref() == Some(b) && e.1.key == "remote";
        entries.iter().rev().find(set).and_then(|(_, e)| e.value.clone())
    });
    let remotes = git::remote_urls(entries.iter().map(|(_, e)| e));
    let remote = match (of_branch, remotes.len()) {
        (Some(remote), _) => remote,
        (None, 1) => remotes.keys().next().cloned().unwrap_or_default(),
        (None, _) => "origin".to_string(),
    };
    remotes.get(&remote).and_then(|urls| urls.first().cloned())
}

fn submodule_url(upstream: &str, url: &str) -> Option<String> {
    match url.starts_with("./") || url.starts_with("../") {
        true => relative_url(upstream, url),
        false => Some(url.to_string()),
    }
}

fn relative_url(upstream: &str, url: &str) -> Option<String> {
    let mut remote = upstream.strip_suffix('/').unwrap_or(upstream).to_string();
    if remote.is_empty() {
        return None;
    }
    let relative = local(&remote) && !remote.starts_with('/');
    if relative && !remote.starts_with("./") && !remote.starts_with("../") {
        remote = format!("./{remote}");
    }
    let (mut rest, mut colon) = (url, false);
    loop {
        if let Some(after) = rest.strip_prefix("../") {
            rest = after;
            colon |= chop_last_dir(&mut remote, relative)?;
        } else if let Some(after) = rest.strip_prefix("./") {
            rest = after;
        } else {
            break;
        }
    }
    let mut out = format!("{remote}{}{rest}", if colon { ":" } else { "/" });
    if rest.ends_with('/') {
        out.pop();
    }
    Some(out.strip_prefix("./").map(str::to_string).unwrap_or(out))
}

fn chop_last_dir(remote: &mut String, relative: bool) -> Option<bool> {
    if let Some(i) = remote.rfind('/') {
        remote.truncate(i);
        return Some(false);
    }
    if let Some(i) = remote.rfind(':') {
        remote.truncate(i);
        return Some(true);
    }
    if relative || remote == "." {
        return None;
    }
    *remote = ".".into();
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_submodule_urls_resolve_as_git_submodule_init_does() {
        let table = [
            ("https://github.com/o/app.git", "../lib.git", "https://github.com/o/lib.git"),
            ("https://github.com/o/app/", "./sub", "https://github.com/o/app/sub"),
            ("git@github.com:o/app.git", "../lib", "git@github.com:o/lib"),
            ("git@github.com:app.git", "../lib", "git@github.com:lib"),
            ("/srv/up/app", "../lib/", "/srv/up/lib"),
            ("up/app", "../../lib", "lib"),
            ("https://github.com/o/app", "https://gitlab.com/x/y", "https://gitlab.com/x/y"),
        ];
        for (upstream, url, want) in table {
            assert_eq!(submodule_url(upstream, url).as_deref(), Some(want), "{upstream} {url}");
        }
        assert_eq!(submodule_url("app", "../../lib"), None, "git dies: no component to strip");
    }

    #[test]
    fn the_default_remote_is_the_branch_s_then_the_only_one_then_origin() {
        let entries = |text: &str| -> Pooled {
            git::parse_config(text).unwrap().into_iter().map(|e| (PathBuf::from("config"), e)).collect()
        };
        let two = entries("[remote \"origin\"]\nurl = /o\n[remote \"up\"]\nurl = /u\nurl =\nurl = /v\n[branch \"main\"]\nremote = up\n");
        assert_eq!(default_remote_url(&two, Some("main")).as_deref(), Some("/v"));
        assert_eq!(default_remote_url(&two, Some("other")).as_deref(), Some("/o"));
        let one = entries("[remote \"up\"]\nurl = /u\n");
        assert_eq!(default_remote_url(&one, None).as_deref(), Some("/u"));
        assert_eq!(default_remote_url(&entries("[core]\nbare = false\n"), None), None);
    }

    #[test]
    fn same_repo_urls_normalize_alike_and_local_paths_not_at_all() {
        let same = |a: &str, b: &str| remote_url(a).is_some_and(|x| remote_url(b) == Some(x));
        for (a, b) in [
            ("https://host/o/r.git", "git@host:o/r"),
            ("https://host/o/r.git", "ssh://git@host/o/r"),
            ("https://host/o/r", "https://host/o/r.git/"),
            ("https://u:p@HOST/o/r", "ssh://git@host/o/r.git"),
            ("alice@host:o/r", "ssh://alice@Host/o/r/"),
            ("@host:o/r", "host:o/r"),
        ] {
            assert!(same(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("https://host/o/r", "https://other/o/r"),
            ("https://host/o/r", "https://host/o/x"),
            ("https://host/o/r", "https://host/O/R"),
            ("alice@host:o/r", "bob@host:o/r"),
            ("git@host:o/r", "host:o/r"),
            ("https://host/o/r", "ssh://host/o/r"),
            ("alice@host:o/r", "https://host/o/r"),
            ("ssh://alice@host/o/r", "git@host:o/r"),
            ("https://host/o/r.git.git", "https://host/o/r"),
            ("https://git.example.com/o/app", "https://evil.invalid#@git.example.com/o/app"),
            ("https://git.example.com/o/app", "ssh://evil.invalid%2F@git.example.com/o/app"),
            ("https://host/o/r", "https://host/o/r/.git"),
            ("file:///srv/o/r", "/srv/o/r"),
            ("./host:o/r", "host:o/r"),
        ] {
            assert!(!same(a, b), "{a} {b}");
        }
        for value in [
            "/srv/o/r.git",
            "/srv/o/r",
            "file:///srv/o/r.git",
            "./a:b",
            "a/b:c",
            "ext::ssh host o/r",
            "x::host:o/r",
            "ftp://host/o/r",
            "http://host/o/r",
            "git://host/o/r",
            "https://host",
            "https://host/",
            "https://host:x/o/r",
            "https://host:443/o/r",
            "ssh://host:22/o/r",
            "ssh://git@host:2222/o/r",
            "https://host:/o/r",
            "[::1]:o/r",
            "[git@host:2222]:o/r",
            "ssh://[::1]/o/r",
            ":o/r",
            "https://evil.invalid#@git.example.com/o/app",
            "https://evil.invalid?@git.example.com/o/app",
            "ssh://evil.invalid%2F@git.example.com/o/app",
            "host:o\\r",
            "https://host/.git",
            "https://host/o/.git",
        ] {
            assert_eq!(remote_url(value), None, "{value}");
        }
        assert!(remote_url("a:b").is_some(), "scp-like: the colon comes before any slash");
    }

    #[test]
    fn values_by_key() {
        for (name, want) in [
            ("remote.origin.url", Some(Value::Url)),
            ("remote.a.b.pushurl", Some(Value::Url)),
            ("submodule.lib.url", Some(Value::Url)),
            ("lfs.url", Some(Value::Lfs)),
            ("lfs.pushurl", Some(Value::Lfs)),
            ("lfs.https://h/r.git/info/lfs.access", None),
            ("branch.main.remote", Some(Value::Remote)),
            ("branch.main.pushremote", Some(Value::Remote)),
            ("remote.pushdefault", Some(Value::Remote)),
            ("remote.origin.fetch", None),
            ("branch.main.merge", None),
        ] {
            assert_eq!(value_of_name(name), want, "{name}");
        }
        for (value, want) in [("/srv/x", true), ("../x", true), ("x", true), ("./a:b", true), ("git@h:x", false), ("https://h/x", false)] {
            assert_eq!(local(value), want, "{value}");
        }
        for (value, want) in [(None, true), (Some("Yes"), true), (Some("2"), true), (Some("false"), false), (Some(""), false), (Some("0"), false)] {
            assert_eq!(git::git_bool(value), want, "{value:?}");
        }
    }
}
