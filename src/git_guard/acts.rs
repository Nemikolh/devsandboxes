use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::checks::{self, Back, ConfigFile, Flag, Item, Pass, Scope};
use super::fs::{content_of, put_back_item, replace, set_aside_item, Budget, Content, Moved, Tree};
use super::held::Held;
use super::hooks::{is_hooks_path, with_hooks_path, Sandbox, KEY};
use super::lookup::Networks;
use super::record::{key, Checkout};
use crate::commands::run::git;

pub(crate) const MANIFEST: &str = "manifest.toml";
pub(crate) const ITEM: &str = "item";
pub(crate) const LAST: &str = "last";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub id: String,
    pub instance: String,
    #[serde(default)]
    pub owner: String,
    pub checkout: PathBuf,
    pub root: PathBuf,
    pub path: PathBuf,
    pub time: String,
    pub put_back: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub put_back_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
    #[serde(default, rename = "finding")]
    pub findings: Vec<Flag>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Answer {
    Kept,
    Dismissed,
}

pub(crate) struct Ctx<'a> {
    pub record: &'a Checkout,
    pub dir: &'a Path,
    pub instance: &'a str,
    pub owner: &'a str,
    pub now: u64,
    pub budget: &'a Budget,
    pub net: &'a dyn Networks,
    pub sandbox: Option<&'a Sandbox>,
    pub held: Option<&'a Held>,
    pub asking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Acted {
    pub id: Option<String>,
    pub path: PathBuf,
    pub moved: bool,
    pub findings: Vec<String>,
}

#[cfg(test)]
pub(crate) fn apply(ctx: &Ctx, scope: &Scope, pass: Pass) -> Vec<String> {
    apply_noting(ctx, scope, pass, &mut Vec::new())
}

pub(crate) fn apply_noting(ctx: &Ctx, scope: &Scope, pass: Pass, acted: &mut Vec<Acted>) -> Vec<String> {
    let mut tells = Vec::new();
    for (file, _) in &pass.moves {
        match move_key(ctx, scope, file) {
            Ok(Some((tell, id, finding))) => {
                tells.push(tell);
                acted.push(Acted { id: Some(id), path: file.clone(), moved: true, findings: vec![finding] });
            }
            Ok(None) => {}
            Err(e) => tells.push(format!("git guard: cannot move `core.hooksPath` out of `{}`: {e:#}", file.display())),
        }
    }
    for item in &pass.items {
        match act(ctx, scope, item, &pass.urls, pass.into.get(&item.path).map(PathBuf::as_path)) {
            Ok(Some((tell, id))) => {
                tells.push(tell);
                let findings = item.flags.iter().map(ToString::to_string).collect();
                acted.push(Acted { id, path: item.path.clone(), moved: false, findings });
            }
            Ok(None) => {}
            Err(e) => tells.push(format!("git guard: cannot set aside `{}`: {e:#}", item.path.display())),
        }
    }
    for (path, bytes, mode) in &pass.clean {
        if let Err(e) = keep_last(ctx.dir, path, bytes, *mode) {
            tells.push(format!("git guard: cannot keep a copy of `{}`: {e:#}", path.display()));
        }
    }
    tells.extend(pass.warnings.into_iter().map(|w| format!("git guard: {w}")));
    tells.iter().map(|t| super::one_line(t)).collect()
}

