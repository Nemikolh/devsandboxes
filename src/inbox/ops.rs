//! Every Inbox read and mutation, as a function over a store path: the one
//! layer the TUI, the bridge's notify sink, `devsandbox rm`, the git guard
//! and the control handler go through, and what the daemon's API handlers
//! are thin calls into (docs/architecture/inbox/model.md, *`ops`*). One code
//! path per verb is what makes every client produce identical events.
//!
//! Each mutation is one locked read-modify-write ([`store::update_at`]), and
//! times are minted inside it, so stamps follow the order writers serialize
//! in rather than the order they happened to read the clock. Reads take the
//! store's shared lock ([`store::load_at`]). The path is a parameter so tests
//! and a daemon can point at their own file; callers that want the default
//! pass [`store::path`].
//!
//! `client` (`tui`, `cli`, `api:<name>`) is recorded on the feed items a user
//! op adds, for the user's audit; owners never see it, so events carry none.
//! [`apply_if`] runs a check against the store under the same lock as the
//! write: [`Inbox::apply`] treats a stale id or action as a silent no-op,
//! and an API client must instead hear `not-found`.
//!
//! User ops address threads by their store id ([`super::Thread::id`]),
//! which is persisted and stable across dashboards; [`thread_id`] maps the
//! `(owner, key)` pair an external client knows to that id.

use std::path::Path;
use std::time::SystemTime;

use anyhow::Result;

use super::guard::Synced;
use super::{store, Event, GuardAnswer, GuardAsk, Inbox, Kind, Op, Shown, SinkAction, Thread};

fn now() -> u64 {
    crate::state::Instance::now()
}

pub fn load(path: &Path) -> Result<Inbox> {
    store::load_at(path)
}

pub fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    store::stamp_at(path)
}

pub fn generation() -> u64 {
    store::generation()
}

pub fn wait_changed(seen: u64, timeout: std::time::Duration) -> u64 {
    store::wait_changed(seen, timeout)
}

pub fn apply(path: &Path, ops: &[Op], client: &str) -> Result<()> {
    store::update_at(path, |inbox| {
        let now = now();
        ops.iter().for_each(|op| inbox.apply(op, now, client));
    })
}

pub fn apply_if<E>(
    path: &Path,
    client: &str,
    decide: impl FnOnce(&Inbox) -> Result<Vec<Op>, E>,
) -> Result<Result<(), E>> {
    store::update_at(path, |inbox| {
        let ops = decide(inbox)?;
        let now = now();
        ops.iter().for_each(|op| inbox.apply(op, now, client));
        Ok(())
    })
}

pub fn sink(path: &Path, owner: &str, owner_name: &str, action: SinkAction) -> Result<Option<Shown>> {
    store::update_at(path, |inbox| inbox.apply_sink(owner, owner_name, now(), action))
}

pub fn archive(path: &Path, owner: &str) -> Result<usize> {
    store::update_at(path, |inbox| {
        let archived = inbox.archive_owner(owner);
        inbox.prune(now());
        archived
    })
}

pub fn guard_sync(
    path: &Path,
    owner: &str,
    owner_name: &str,
    pending: &[String],
    ask: &dyn Fn(&str) -> Option<GuardAsk>,
) -> Result<Synced> {
    store::update_at(path, |inbox| inbox.guard_sync(owner, owner_name, now(), pending, ask))
}

pub fn guard_gone(path: &Path, key: &str) -> Result<Vec<String>> {
    store::update_at(path, |inbox| inbox.guard_gone(key, now()))
}

pub fn guard_done(path: &Path, key: &str, answer: GuardAnswer) -> Result<bool> {
    store::update_at(path, |inbox| inbox.guard_done(key, now(), answer))
}

pub fn events(path: &Path, owner: &str) -> Result<Vec<(String, Event)>> {
    Ok(store::load_at(path)?.events_for(owner))
}

pub fn ack(path: &Path, owner: &str, ids: &[String]) -> Result<usize> {
    store::update_at(path, |inbox| inbox.ack(owner, ids))
}

pub fn threads(path: &Path, owner: &str) -> Result<Vec<Thread>> {
    Ok(store::load_at(path)?.threads_for(owner).into_iter().cloned().collect())
}

