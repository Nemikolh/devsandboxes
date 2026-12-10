use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::checks::{self, Back, Flag, Item, Pass, Scope};
use super::fs::{put_back_item, set_aside_item, Budget, Moved};
use crate::commands::run::git;

pub(crate) const MANIFEST: &str = "manifest.toml";
pub(crate) const ITEM: &str = "item";
pub(crate) const LAST: &str = "last";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub id: String,
    pub instance: String,
    pub checkout: PathBuf,
    pub path: PathBuf,
    pub time: String,
    pub put_back: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<String>,
    #[serde(default, rename = "finding")]
    pub findings: Vec<Flag>,
}

pub(crate) struct Ctx<'a> {
    pub dir: &'a Path,
    pub instance: &'a str,
    pub now: u64,
    pub budget: &'a Budget,
}

pub(crate) fn apply(ctx: &Ctx, scope: &Scope, pass: Pass) -> Vec<String> {
    let mut tells = Vec::new();
    for item in &pass.items {
        match act(ctx, scope, item) {
            Ok(Some(tell)) => tells.push(tell),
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
    tells
}

fn act(ctx: &Ctx, scope: &Scope, item: &Item) -> Result<Option<String>> {
    let (root, rel) = scope.root_of(&item.path).context("outside the bound paths")?;
    let rel = rel.to_str().context("not a UTF-8 path")?;
    let id = crate::broker::asks::fresh_id("G-").map_err(anyhow::Error::msg)?;
    let dir = ctx.dir.join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let moved = match set_aside_item(&root, rel, &dir, ITEM, ctx.budget) {
        Ok(moved) => moved,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
    };
    if moved == Moved::Left {
        let _ = std::fs::remove_dir(&dir);
        let findings: Vec<String> = item.flags.iter().map(ToString::to_string).collect();
        return Ok(Some(format!(
            "git guard left `{}` in place (instance `{}`, {}): {}; copying it to the data dir's filesystem would pass the pass's copy budget",
            item.path.display(),
            ctx.instance,
            crate::inbox::rfc3339(ctx.now),
            findings.join("; "),
        )));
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
            _ => format!("nothing{}", item.hint.map(|h| format!(": {h}")).unwrap_or_default()),
        };
        let findings: Vec<String> = item.flags.iter().map(ToString::to_string).collect();
        return Ok(Some(format!(
            "git guard: `{}` (instance `{}`, {}): {}; put back {put_back}",
            item.path.display(),
            ctx.instance,
            crate::inbox::rfc3339(ctx.now),
            findings.join("; "),
        )));
    }
    let taken = dir.join(ITEM);
    let taken_bytes = (item.back != Back::Nothing).then(|| git::read_regular(&taken).ok()).flatten();
    let source = match &item.back {
        Back::Nothing => None,
        Back::Taken => taken_bytes.clone().map(|b| (b, file_mode(&taken).unwrap_or(0o644) & 0o666)),
        Back::LastCopy => {
            let last = last_path(ctx.dir, &item.path);
            std::fs::read(&last).ok().map(|b| (b, file_mode(&last).unwrap_or(0o644) & 0o777))
        }
        Back::Recorded(bytes) => Some((bytes.clone(), 0o644)),
    };
    let replacement =
        source.and_then(|(bytes, mode)| stripped(bytes, &item.flags).map(|b| (b, mode))).filter(|(b, _)| Some(b) != taken_bytes.as_ref());
    let put_back = match &replacement {
        None => match item.hint {
            Some(hint) => format!("nothing: {hint}"),
            None => "nothing".to_string(),
        },
        Some((bytes, mode)) => match put_back_item(&root, rel, bytes, *mode) {
            Ok(true) if item.back == Back::Taken => "it without the include entries".into(),
            Ok(true) if matches!(item.back, Back::Recorded(_)) => "the recorded gitfile".into(),
            Ok(true) => "its last good copy".into(),
            Ok(false) => "nothing: the path exists again".into(),
            Err(e) => format!("nothing: {e:#}"),
        },
    };
    let manifest = Manifest {
        id: id.clone(),
        instance: ctx.instance.to_string(),
        checkout: scope.common.clone(),
        path: item.path.clone(),
        time: crate::inbox::rfc3339(ctx.now),
        put_back,
        removed: match moved {
            Moved::Removed(why) => Some(why),
            _ => None,
        },
        findings: item.flags.clone(),
    };
    let text = toml::to_string_pretty(&manifest).context("cannot serialize the set-aside manifest")?;
    std::fs::write(dir.join(MANIFEST), text).with_context(|| format!("cannot write {}", dir.join(MANIFEST).display()))?;
    Ok(Some(tell(&manifest, &dir)))
}

pub(crate) fn tell(m: &Manifest, dir: &Path) -> String {
    let findings: Vec<String> = m.findings.iter().map(ToString::to_string).collect();
    let kept = match &m.removed {
        Some(why) => format!("removed: {why}"),
        None => format!("kept in {}", dir.display()),
    };
    format!(
        "git guard set aside `{}` ({}, instance `{}`, {}): {}; put back {}; {kept}",
        m.path.display(),
        m.id,
        m.instance,
        m.time,
        findings.join("; "),
        m.put_back,
    )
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
