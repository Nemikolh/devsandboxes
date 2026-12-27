//! The sandbox's own hooks (docs/architecture/instances/mounts-and-state.md,
//! *Git guard*): per git dir the container sees, a dir under
//! `<data-dir>/devsandbox/git-hooks/<instance_id>/` bound read-write over
//! that git dir's `hooks/`, and the `core.hooksPath` values the guard moves
//! out of the checkout's config, which only the container's git reads
//! (through `include/config`, included from `/etc/gitconfig`). The include
//! dir is bound read-only at [`MOUNT`], never with a hooks dir inside it;
//! no host git reads any of it, nothing of the checkout's is read into it
//! through a symlink, and no mount is built from a path a mount spec can't
//! carry ([`mountable`]): a sandbox names the git dirs under `modules/`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::checks::hash;
use super::fs::{make_dir, Budget, Kind, Tree, MAX_ITEM};
use super::record::{key, Checkout, Record};
use crate::commands::run::git;
use crate::runtime::Backend;
use crate::state::Instance;

pub(crate) const DIR: &str = "git-hooks";
pub(crate) const MOUNT: &str = "/run/devsandbox/git-hooks";
pub(crate) const SIDE_MOUNT: &str = "/run/devsandbox/git-hooks.d";
pub(crate) const INCLUDES: &str = "include";
pub(crate) const INCLUDE: &str = "config";
pub(crate) const KEY: &str = "core.hookspath";
pub(crate) const MAX_GIT_DIRS: usize = 64;
const HOOKS: &str = "hooks";
const BOUND: &str = "bound";
const MAX_MODULES_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    pub host: PathBuf,
    pub at: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Site<'a> {
    pub base: &'a Path,
    pub worktree: Option<&'a Path>,
    pub target: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sandbox {
    pub dir: PathBuf,
    pub commons: Vec<PathBuf>,
    pub seen: Vec<Seen>,
    pub created: bool,
}

pub(crate) fn dir_in(data: &Path, instance_id: &str) -> PathBuf {
    data.join(DIR).join(instance_id)
}

pub(crate) fn instance_dir(instance_id: &str) -> Result<PathBuf> {
    let state = crate::state::State::path()?;
    Ok(dir_in(state.parent().context("the state file has no parent")?, instance_id))
}

pub(crate) fn make_instance_dir(instance_id: &str) -> Result<PathBuf> {
    let dir = instance_dir(instance_id)?;
    std::fs::create_dir_all(dir.join(INCLUDES)).with_context(|| format!("cannot create {}", dir.display()))?;
    dir.canonicalize().with_context(|| format!("cannot resolve {}", dir.display()))
}

pub(crate) fn mounts(rt: &dyn Backend, sandbox: &Sandbox) -> (Vec<String>, Vec<String>) {
    let record = super::paths().and_then(|(record, _)| Record::load_at(&record));
    sandbox.prepare(&record.unwrap_or_default(), rt.supports_nested_binds())
}

pub(crate) fn mountable(path: &str) -> bool {
    !path.chars().any(|c| matches!(c, ',' | '"' | '=') || c.is_control())
}

fn commons(sites: &[Site]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for site in sites {
        let dotgit = site.base.join(".git");
        if !dotgit.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if let Ok(host) = dotgit.canonicalize()
            && !out.contains(&host)
        {
            out.push(host);
        }
    }
    out
}

pub(crate) fn sees_git(sites: &[Site]) -> bool {
    !commons(sites).is_empty()
}

pub(crate) fn seen(sites: &[Site]) -> Vec<Seen> {
    let mut out: Vec<Seen> = Vec::new();
    let mut add = |host: &Path, at: String| {
        if let Ok(host) = host.canonicalize() {
            let seen = Seen { host, at: at.trim_end_matches('/').to_string() };
            if !out.contains(&seen) {
                out.push(seen);
            }
        }
    };
    for site in sites {
        match site.worktree {
            Some(worktree) => {
                add(worktree, site.target.to_string());
                let dotgit = site.base.join(".git");
                add(&dotgit, dotgit.display().to_string());
            }
            None => add(site.base, site.target.to_string()),
        }
    }
    out
}

pub(crate) fn sites(inst: &Instance) -> Vec<Site<'_>> {
    std::iter::once(Site { base: &inst.base_folder, worktree: inst.worktree.as_deref(), target: &inst.workspace })
        .chain(inst.folders.iter().map(|f| Site { base: &f.base, worktree: f.worktree.as_deref(), target: &f.target }))
        .collect()
}

pub(crate) fn of_instance(inst: &Instance) -> Option<Sandbox> {
    Sandbox::existing(instance_dir(&inst.instance_id).ok()?, &sites(inst), true)
}

pub(crate) fn name(gitdir: &Path) -> String {
    super::checkout_name(gitdir)
}

