//! Guard threads ([`Kind::Guard`], docs/architecture/inbox/model.md,
//! *Threads*): one per item the git guard set aside, keyed by its `G-…` id
//! and owned by the instance whose pass set it aside, so `rm` archives it
//! once answered (a pending one stays live: the question outlives the sandbox).
//! Only the host writes them, always under the git guard's record lock:
//! [`Inbox::guard_sync`] after a pass or an answer, [`Inbox::guard_done`]
//! when the user answers from any client, [`Inbox::guard_gone`] when an
//! answer finds the item gone. Owners never see them (every owner read
//! filters on [`Kind::Thread`]), since the answer is the host user's and its
//! actions run on the host. Their two actions are [`GuardAnswer`], fixed by
//! the kind; no `Action` list a container writes can offer them.
//!
//! A thread still waiting for its answer is never pruned, evicted or
//! archived ([`Thread::awaits_answer`]), so a sandbox planting again and
//! again must not be able to add them without bound: an owner has at most
//! [`MAX_PENDING_GUARD`] pending item threads, and the items past that wait
//! on disk, counted by one overflow thread per owner ([`OVERFLOW`], no
//! answers of its own). Every sync recomputes from the pending items on
//! disk: an open thread whose item isn't among them is closed as gone, so
//! no dead thread holds a slot, answering one promotes the oldest waiting
//! item, and the count falls to done at zero.

use super::{feed, Block, FeedItem, Inbox, ItemKind, Kind, Marker, State, Thread, MAX_FEED};

pub const CLIENT: &str = "host";

pub const MAX_PENDING_GUARD: usize = 10;

pub const OVERFLOW: &str = "waiting";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardAsk {
    pub key: String,
    pub title: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardAnswer {
    Keep,
    Dismiss,
}

impl GuardAnswer {
    pub const ALL: [GuardAnswer; 2] = [GuardAnswer::Keep, GuardAnswer::Dismiss];

    pub fn id(self) -> &'static str {
        match self {
            GuardAnswer::Keep => "keep",
            GuardAnswer::Dismiss => "dismiss",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GuardAnswer::Keep => "Keep it: I made this change",
            GuardAnswer::Dismiss => "Leave it set aside",
        }
    }
}

pub fn refusal(t: &Thread) -> String {
    match t.is_guard_item() {
        true => {
            let id = t.key.as_deref().unwrap_or("<id>");
            format!(
                "thread {} asks about {id}, which the git guard set aside: answer it in the dashboard, or on the host \
                 with `devsandbox guard keep {id}` or `devsandbox guard dismiss {id}`",
                t.id
            )
        }
        false => format!(
            "thread {} counts what the git guard set aside past the Inbox's limit: the next command on a terminal \
             asks about each, and `devsandbox guard ls` lists them",
            t.id
        ),
    }
}

fn overflow_text(n: usize, name: &str) -> (String, String) {
    let (changes, wait) = if n == 1 { ("change", "waits") } else { ("changes", "wait") };
    let title = format!("{n} more {changes} from `{name}` {wait} for your answer");
    let body = format!(
        "The git guard set aside {n} more {changes} from instance `{name}` than the Inbox lists at once. Each gets \
         its own question here as you answer the ones listed. The next command on a terminal that covers their \
         checkout asks about each of them too, and `devsandbox guard ls` lists them all."
    );
    (title, body)
}

impl Thread {
    pub fn awaits_answer(&self) -> bool {
        self.kind == Kind::Guard && self.state != Some(State::Done)
    }

