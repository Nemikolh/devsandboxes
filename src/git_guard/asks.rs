use std::path::{Path, PathBuf};

use super::acts::{tell, Answer, Manifest};
use super::keep::list_at;
use crate::inbox::{ops, store, GuardAnswer, GuardAsk};

pub(super) fn inbox(record: &Path) -> PathBuf {
    record.with_file_name(store::FILE)
}

pub(super) fn sync(inbox: &Path, dir: &Path, owner: &str) -> Vec<String> {
    let (listed, _) = match list_at(dir) {
        Ok(listed) => listed,
        Err(e) => return vec![super::one_line(&format!("git guard: cannot list what it set aside for the Inbox: {e:#}"))],
    };
    let mut pending: Vec<_> = listed.into_iter().filter(|l| l.manifest.answer.is_none() && l.manifest.owner == owner).collect();
    pending.sort_by(|a, b| (&a.manifest.time, &a.manifest.id).cmp(&(&b.manifest.time, &b.manifest.id)));
    let name = pending.last().map(|l| l.manifest.instance.clone()).unwrap_or_default();
    let keys: Vec<String> = pending.iter().map(|l| l.manifest.id.clone()).collect();
    let by_key = |key: &str| pending.iter().find(|l| l.manifest.id == key).map(|l| ask(&l.manifest, &l.dir));
    match ops::guard_sync(inbox, owner, &name, &keys, &by_key) {
        Ok(_) => Vec::new(),
        Err(e) => vec![super::one_line(&format!("git guard: cannot add what it set aside to the Inbox: {e:#}"))],
    }
}

pub(super) fn ask(m: &Manifest, at: &Path) -> GuardAsk {
    GuardAsk {
        key: m.id.clone(),
        title: super::one_line(&format!("A sandbox changed {}", m.path.display())),
        body: format!("{}\n\nDid you make this change?", tell(m, at, "", true)),
    }
}

pub(super) fn answered(inbox: &Path, dir: &Path, m: &Manifest, answer: Answer) -> Option<String> {
    let answer = match answer {
        Answer::Kept => GuardAnswer::Keep,
        Answer::Dismissed => GuardAnswer::Dismiss,
    };
    if let Err(e) = ops::guard_done(inbox, &m.id, answer) {
        return Some(super::one_line(&format!("cannot mark {} answered in the Inbox: {e:#}", m.id)));
    }
    sync(inbox, dir, &m.owner).into_iter().next()
}

pub(super) fn gone(inbox: &Path, dir: &Path, id: &str) -> Option<String> {
    match ops::guard_gone(inbox, id) {
        Ok(owners) => owners.iter().flat_map(|owner| sync(inbox, dir, owner)).next(),
        Err(e) => Some(super::one_line(&format!("cannot mark {id} gone in the Inbox: {e:#}"))),
    }
}