fn move_key(ctx: &Ctx, scope: &Scope, file: &Path) -> Result<Option<(String, String, String)>> {
    let sandbox = ctx.sandbox.context("the instance has no hooks dir")?;
    let (root, rel) = scope.root_of(file).context("outside the bound paths")?;
    let rel = rel.to_str().context("not a UTF-8 path")?;
    let roots = [root.clone()];
    let tree = Tree { roots: &roots, budget: &Budget::new(git::MAX_CONFIG) };
    let (bytes, mode) = tree.read(file, git::MAX_CONFIG).with_context(|| format!("cannot read {}", file.display()))?;
    let text = String::from_utf8(bytes).context("not UTF-8")?;
    let entries = git::parse_config(&text).map_err(anyhow::Error::msg)?;
    let held = |e: &git::Entry| ctx.record.holds_key(file, KEY, e.value.as_deref());
    let Some(last) = entries.iter().rfind(|e| is_hooks_path(e)) else { return Ok(None) };
    let moved = last.value.clone().filter(|_| !held(last));
    let mut kept = git::without_entries(&text, |e| is_hooks_path(e) && !held(e)).map_err(anyhow::Error::msg)?;
    let remains = git::parse_config(&kept).map_err(anyhow::Error::msg)?.iter().any(is_hooks_path);
    let recorded = ctx.record.keys.iter().rfind(|k| k.file == file && k.key == KEY).and_then(|k| k.value.clone());
    if let (false, Some(recorded)) = (remains, recorded) {
        kept = with_hooks_path(&kept, &recorded);
    }
    if kept == text {
        return Ok(None);
    }
    let into = moved.as_deref().map(|value| sandbox.move_hooks_path(file, value)).transpose()?;
    replace(&root, rel, kept.as_bytes(), mode).with_context(|| format!("cannot write {}", file.display()))?;
    let Some(value) = moved else { return Ok(None) };
    let id = crate::broker::fresh_id("G-").map_err(anyhow::Error::msg)?;
    let dir = ctx.dir.join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let manifest = Manifest {
        id: id.clone(),
        instance: ctx.instance.to_string(),
        owner: ctx.owner.to_string(),
        checkout: scope.common.clone(),
        root,
        path: file.to_path_buf(),
        time: crate::inbox::rfc3339(ctx.now),
        put_back: format!("it without `core.hooksPath`, moved into the sandbox's own `{}`", into.unwrap_or_default()),
        put_back_hash: None,
        item_hash: None,
        item_mode: None,
        removed: None,
        moved: true,
        answer: None,
        findings: vec![Flag::Key { key: KEY.into(), value: Some(value) }],
    };
    let text = toml::to_string_pretty(&manifest).context("cannot serialize the set-aside manifest")?;
    std::fs::write(dir.join(MANIFEST), text).with_context(|| format!("cannot write {}", dir.join(MANIFEST).display()))?;
    let finding = manifest.findings[0].to_string();
    Ok(Some((tell(&manifest, &dir, "", ctx.asking), id, finding)))
}

fn held_back(ctx: &Ctx, scope: &Scope, path: &Path) -> Option<String> {
    let held = ctx.held?;
    let base = scope.bases.iter().find(|b| b.join(".git") == path)?;
    ctx.record.bases.get(&key(base)).filter(|b| b.gitfile.is_none())?;
    let (root, _) = scope.root_of(path)?;
    match held.put_back(base, &root) {
        Ok(Some(back)) if back.atomic => Some(format!("the git dir it was, moved back from `{}`", back.from.display())),
        Ok(Some(back)) => Some(format!(
            "the git dir it was, moved back from `{}` (checked absent, then renamed: this filesystem has no rename \
             that refuses an existing path, so an empty dir made in between would have been replaced)",
            back.from.display()
        )),
        Ok(None) => None,
        Err(e) => Some(format!("nothing: {e:#}")),
    }
}