    pub fn is_guard_item(&self) -> bool {
        self.kind == Kind::Guard && self.key.as_deref() != Some(OVERFLOW)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Synced {
    pub put: usize,
    pub waiting: usize,
}

impl Inbox {
    pub fn guard_put(&mut self, owner: &str, owner_name: &str, at: u64, ask: GuardAsk) -> bool {
        if self.threads.iter().any(|t| t.is_guard_item() && t.key.as_deref() == Some(ask.key.as_str())) {
            return false;
        }
        let id = self.new_guard_thread(owner, owner_name, at, ask);
        self.enforce_cap(owner, id);
        true
    }

    fn new_guard_thread(&mut self, owner: &str, owner_name: &str, at: u64, ask: GuardAsk) -> u64 {
        let id = self.next_id();
        let seq = self.next_id();
        let blocks = vec![Block::Markdown { text: ask.body }];
        let message = ItemKind::Message { id: ask.key.clone(), blocks, edited: false, withdrawn: false, form: None };
        let thread = Thread {
            id,
            owner: owner.to_string(),
            owner_name: owner_name.to_string(),
            key: Some(ask.key),
            kind: Kind::Guard,
            unread: true,
            title: ask.title,
            state: Some(State::NeedsYou),
            updated_at: at,
            feed: vec![FeedItem { seq, at, kind: message }],
            ..Thread::default()
        };
        self.threads.insert(0, thread);
        id
    }

    pub fn guard_sync(
        &mut self,
        owner: &str,
        owner_name: &str,
        at: u64,
        pending: &[String],
        ask: &dyn Fn(&str) -> Option<GuardAsk>,
    ) -> Synced {
        let dead: Vec<String> = self
            .threads
            .iter()
            .filter(|t| t.owner == owner && t.is_guard_item() && t.awaits_answer())
            .filter_map(|t| t.key.clone())
            .filter(|key| !pending.contains(key))
            .collect();
        for key in dead {
            self.guard_gone(&key, at);
        }
        let threaded = |inbox: &Inbox, key: &str| inbox.threads.iter().any(|t| t.is_guard_item() && t.key.as_deref() == Some(key));
        let open = self.threads.iter().filter(|t| t.owner == owner && t.is_guard_item() && t.awaits_answer()).count();
        let mut free = MAX_PENDING_GUARD.saturating_sub(open);
        let mut synced = Synced::default();
        for key in pending {
            if threaded(self, key) {
                continue;
            }
            if free == 0 {
                synced.waiting += 1;
                continue;
            }
            if let Some(ask) = ask(key) {
                self.guard_put(owner, owner_name, at, ask);
                synced.put += 1;
                free -= 1;
            }
        }
        self.guard_overflow(owner, owner_name, at, synced.waiting);
        synced
    }

    fn guard_overflow(&mut self, owner: &str, owner_name: &str, at: u64, waiting: usize) {
        let pos = self.threads.iter().position(|t| t.kind == Kind::Guard && t.owner == owner && t.key.as_deref() == Some(OVERFLOW));
        let Some(pos) = pos else {
            if waiting > 0 {
                let (title, body) = overflow_text(waiting, owner_name);
                self.new_guard_thread(owner, owner_name, at, GuardAsk { key: OVERFLOW.into(), title, body });
            }
            return;
        };
        let t = &mut self.threads[pos];
        if waiting == 0 {
            if t.state != Some(State::Done) {
                t.state = Some(State::Done);
                t.updated_at = t.updated_at.max(at);
            }
            return;
        }
        let name = if owner_name.is_empty() { t.owner_name.clone() } else { owner_name.to_string() };
        let (title, body) = overflow_text(waiting, &name);
        if t.title == title && t.state != Some(State::Done) {
            return;
        }
        t.title = title;
        t.owner_name = name;
        t.state = Some(State::NeedsYou);
        t.unread = true;
        t.archived = false;
        t.updated_at = t.updated_at.max(at);
        for item in &mut t.feed {
            if let ItemKind::Message { blocks, .. } = &mut item.kind {
                *blocks = vec![Block::Markdown { text: body.clone() }];
            }
        }
    }

    pub fn guard_gone(&mut self, key: &str, at: u64) -> Vec<String> {
        let mut owners = Vec::new();
        for pos in 0..self.threads.len() {
            let t = &self.threads[pos];
            if !t.is_guard_item() || !t.awaits_answer() || t.key.as_deref() != Some(key) {
                continue;
            }
            let seq = self.next_id();
            let t = &mut self.threads[pos];
            feed::push(&mut t.feed, FeedItem { seq, at, kind: ItemKind::Marker(Marker::Gone) });
            feed::cap(&mut t.feed, MAX_FEED);
            t.state = Some(State::Done);
            t.updated_at = t.updated_at.max(at);
            owners.push(t.owner.clone());
        }
        owners
    }

    pub fn guard_done(&mut self, key: &str, at: u64, answer: GuardAnswer) -> bool {
        let mut changed = false;
        for pos in 0..self.threads.len() {
            let t = &self.threads[pos];
            if !t.is_guard_item() || t.key.as_deref() != Some(key) {
                continue;
            }
            let last = t.feed.iter().rev().find_map(|i| match &i.kind {
                ItemKind::Action { action, .. } => Some(action.as_str()),
                _ => None,
            });
            let was_done = t.state == Some(State::Done);
            if was_done && last == Some(answer.id()) {
                continue;
            }
            let pressed = ItemKind::Action { action: answer.id().into(), label: answer.label().into(), client: CLIENT.into() };
            let mut items = vec![pressed];
            if !was_done {
                items.push(ItemKind::Marker(Marker::Done { client: CLIENT.into() }));
            }
            let seqs: Vec<u64> = items.iter().map(|_| self.next_id()).collect();
            let t = &mut self.threads[pos];
            for (seq, kind) in seqs.into_iter().zip(items) {
                feed::push(&mut t.feed, FeedItem { seq, at, kind });
            }
            feed::cap(&mut t.feed, MAX_FEED);
            t.state = Some(State::Done);
            t.updated_at = t.updated_at.max(at);
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::{ops, Op, SinkAction, ThreadPut, RETENTION, THREADS_PER_OWNER};

    fn ask(key: &str) -> GuardAsk {
        GuardAsk { key: key.into(), title: format!("A sandbox changed {key}"), body: "b".into() }
    }

    fn guard(inbox: &Inbox, key: &str) -> Option<Thread> {
        inbox.threads.iter().find(|t| t.kind == Kind::Guard && t.key.as_deref() == Some(key)).cloned()
    }

    fn owner_put(key: &str) -> ThreadPut {
        ThreadPut { key: key.into(), title: "mine".into(), state: State::NeedsYou, ..ThreadPut::default() }
    }

    #[test]
    fn its_owner_never_sees_or_touches_a_guard_thread() {
        let mut inbox = Inbox::default();
        assert!(inbox.guard_put("web-id", "web", 1, ask("G-1")));
        let before = guard(&inbox, "G-1").unwrap();
        assert!(inbox.threads_for("web-id").is_empty(), "thread ls");
        assert_eq!(ops::thread_id(&inbox, "web-id", "G-1"), None, "no owner address reaches it");

        inbox.apply_sink("web-id", "web", 2, SinkAction::Put { at: 2, put: owner_put("G-1") });
        let send = crate::inbox::MessageSend { thread: "G-1".into(), id: "m".into(), blocks: Vec::new() };
        inbox.apply_sink("web-id", "web", 3, SinkAction::Send { at: 3, send });
        inbox.apply_sink("web-id", "web", 4, SinkAction::Withdraw { thread: "G-1".into(), id: "G-1".into() });
        inbox.apply_sink("web-id", "web", 5, SinkAction::Rm { key: "G-1".into() });
        assert_eq!(guard(&inbox, "G-1"), Some(before.clone()), "a container's put, send, withdraw and rm leave it alone");

        let id = before.id;
        for op in [Op::Act { thread: id, action: "keep".into() }, Op::Reply { thread: id, text: "x".into() }, Op::MarkDone(id), Op::Reopen(id)] {
            inbox.apply(&op, 6, "tui");
        }
        assert!(inbox.events_for("web-id").is_empty(), "devsbd events");
        let pos = inbox.threads.iter().position(|t| t.kind == Kind::Guard).unwrap();
        inbox.threads[pos].events.push(crate::inbox::Event { id: "e-1".into(), ..crate::inbox::Event::of(crate::inbox::EventKind::Done) });
        assert!(inbox.events_for("web-id").is_empty(), "never read from a guard thread, whatever it held");
        assert_eq!(guard(&inbox, "G-1").unwrap().state, Some(State::NeedsYou), "only an answer marks it done");
    }

    #[test]
    fn one_guard_thread_per_item() {
        let mut inbox = Inbox::default();
        assert!(inbox.guard_put("web-id", "web", 1, ask("G-1")));
        assert!(!inbox.guard_put("web-id", "web", 2, ask("G-1")));
        assert_eq!(inbox.threads.len(), 1);
        let t = &inbox.threads[0];
        assert!(t.unread && t.needs_you() && t.actions.is_empty(), "its actions come from the kind");
    }

    #[test]
    fn a_pending_guard_thread_is_never_pruned_or_evicted() {
        let mut inbox = Inbox::default();
        inbox.guard_put("web-id", "web", 1, ask("G-1"));
        inbox.threads[0].archived = true;
        let late = 10 * RETENTION;
        inbox.prune(late);
        assert!(guard(&inbox, "G-1").is_some(), "archived and old, but still waiting for its answer");
        for n in 0..THREADS_PER_OWNER {
            inbox.put("web-id", "web", 2 + n as u64, owner_put(&format!("k{n}")));
        }
        assert!(guard(&inbox, "G-1").is_some(), "the oldest of the owner's, yet never evicted");
        assert_eq!(inbox.threads.len(), THREADS_PER_OWNER);
        assert_eq!(ops::thread_id(&inbox, "web-id", "k0"), None, "the oldest other thread went instead");

        inbox.guard_done("G-1", 2, GuardAnswer::Dismiss);
        inbox.prune(late);
        assert!(guard(&inbox, "G-1").is_none(), "answered: retention as usual");
    }

    #[test]
    fn rm_archives_an_answered_guard_thread_but_never_a_pending_one() {
        let mut inbox = Inbox::default();
        inbox.guard_put("web-id", "web", 1, ask("G-1"));
        inbox.guard_put("web-id", "web", 1, ask("G-2"));
        inbox.guard_done("G-2", 2, GuardAnswer::Keep);
        assert_eq!(inbox.archive_owner("web-id"), 1);
        let pending = guard(&inbox, "G-1").unwrap();
        assert!(!pending.archived && pending.needs_you(), "still in needs-you after rm");
        assert!(guard(&inbox, "G-2").unwrap().archived);

        inbox.guard_done("G-1", 3, GuardAnswer::Dismiss);
        assert_eq!(inbox.archive_owner("web-id"), 1, "answered: archived like the rest");
    }

    fn sync(inbox: &mut Inbox, owner: &str, pending: &[String]) -> Synced {
        inbox.guard_sync(owner, "web", 5, pending, &|key: &str| Some(ask(key)))
    }

    fn open(inbox: &Inbox, owner: &str) -> usize {
        inbox.threads.iter().filter(|t| t.owner == owner && t.is_guard_item() && t.awaits_answer()).count()
    }

    fn overflow(inbox: &Inbox, owner: &str) -> Option<Thread> {
        inbox.threads.iter().find(|t| t.owner == owner && t.kind == Kind::Guard && !t.is_guard_item()).cloned()
    }

    #[test]
    fn a_flood_holds_at_the_cap_and_one_thread_counts_the_rest() {
        let mut inbox = Inbox::default();
        inbox.guard_put("other-id", "other", 1, ask("G-other"));
        let pending: Vec<String> = (0..25).map(|n| format!("G-{n:02}")).collect();
        assert_eq!(sync(&mut inbox, "web-id", &pending), Synced { put: MAX_PENDING_GUARD, waiting: 15 });
        for _ in 0..50 {
            sync(&mut inbox, "web-id", &pending);
        }
        assert_eq!(open(&inbox, "web-id"), MAX_PENDING_GUARD);
        assert_eq!(inbox.threads.len(), MAX_PENDING_GUARD + 2, "a sync again and again adds nothing");
        let t = overflow(&inbox, "web-id").unwrap();
        assert_eq!(t.title, "15 more changes from `web` wait for your answer");
        assert!(t.needs_you() && t.awaits_answer() && t.actions.is_empty());
        let body = feed::markdown_of(match &t.feed[0].kind {
            ItemKind::Message { blocks, .. } => blocks,
            other => panic!("{other:?}"),
        });
        assert!(body.contains("The next command on a terminal") && body.contains("`devsandbox guard ls`"), "{body}");
        assert_eq!(open(&inbox, "other-id"), 1, "another instance's question is never buried");
        assert!(guard(&inbox, "G-00").is_some() && guard(&inbox, "G-10").is_none(), "oldest first");
        assert!(crate::inbox::wire::ThreadDetail::of(&t).actions.is_empty(), "no answers of its own");
    }

    #[test]
    fn slots_refill_as_items_are_answered_and_the_count_ends_done() {
        let mut inbox = Inbox::default();
        let mut pending: Vec<String> = (0..13).map(|n| format!("G-{n:02}")).collect();
        sync(&mut inbox, "web-id", &pending);
        for key in ["G-00", "G-01"] {
            inbox.guard_done(key, 6, GuardAnswer::Keep);
            pending.retain(|k| k != key);
        }
        assert_eq!(sync(&mut inbox, "web-id", &pending), Synced { put: 2, waiting: 1 });
        assert_eq!(overflow(&inbox, "web-id").unwrap().title, "1 more change from `web` waits for your answer");
        assert_eq!(inbox.guard_gone("G-02", 7), ["web-id"]);
        pending.retain(|k| k != "G-02");
        assert_eq!(sync(&mut inbox, "web-id", &pending), Synced { put: 1, waiting: 0 });
        assert_eq!(open(&inbox, "web-id"), MAX_PENDING_GUARD);
        let t = overflow(&inbox, "web-id").unwrap();
        assert!(!t.awaits_answer() && !t.needs_you(), "done at zero");
        assert!(inbox.guard_gone(OVERFLOW, 8).is_empty() && !inbox.guard_done(OVERFLOW, 8, GuardAnswer::Keep), "it is no item");
    }

    #[test]
    fn a_sync_closes_a_thread_whose_item_left_the_disk_and_refills_its_slot() {
        let mut inbox = Inbox::default();
        let mut pending: Vec<String> = (0..11).map(|n| format!("G-{n:02}")).collect();
        sync(&mut inbox, "web-id", &pending);
        inbox.guard_put("other-id", "other", 1, ask("G-other"));
        pending.retain(|k| k != "G-03");
        assert_eq!(sync(&mut inbox, "web-id", &pending), Synced { put: 1, waiting: 0 });
        let t = guard(&inbox, "G-03").unwrap();
        assert_eq!((t.state, t.feed.last().map(|i| i.kind.clone())), (Some(State::Done), Some(ItemKind::Marker(Marker::Gone))));
        assert!(guard(&inbox, "G-10").unwrap().awaits_answer(), "its slot went to the oldest waiting item");
        assert!(!overflow(&inbox, "web-id").unwrap().awaits_answer());
        assert!(guard(&inbox, "G-other").unwrap().awaits_answer(), "another owner's threads are not this sync's");
    }

    #[test]
    fn gone_closes_only_a_pending_thread() {
        let mut inbox = Inbox::default();
        inbox.guard_put("web-id", "web", 1, ask("G-1"));
        inbox.guard_put("web-id", "web", 1, ask("G-2"));
        inbox.guard_done("G-2", 2, GuardAnswer::Keep);
        let answered = guard(&inbox, "G-2");
        assert_eq!(inbox.guard_gone("G-1", 3), ["web-id"]);
        assert!(inbox.guard_gone("G-1", 4).is_empty(), "once");
        assert!(inbox.guard_gone("G-2", 4).is_empty());
        assert_eq!(guard(&inbox, "G-2"), answered, "an answered thread keeps its answer");
        let t = guard(&inbox, "G-1").unwrap();
        assert_eq!((t.state, t.feed.last().map(|i| i.kind.clone())), (Some(State::Done), Some(ItemKind::Marker(Marker::Gone))));
        let view = crate::inbox::wire::FeedItemView::of(t.feed.last().unwrap(), &t.feed);
        assert!(matches!(view, crate::inbox::wire::FeedItemView::Marker { marker: "gone", .. }));
    }

    #[test]
    fn an_answer_marks_it_done_and_a_changed_mind_is_recorded() {
        let mut inbox = Inbox::default();
        inbox.guard_put("web-id", "web", 1, ask("G-1"));
        assert!(!inbox.guard_done("G-2", 2, GuardAnswer::Keep), "another item");
        assert!(inbox.guard_done("G-1", 2, GuardAnswer::Dismiss));
        assert!(!inbox.guard_done("G-1", 3, GuardAnswer::Dismiss), "the same answer again changes nothing");
        assert!(inbox.guard_done("G-1", 4, GuardAnswer::Keep));
        let t = guard(&inbox, "G-1").unwrap();
        assert_eq!((t.state, t.needs_you(), t.updated_at), (Some(State::Done), false, 4));
        let items: Vec<String> = t
            .feed
            .iter()
            .map(|i| match &i.kind {
                ItemKind::Message { .. } => "message".to_string(),
                ItemKind::Action { action, label, .. } => format!("{action}: {label}"),
                ItemKind::Marker(Marker::Done { .. }) => "done".to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(items, ["message", "dismiss: Leave it set aside", "done", "keep: Keep it: I made this change"]);
    }

    #[test]
    fn every_user_op_check_refuses_it_naming_the_guard_commands() {
        use crate::inbox::wire::{self, Addr};
        let mut inbox = Inbox::default();
        inbox.guard_put("web-id", "web", 1, ask("G-1"));
        let at = Addr::id(inbox.threads[0].id);
        let refusals = [
            wire::decide_act(&inbox, &at, "keep"),
            wire::decide_done(&inbox, &at),
            wire::decide_reopen(&inbox, &at),
            wire::decide_reply(&inbox, &at, "hi"),
            wire::decide_submit(&inbox, &at, "G-1", &Default::default()),
        ];
        for r in refusals {
            let e = r.unwrap_err();
            assert_eq!(e.code, "invalid");
            assert!(e.message.contains("`devsandbox guard keep G-1`"), "{}", e.message);
        }
        let detail = wire::ThreadDetail::of(&inbox.threads[0]);
        let actions: Vec<(String, Option<&str>, bool)> = detail.actions.iter().map(|a| (a.id.clone(), a.host, a.sends_event)).collect();
        assert_eq!(actions, [("keep".into(), Some("guard"), false), ("dismiss".into(), Some("guard"), false)]);
        assert_eq!(detail.summary.kind, "guard");
    }
}