pub fn thread_id(inbox: &Inbox, owner: &str, key: &str) -> Option<u64> {
    inbox
        .threads
        .iter()
        .find(|t| t.owner == owner && t.kind == Kind::Thread && t.key.as_deref() == Some(key))
        .map(|t| t.id)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::devsbd::notify::{Level, Record};
    use crate::inbox::{Compose, ItemKind, State, ThreadPut, RETENTION};

    fn store_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsandbox-inbox-ops-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("inbox.json")
    }

    fn put(path: &Path, owner: &str, key: &str, at: u64) {
        let put = ThreadPut {
            key: key.into(),
            title: key.into(),
            state: State::NeedsYou,
            compose: Some(Compose::default()),
            ..ThreadPut::default()
        };
        store::update_at(path, |i| i.put(owner, owner, at, put)).unwrap();
    }

    fn id(path: &Path, owner: &str, key: &str) -> u64 {
        thread_id(&load(path).unwrap(), owner, key).unwrap()
    }

    #[test]
    fn a_user_batch_enqueues_events_stamped_at_apply() {
        let path = store_path("batch");
        put(&path, "d", "pr-1", 1);
        let thread = id(&path, "d", "pr-1");
        let before = now();
        let batch = [Op::MarkRead(thread), Op::Reply { thread, text: "hi".into() }, Op::MarkDone(thread)];
        apply(&path, &batch, "cli").unwrap();
        let after = now();

        let events = events(&path, "d").unwrap();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events.iter().all(|(key, _)| key == "pr-1"));
        assert_eq!(events[0].1.text.as_deref(), Some("hi"));
        for (_, e) in &events {
            assert!((before..=after).contains(&e.at), "{} not in {before}..={after}", e.at);
        }
        assert_eq!(events[0].1.at, events[1].1.at);
        let inbox = load(&path).unwrap();
        assert!(!inbox.threads[0].unread);
        assert_eq!(inbox.threads[0].state, Some(State::Done));
        assert!(matches!(&inbox.threads[0].feed[0].kind, ItemKind::Reply { client, .. } if client == "cli"));
    }

    #[test]
    fn apply_if_refuses_before_writing_anything() {
        let path = store_path("apply-if");
        put(&path, "d", "pr-1", 1);
        let thread = id(&path, "d", "pr-1");
        let before = stamp(&path);

        let refused = apply_if(&path, "api:x", |inbox| {
            assert_eq!(inbox.threads.len(), 1, "decide sees the store");
            Err("not-found")
        })
        .unwrap();
        assert_eq!(refused, Err("not-found"));
        assert!(events(&path, "d").unwrap().is_empty());
        assert_eq!(stamp(&path), before);

        let applied = apply_if::<()>(&path, "api:x", |_| Ok(vec![Op::Reply { thread, text: "hi".into() }])).unwrap();
        assert_eq!(applied, Ok(()));
        assert_eq!(events(&path, "d").unwrap().len(), 1);
    }

    #[test]
    fn ack_drops_only_the_owners_events() {
        let path = store_path("ack");
        put(&path, "d", "pr-1", 1);
        put(&path, "a", "pr-1", 1);
        let (d, a) = (id(&path, "d", "pr-1"), id(&path, "a", "pr-1"));
        apply(&path, &[Op::Reply { thread: d, text: "x".into() }, Op::Reply { thread: a, text: "y".into() }], "tui")
            .unwrap();
        let d_ids: Vec<String> = events(&path, "d").unwrap().into_iter().map(|(_, e)| e.id).collect();
        let a_ids: Vec<String> = events(&path, "a").unwrap().into_iter().map(|(_, e)| e.id).collect();
        assert_eq!(ack(&path, "d", &a_ids).unwrap(), 0, "another owner's ids are skipped");
        assert_eq!(ack(&path, "d", &d_ids).unwrap(), 1);
        assert_eq!(ack(&path, "d", &d_ids).unwrap(), 0, "a retried ack is harmless");
        assert!(events(&path, "d").unwrap().is_empty());
        assert_eq!(events(&path, "a").unwrap().len(), 1);
    }

    #[test]
    fn archive_hides_the_owners_threads_and_prunes_old_ones() {
        let path = store_path("archive");
        put(&path, "old", "pr-1", 1);
        store::update_at(&path, |i| i.archive_owner("old")).unwrap();
        put(&path, "d", "pr-1", now());
        put(&path, "d", "pr-2", now());
        put(&path, "a", "pr-1", now());

        assert_eq!(archive(&path, "d").unwrap(), 2);
        assert_eq!(archive(&path, "d").unwrap(), 0, "already archived");
        let inbox = load(&path).unwrap();
        assert!(thread_id(&inbox, "old", "pr-1").is_none(), "pruned past {RETENTION}s");
        assert!(thread_id(&inbox, "d", "pr-1").is_some(), "kept as history");
        assert!(threads(&path, "d").unwrap().is_empty(), "archived threads aren't live");
        assert_eq!(threads(&path, "a").unwrap().len(), 1);
    }

    #[test]
    fn sink_stores_and_reports_what_to_show() {
        let path = store_path("sink");
        let record = Record { level: Level::Info, key: None, link: None, msg: "built".into(), at: 0 };
        let shown = sink(&path, "web-id", "web", SinkAction::Push(record)).unwrap().unwrap();
        assert_eq!(shown.line, "web: built");
        let inbox = load(&path).unwrap();
        assert_eq!(inbox.threads[0].owner, "web-id");
        assert!(stamp(&path).is_some());
    }

    #[test]
    fn thread_id_names_the_owners_dispatcher_thread() {
        let path = store_path("lookup");
        let record = Record { level: Level::Info, key: Some("pr-1".into()), link: None, msg: "n".into(), at: 0 };
        sink(&path, "d", "d", SinkAction::Push(record)).unwrap();
        put(&path, "d", "pr-1", 1);
        put(&path, "a", "pr-1", 1);
        let inbox = load(&path).unwrap();
        let d = thread_id(&inbox, "d", "pr-1").unwrap();
        let t = inbox.threads.iter().find(|t| t.id == d).unwrap();
        assert_eq!((t.owner.as_str(), t.kind), ("d", Kind::Thread));
        assert_ne!(Some(d), thread_id(&inbox, "a", "pr-1"));
        assert_eq!(thread_id(&inbox, "d", "pr-9"), None);
        assert_eq!(thread_id(&inbox, "x", "pr-1"), None);
    }
}