impl Sandbox {
    pub(crate) fn existing(dir: PathBuf, sites: &[Site], created: bool) -> Option<Sandbox> {
        let commons = commons(sites);
        (!commons.is_empty() && dir.is_dir()).then(|| Sandbox { dir, commons, seen: seen(sites), created })
    }

    pub(crate) fn at(&self, gitdir: &Path) -> Vec<String> {
        if !gitdir.to_str().is_some_and(mountable) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for seen in &self.seen {
            let Ok(rest) = gitdir.strip_prefix(&seen.host) else { continue };
            let at = match rest.to_str() {
                Some("") => seen.at.clone(),
                Some(rest) => format!("{}/{rest}", seen.at),
                None => continue,
            };
            if mountable(&at) && !out.contains(&at) {
                out.push(at);
            }
        }
        out
    }

    fn includes(&self) -> PathBuf {
        self.dir.join(INCLUDES)
    }

    fn hooks_of(&self, gitdir: &Path) -> PathBuf {
        self.dir.join(name(gitdir)).join(HOOKS)
    }

    pub(crate) fn unbound(&self, gitdir: &Path) -> bool {
        self.created && !self.at(gitdir).is_empty() && self.dir.join(name(gitdir)).join(BOUND).symlink_metadata().is_err()
    }

    fn ensure(&self, tree: &Tree, gitdir: &Path, held: Option<&Checkout>) -> Result<PathBuf> {
        let ours = self.hooks_of(gitdir);
        if ours.symlink_metadata().is_ok() {
            return Ok(ours);
        }
        std::fs::create_dir_all(&ours).with_context(|| format!("cannot create {}", ours.display()))?;
        if let Some(held) = held {
            seed(tree, gitdir, held, &ours);
        }
        Ok(ours)
    }

    pub(crate) fn take_hook(&self, gitdir: &Path, held: &Checkout, hook: &str, bytes: &[u8], mode: u32) -> Result<PathBuf> {
        let roots = self.roots();
        let tree = Tree { roots: &roots, budget: &Budget::new(u64::MAX) };
        let to = self.ensure(&tree, gitdir, Some(held))?.join(hook);
        write_new(&to, bytes, mode)?;
        Ok(to)
    }

    pub(crate) fn move_hooks_path(&self, config: &Path, value: &str) -> Result<String> {
        let gitdir = config.parent().context("a config file with no git dir")?;
        let worktree = config.file_name().is_some_and(|n| n == "config.worktree");
        let file = match worktree {
            true => format!("{}-worktree.config", name(gitdir)),
            false => format!("{}.config", name(gitdir)),
        };
        write_atomic(&self.includes().join(&file), &hooks_path_config(value))?;
        let patterns: Vec<String> = self.at(gitdir).iter().flat_map(|at| patterns(at, !worktree)).collect();
        self.include(&file, &patterns, worktree)?;
        Ok(file)
    }