fn act(
    ctx: &Ctx,
    scope: &Scope,
    item: &Item,
    urls: &checks::Context,
    into: Option<&Path>,
) -> Result<Option<(String, Option<String>)>> {
    let (root, rel) = scope.root_of(&item.path).context("outside the bound paths")?;
    let rel = rel.to_str().context("not a UTF-8 path")?;
    let id = crate::broker::fresh_id("G-").map_err(anyhow::Error::msg)?;
    let dir = ctx.dir.join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let moved = match set_aside_item(&root, rel, &dir, ITEM, ctx.budget) {
        Ok(moved) => moved,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
    };
    if let Moved::Left(why) = &moved {
        let _ = std::fs::remove_dir(&dir);
        let changed = changed(ctx.instance, &item.path, &crate::inbox::rfc3339(ctx.now), &item.flags);
        return Ok(Some((format!("{changed} devsandbox left it in place: {why}."), None)));
    }
    if moved == Moved::Gone {
        let _ = std::fs::remove_dir(&dir);
        if !item.flags.iter().any(|f| matches!(f, Flag::Missing { .. })) {
            return Ok(None);
        }
        let put_back = match &item.back {
            Back::Recorded(bytes) => match put_back_item(&root, rel, bytes, 0o644) {
                Ok(true) => "the recorded gitfile".to_string(),
                Ok(false) => "nothing: the path exists again".into(),
                Err(e) => format!("nothing: {e:#}"),
            },
            _ => held_back(ctx, scope, &item.path)
                .unwrap_or_else(|| format!("nothing{}", item.hint.map(|h| format!(": {h}")).unwrap_or_default())),
        };
        let changed = changed(ctx.instance, &item.path, &crate::inbox::rfc3339(ctx.now), &item.flags);
        return Ok(Some((format!("{changed} devsandbox put back {put_back}."), None)));
    }
    let taken = dir.join(ITEM);
    let content = content_of(&taken);
    let taken_bytes = content.as_ref().and_then(Content::bytes).map(<[u8]>::to_vec);
    let taken_mode = match &content {
        Some(Content::File(_, mode)) => Some(*mode),
        _ => None,
    };
    let item = &taken_as(ctx, scope, item, taken_bytes.as_deref(), urls);
    let source = match &item.back {
        Back::Nothing => None,
        Back::Taken => taken_bytes.clone().map(|b| (b, taken_mode.unwrap_or(0o644) & 0o666)),
        Back::LastCopy => {
            let last = last_path(ctx.dir, &item.path);
            std::fs::read(&last).ok().map(|b| (b, file_mode(&last).unwrap_or(0o644) & 0o777))
        }
        Back::Recorded(bytes) => Some((bytes.clone(), 0o644)),
    };
    let replacement =
        source.and_then(|(bytes, mode)| stripped(bytes, &item.flags).map(|b| (b, mode))).filter(|(b, _)| Some(b) != taken_bytes.as_ref());
    let (put_back, put_back_hash) = match &replacement {
        None => match (held_back(ctx, scope, &item.path), item.hint) {
            (Some(back), _) => (back, None),
            (None, Some(hint)) => (format!("nothing: {hint}"), None),
            (None, None) => ("nothing".to_string(), None),
        },
        Some((bytes, mode)) => match put_back_item(&root, rel, bytes, *mode) {
            Ok(true) => {
                let what = match item.back {
                    Back::Taken => "it without the include entries",
                    Back::Recorded(_) => "the recorded gitfile",
                    _ => "its last good copy",
                };
                (what.to_string(), Some(checks::hash(bytes)))
            }
            Ok(false) => ("nothing: the path exists again".into(), None),
            Err(e) => (format!("nothing: {e:#}"), None),
        },
    };
    let manifest = Manifest {
        id: id.clone(),
        instance: ctx.instance.to_string(),
        owner: ctx.owner.to_string(),
        checkout: scope.common.clone(),
        root,
        path: item.path.clone(),
        time: crate::inbox::rfc3339(ctx.now),
        put_back,
        put_back_hash,
        item_hash: content.as_ref().map(Content::hash),
        item_mode: taken_mode,
        removed: match moved {
            Moved::Removed(why) => Some(why),
            _ => None,
        },
        moved: false,
        answer: None,
        findings: item.flags.clone(),
    };
    let text = toml::to_string_pretty(&manifest).context("cannot serialize the set-aside manifest")?;
    std::fs::write(dir.join(MANIFEST), text).with_context(|| format!("cannot write {}", dir.join(MANIFEST).display()))?;
    let (Some(gitdir), Some(sandbox), Some(Content::File(bytes, mode))) = (into, ctx.sandbox, &content) else {
        return Ok(Some((tell(&manifest, &dir, "", ctx.asking), Some(id))));
    };
    let hook = item.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let also = match sandbox.take_hook(gitdir, ctx.record, &hook, bytes, *mode) {
        Ok(_) => " Its git dir has no bind of the sandbox's own hooks dir yet, so it is copied there too and runs in the sandbox.".to_string(),
        Err(e) => format!(" It cannot be copied into the sandbox's own hooks dir: {e:#}."),
    };
    Ok(Some((tell(&manifest, &dir, &also, ctx.asking), Some(id))))
}

fn changed(instance: &str, path: &Path, time: &str, flags: &[Flag]) -> String {
    let findings: Vec<String> = flags.iter().map(ToString::to_string).collect();
    format!(
        "instance `{instance}` changed `{}` ({time}), which your own git reads: {}.",
        path.display(),
        findings.join("; ")
    )
}

pub(crate) fn tell(m: &Manifest, dir: &Path, also: &str, asking: bool) -> String {
    let id = &m.id;
    let (did, keeps, dismissed) = match (m.moved, &m.removed, &m.item_hash) {
        (true, _, _) => (
            format!(
                "instance `{}` set {} in `{}` ({}), which your own git reads. devsandbox moved it into the sandbox's own git \
                 config ({id}): its hooks run in the sandbox, not in your host git.",
                m.instance,
                m.findings.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
                m.path.display(),
                m.time,
            ),
            "puts it back in your checkout",
            "leaves it in the sandbox",
        ),
        (false, Some(why), _) => (
            format!("{} devsandbox removed it ({id}: {why}) and put back {}.", changed(&m.instance, &m.path, &m.time, &m.findings), m.put_back),
            "records it as yours",
            "leaves it removed",
        ),
        (false, None, hash) => (
            format!(
                "{} devsandbox set the change aside ({id}, kept in {}) and put back {}.",
                changed(&m.instance, &m.path, &m.time, &m.findings),
                dir.display(),
                m.put_back
            ),
            if hash.is_some() { "puts it back" } else { "records it as yours, and moving it back is yours to do by hand" },
            "leaves it set aside",
        ),
    };
    if asking {
        return super::one_line(&format!("{did}{also}"));
    }
    super::one_line(&format!(
        "{did}{also} If you made this change, `devsandbox guard keep {id}` {keeps}; `devsandbox guard dismiss {id}` {dismissed}."
    ))
}

fn taken_as(ctx: &Ctx, scope: &Scope, item: &Item, taken: Option<&[u8]>, urls: &checks::Context) -> Item {
    let Some(bytes) = taken else { return item.clone() };
    let mut item = match item.config {
        ConfigFile::Not => item.clone(),
        _ => checks::rederive(scope, ctx.record, item, bytes, ctx.net, urls),
    };
    for flag in &mut item.flags {
        if let Flag::File { hash, .. } = flag {
            *hash = checks::hash(bytes);
        }
    }
    item
}

fn stripped(bytes: Vec<u8>, flags: &[Flag]) -> Option<Vec<u8>> {
    if !flags.iter().any(|f| matches!(f, Flag::Include { .. })) {
        return Some(bytes);
    }
    let text = String::from_utf8(bytes).ok()?;
    let drop = |e: &git::Entry| {
        checks::is_include(e)
            && flags.iter().any(|f| {
                matches!(f, Flag::Include { key, value, .. } if *key == e.name() && e.value.as_deref() == Some(value.as_str()))
            })
    };
    git::without_entries(&text, drop).ok().map(String::into_bytes)
}

pub(crate) fn last_path(dir: &Path, path: &Path) -> PathBuf {
    dir.join(LAST).join(&checks::hash(path.as_os_str().as_encoded_bytes())[..16])
}

fn keep_last(dir: &Path, path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let last = last_path(dir, path);
    if std::fs::read(&last).is_ok_and(|kept| kept == bytes) && file_mode(&last).is_none_or(|m| m & 0o777 == kept_mode(mode)) {
        return Ok(());
    }
    let parent = last.parent().context("last copy path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let tmp = last.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    set_mode(&tmp, mode)?;
    std::fs::rename(&tmp, &last).with_context(|| format!("cannot write {}", last.display()))
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    path.symlink_metadata().ok().filter(|m| m.is_file()).map(|m| m.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn file_mode(_: &Path) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(kept_mode(mode)))
        .with_context(|| format!("cannot set the mode of {}", path.display()))
}

fn kept_mode(mode: u32) -> u32 {
    mode & 0o777 | 0o600
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}