    fn include(&self, file: &str, patterns: &[String], last: bool) -> Result<()> {
        let path = self.includes().join(INCLUDE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        match included(&text, file, patterns, last) {
            Some(text) => write_atomic(&path, &text),
            None => Ok(()),
        }
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.seen.iter().map(|s| s.host.clone()).collect()
    }

    fn git_dirs(&self, tree: &Tree, common: &Path, held: Option<&Checkout>) -> Vec<PathBuf> {
        let mut out = vec![common.to_path_buf()];
        let mut module_roots = vec![common.to_path_buf()];
        for admin in tree.list(&common.join("worktrees")).unwrap_or_default() {
            if tree.kind(&admin) == Kind::Dir {
                module_roots.push(admin);
            }
        }
        let embedded = held.into_iter().flat_map(|h| h.embedded.iter().map(PathBuf::from));
        for dir in embedded.filter(|d| tree.kind(d) == Kind::Dir) {
            out.push(dir.clone());
            module_roots.push(dir);
        }
        for root in module_roots {
            modules(tree, &root.join("modules"), &mut out, 0);
        }
        out
    }

    pub(crate) fn prepare(&self, record: &Record, nested: bool) -> (Vec<String>, Vec<String>) {
        let tell = |what: &Path, why: &str| format!("git guard: not binding the sandbox's own hooks dir over `{}`: {why}", what.display());
        let dir = self.dir.to_str().filter(|d| mountable(d));
        let Some(dir) = dir else {
            return (Vec::new(), vec![tell(&self.dir, UNMOUNTABLE)]);
        };
        let mut mounts = vec![format!("type=bind,source={dir}/{INCLUDES},target={MOUNT},readonly")];
        let mut warnings = Vec::new();
        let roots = self.roots();
        let tree = Tree { roots: &roots, budget: &Budget::new(u64::MAX) };
        let mut done = BTreeSet::new();
        let mut bound = 0;
        for common in &self.commons {
            let held = record.checkouts.get(&key(common));
            for gitdir in self.git_dirs(&tree, common, held) {
                if !done.insert(gitdir.clone()) {
                    continue;
                }
                let hooks = gitdir.join(HOOKS);
                if !gitdir.to_str().is_some_and(mountable) {
                    warnings.push(tell(&hooks, UNMOUNTABLE));
                    continue;
                }
                if self.at(&gitdir).is_empty() {
                    continue;
                }
                bound += 1;
                if bound > MAX_GIT_DIRS {
                    warnings.push(format!(
                        "git guard: the sandbox's own hooks dir is bound over at most {MAX_GIT_DIRS} git dirs; `{}` and \
                         any after it get none",
                        hooks.display()
                    ));
                    return (mounts, warnings);
                }
                match self.prepare_one(&tree, &gitdir, held, nested) {
                    Ok(targets) => mounts.extend(
                        targets.iter().map(|t| format!("type=bind,source={},target={t}", self.hooks_of(&gitdir).display())),
                    ),
                    Err(e) => warnings.push(tell(&hooks, &format!("{e:#}"))),
                }
            }
        }
        (mounts, warnings)
    }

    fn prepare_one(&self, tree: &Tree, gitdir: &Path, held: Option<&Checkout>, nested: bool) -> Result<Vec<String>> {
        let hooks = gitdir.join(HOOKS);
        if tree.kind(gitdir) != Kind::Dir {
            bail!("its git dir is behind a symlink or gone");
        }
        let mut link = None;
        match tree.kind(&hooks) {
            Kind::Dir => {}
            Kind::Missing => {
                let root = self.seen.iter().map(|s| &s.host).filter(|r| hooks.starts_with(r)).min_by_key(|r| r.components().count());
                let root = root.context("outside the bound paths")?;
                let rel = hooks.strip_prefix(root).ok().and_then(Path::to_str).context("not a UTF-8 path")?;
                make_dir(root, rel)?;
            }
            Kind::Symlink => {
                let target = tree.readlink(&hooks).ok();
                let recorded = held.and_then(|h| h.links.get(&key(&hooks)));
                let Some(target) = target.filter(|t| Some(t) == recorded) else {
                    bail!("it is a symlink the git guard's record doesn't hold");
                };
                let end = gitdir.join(&target);
                let end = end.canonicalize().unwrap_or_else(|_| crate::key_guard::lexical(&end));
                if let Some(bound) = self.seen.iter().find(|s| end.starts_with(&s.host)) {
                    bail!(
                        "its recorded symlink leads to `{}`, under `{}`, which the sandbox binds: a bind there would hide \
                         those files in the sandbox, so its hooks there run as they are",
                        end.display(),
                        bound.host.display()
                    );
                }
                link = Some(target);
            }
            _ => bail!("it is not a directory"),
        }
        let at = self.at(gitdir);
        self.ensure(tree, gitdir, held)?;
        let marker = self.dir.join(name(gitdir)).join(BOUND);
        std::fs::write(&marker, "").with_context(|| format!("cannot write {}", marker.display()))?;
        if nested {
            return at
                .iter()
                .map(|a| match &link {
                    None => Ok(format!("{a}/{HOOKS}")),
                    Some(target) => link_end_in_container(a, target),
                })
                .collect();
        }
        let n = name(gitdir);
        let file = format!("{n}.config");
        let path = self.includes().join(&file);
        if path.symlink_metadata().is_err() {
            write_atomic(&path, &hooks_path_config(&format!("{SIDE_MOUNT}/{n}")))?;
        }
        let patterns: Vec<String> = at.iter().flat_map(|a| patterns(a, true)).collect();
        self.include(&file, &patterns, false)?;
        Ok(vec![format!("{SIDE_MOUNT}/{n}")])
    }
}

fn link_end_in_container(at: &str, target: &str) -> Result<String> {
    let end = crate::key_guard::lexical(&Path::new(at).join(target));
    match end.to_str() {
        Some(end) if mountable(end) => Ok(end.to_string()),
        _ => bail!("its recorded symlink leads to `{}`, which a mount spec can't carry", end.display()),
    }
}

const UNMOUNTABLE: &str = "its path holds a `,`, `\"`, `=` or a control character, which a mount spec can't carry";

#[cfg(unix)]
pub(crate) fn submodule_dirs(git_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let tree = Tree { roots: git_dirs, budget: &Budget::new(u64::MAX) };
    let mut out = Vec::new();
    for dir in git_dirs {
        modules(&tree, &dir.join("modules"), &mut out, 0);
    }
    out
}

fn modules(tree: &Tree, dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > MAX_MODULES_DEPTH {
        return;
    }
    for path in tree.list(dir).unwrap_or_default() {
        if tree.kind(&path) != Kind::Dir {
            continue;
        }
        if tree.kind(&path.join("HEAD")) != Kind::Missing {
            out.push(path.clone());
            modules(tree, &path.join("modules"), out, depth + 1);
        } else {
            modules(tree, &path, out, depth + 1);
        }
    }
}

fn seed(tree: &Tree, gitdir: &Path, held: &Checkout, ours: &Path) {
    let hooks = gitdir.join(HOOKS);
    if tree.kind(&hooks) != Kind::Dir {
        return;
    }
    for path in tree.list(&hooks).unwrap_or_default() {
        let Some(hook) = path.file_name() else { continue };
        let to = ours.join(hook);
        if let Some(want) = held.files.get(&key(&path)) {
            if let Ok((bytes, mode)) = tree.read(&path, MAX_ITEM)
                && hash(&bytes) == *want
            {
                let _ = write_new(&to, &bytes, mode);
            }
        } else if let Some(target) = held.links.get(&key(&path))
            && tree.readlink(&path).ok().as_ref() == Some(target)
        {
            let _ = link(target, &to);
        }
    }
}

#[cfg(unix)]
fn link(target: &str, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn link(_: &str, _: &Path) -> std::io::Result<()> {
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode & 0o777);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path).with_context(|| format!("cannot create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    file.write_all(bytes).with_context(|| format!("cannot write {}", path.display()))
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(".{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

fn quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    format!("\"{escaped}\"")
}

fn wild(path: &str) -> String {
    path.chars().fold(String::new(), |mut out, c| {
        if matches!(c, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

pub(crate) fn hooks_path_config(value: &str) -> String {
    format!("[core]\n\thooksPath = {}\n", quote(value))
}

pub(crate) fn patterns(at: &str, common: bool) -> Vec<String> {
    let exact = format!("gitdir:{}", wild(at.trim_end_matches('/')));
    match common {
        true => vec![exact.clone(), format!("{exact}/worktrees/")],
        false => vec![exact],
    }
}

pub(crate) fn included(text: &str, file: &str, patterns: &[String], last: bool) -> Option<String> {
    let entries = listed(text);
    let current: Vec<&String> = entries.iter().filter(|(_, f)| f == file).map(|(p, _)| p).collect();
    if !current.is_empty() && current.iter().copied().eq(patterns.iter()) {
        return None;
    }
    let added: Vec<(String, String)> = patterns.iter().map(|p| (p.clone(), file.to_string())).collect();
    let mut out: Vec<(String, String)> = entries.iter().filter(|(_, f)| f != file).cloned().collect();
    let at = match entries.iter().position(|(_, f)| f == file) {
        Some(first) => first,
        None if last => out.len(),
        None => 0,
    };
    out.splice(at..at, added);
    Some(out.iter().map(|(pattern, file)| format!("[includeIf {}]\n\tpath = {}\n", quote(pattern), quote(file))).collect())
}

fn listed(text: &str) -> Vec<(String, String)> {
    let entries = git::parse_config(text).unwrap_or_default();
    entries
        .into_iter()
        .filter(|e| e.section == "includeif" && e.key == "path")
        .filter_map(|e| Some((e.subsection?, e.value?)))
        .collect()
}

pub(crate) fn is_hooks_path(e: &git::Entry) -> bool {
    e.section == "core" && e.subsection.is_none() && e.key == "hookspath"
}

pub(crate) fn with_hooks_path(text: &str, value: &str) -> String {
    let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    format!("{text}{sep}{}", hooks_path_config(value))
}

pub(crate) const SYSTEM_SCRIPT: &str = r#"set -e
f=/run/devsandbox/git-hooks/config
[ -w /etc ] || { echo "/etc isn't writable" >&2; exit 3; }
if ! grep -qxF "	path = $f" /etc/gitconfig 2>/dev/null; then
  t=/etc/gitconfig.tmp.$$
  { cat /etc/gitconfig 2>/dev/null || true; printf '[include]\n\tpath = %s\n' "$f"; } > "$t"
  chmod 644 "$t"
  mv "$t" /etc/gitconfig
fi
"#;

pub(crate) fn install(rt: &dyn Backend, container: &str) -> Option<String> {
    let script = crate::runtime::fixed_path(SYSTEM_SCRIPT);
    let args = ["exec", "-u", "root", container, crate::runtime::SH, "-c", &script];
    rt.output_quiet(&args).err().map(|e| {
        format!(
            "couldn't include `{MOUNT}/{INCLUDE}` from `/etc/gitconfig` in `{container}` ({e:#}): a `core.hooksPath` \
             the git guard moves out of your checkout doesn't run there"
        )
    })
}

#[cfg(test)]
mod tests;
