//! Host ask threads ([`Kind::Ask`], docs/architecture/inbox/model.md,
//! *Threads*): a question the host puts to the user for a registry that
//! owns it (a permission request in `broker::asks::Registry`, a web
//! pairing request in `web_devices::pairing::Pairings`, a pending claim
//! version in `credentials.toml`), keyed by the source's id. The registry
//! is the truth, the Inbox a mirror: [`Inbox::ask_sync`] recomputes one
//! source's threads from its pending list, opening a thread for a new id
//! and closing one whose id left with the outcome the source reports
//! ([`AskEnd`]), never another source's. A sync that changes nothing
//! writes nothing, so it can run on every change.
//!
//! Only the host writes them and owners never see them (every owner read
//! matches [`Kind::Thread`]); a question no instance asks is owned by
//! [`super::HOST_OWNER`]. No user op changes one: an answer goes through
//! the source's own decide, and its answers come from [`HostAsk`], never
//! from anything a container or a browser wrote. One awaiting its answer
//! is exempt from caps and retention ([`Thread::awaits_answer`]): the
//! source bounds how many are open. A request id is never reused, so its
//! key is threaded once; a claim version's key comes back when the version
//! is recorded again, and gets a new thread once its last one closed.

use serde::{Deserialize, Serialize};

use super::guard::CLIENT;
use super::{feed, Block, FeedItem, Inbox, ItemKind, Kind, Marker, State, Thread, MAX_FEED};

/// What a host ask thread asks, which fixes the answers it takes, by
/// `type`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HostAsk {
    /// A credential permission request (key `R-…`), answered on the host
    /// (`devsandbox access approve|deny <id>`).
    Access { answers: AccessAnswers },
    /// A web pairing request (key `P-…`, owner `host:`), approved on the
    /// host with the code its device shows (`devsandbox web approve
    /// <code>`, `devsandbox web deny <id>`).
    Pairing,
    /// A credential's pending claim version (key `<credential>:<version>`,
    /// owner `host:`), approved or dropped on the host (`devsandbox access
    /// approve|revoke <credential> --version <v>`).
    Claim { credential: String, version: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessAnswers {
    Scope,
    Presence,
    Login,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Access,
    Pairing,
    Claim,
}

impl Source {
    fn reuses_keys(self) -> bool {
        self == Source::Claim
    }
}

pub fn short_version(version: &str) -> String {
    version.chars().take(12).collect()
}

impl HostAsk {
    pub fn source(&self) -> Source {
        match self {
            HostAsk::Access { .. } => Source::Access,
            HostAsk::Pairing => Source::Pairing,
            HostAsk::Claim { .. } => Source::Claim,
        }
    }

    pub fn answers(&self) -> Vec<(&'static str, &'static str)> {
        match self {
            HostAsk::Access { answers: AccessAnswers::Scope } => {
                vec![("once", "Once"), ("instance", "This instance"), ("always", "Always"), ("deny", "Deny")]
            }
            HostAsk::Access { answers: AccessAnswers::Presence } => {
                vec![("once", "Once"), ("instance", "This instance (this target)"), ("deny", "Deny")]
            }
            HostAsk::Access { answers: AccessAnswers::Login } => vec![("once", "Confirm (store the tokens)"), ("deny", "Deny")],
            HostAsk::Pairing => vec![("approve", "Approve: type the code it shows"), ("deny", "Deny")],
            HostAsk::Claim { .. } => vec![("approve", "Approve"), ("drop", "Drop: revoke this pending version")],
        }
    }

    fn label(&self, answer: &str) -> String {
        match (self, answer) {
            (HostAsk::Pairing, "approve") => return "Approve".into(),
            (HostAsk::Claim { .. }, "drop") => return "Drop".into(),
            (HostAsk::Access { .. }, "deny-once") => return "Deny, this request only (from its popup)".into(),
            _ => {}
        }
        self.answers().into_iter().find(|(id, _)| *id == answer).map_or_else(|| answer.to_string(), |(_, label)| label.to_string())
    }
}

pub fn refusal(t: &Thread) -> String {
    let id = t.key.as_deref().unwrap_or("<id>");
    match &t.ask {
        Some(HostAsk::Access { .. }) | None => format!(
            "thread {} is permission request {id}, answered on the host: answer it in the dashboard, or with \
             `devsandbox access approve {id}` or `devsandbox access deny {id}`",
            t.id
        ),
        Some(HostAsk::Pairing) => format!(
            "thread {} is web pairing request {id}, answered on the host: approve it in the dashboard, or with \
             `devsandbox web approve <code>` and the code the device shows; deny it with `devsandbox web deny {id}`",
            t.id
        ),
        Some(HostAsk::Claim { credential, version }) => {
            let short = short_version(version);
            format!(
                "thread {} is pending claim version {short} of credential `{credential}`, answered on the host: answer it in \
                 the dashboard, or with `devsandbox access approve {credential} --version {short}` or \
                 `devsandbox access revoke {credential} --version {short}`",
                t.id
            )
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskPut {
    pub key: String,
    pub owner: String,
    pub owner_name: String,
    pub title: String,
    pub message: Vec<Block>,
    pub ask: HostAsk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskEnd {
    Answered(String),
    Expired,
}

impl Thread {
    pub fn asks_from(&self, source: Source) -> bool {
        self.kind == Kind::Ask && self.ask.as_ref().is_some_and(|a| a.source() == source)
    }
}

impl Inbox {
    pub fn ask_sync(&mut self, source: Source, at: u64, live: &[AskPut], end_of: &dyn Fn(&str) -> AskEnd) -> Vec<String> {
        let ended: Vec<(usize, String)> = self
            .threads
            .iter()
            .enumerate()
            .filter(|(_, t)| t.asks_from(source) && t.awaits_answer())
            .filter_map(|(pos, t)| t.key.clone().map(|key| (pos, key)))
            .filter(|(_, key)| !live.iter().any(|p| &p.key == key))
            .collect();
        for (pos, key) in ended {
            self.ask_end(pos, at, end_of(&key));
        }
        let mut created = Vec::new();
        for put in live.iter().filter(|p| p.ask.source() == source) {
            let threaded = |t: &Thread| {
                t.asks_from(source) && t.key.as_deref() == Some(put.key.as_str()) && (t.awaits_answer() || !source.reuses_keys())
            };
            if self.threads.iter().any(threaded) {
                continue;
            }
            created.push(put.key.clone());
            self.new_ask_thread(at, put.clone());
        }
        created
    }

    fn new_ask_thread(&mut self, at: u64, put: AskPut) {
        let id = self.next_id();
        let seq = self.next_id();
        let message = ItemKind::Message { id: put.key.clone(), blocks: put.message, edited: false, withdrawn: false, form: None };
        let thread = Thread {
            id,
            owner: put.owner.clone(),
            owner_name: put.owner_name,
            key: Some(put.key),
            kind: Kind::Ask,
            unread: true,
            title: put.title,
            state: Some(State::NeedsYou),
            updated_at: at,
            feed: vec![FeedItem { seq, at, kind: message }],
            ask: Some(put.ask),
            ..Thread::default()
        };
        self.threads.insert(0, thread);
        self.enforce_cap(&put.owner, id);
    }

    fn ask_end(&mut self, pos: usize, at: u64, end: AskEnd) {
        let items = match end {
            AskEnd::Answered(answer) => {
                let label = self.threads[pos].ask.as_ref().map_or_else(|| answer.clone(), |a| a.label(&answer));
                vec![
                    ItemKind::Action { action: answer, label, client: CLIENT.into() },
                    ItemKind::Marker(Marker::Done { client: CLIENT.into() }),
                ]
            }
            AskEnd::Expired => vec![ItemKind::Marker(Marker::Expired)],
        };
        let seqs: Vec<u64> = items.iter().map(|_| self.next_id()).collect();
        let t = &mut self.threads[pos];
        for (seq, kind) in seqs.into_iter().zip(items) {
            feed::push(&mut t.feed, FeedItem { seq, at, kind });
        }
        feed::cap(&mut t.feed, MAX_FEED);
        t.state = Some(State::Done);
        t.updated_at = t.updated_at.max(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::wire::{self, ThreadAddress};
    use crate::inbox::{ops, Field, Op, SinkAction, ThreadPut, HOST_OWNER, RETENTION, THREADS_PER_OWNER};

    fn put(key: &str, answers: AccessAnswers) -> AskPut {
        AskPut {
            key: key.into(),
            owner: "web-id".into(),
            owner_name: "web".into(),
            title: format!("`web` asks ({key})"),
            message: vec![Block::Fields { items: vec![Field { label: "request".into(), value: key.into() }] }],
            ask: HostAsk::Access { answers },
        }
    }

    fn scope(key: &str) -> AskPut {
        put(key, AccessAnswers::Scope)
    }

    fn pairing(key: &str) -> AskPut {
        AskPut {
            key: key.into(),
            owner: HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: "A device wants into devsandbox web: iPhone · Safari".into(),
            message: vec![Block::Fields { items: vec![Field { label: "address".into(), value: "10.0.0.2".into() }] }],
            ask: HostAsk::Pairing,
        }
    }

    const VERSION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn claim(credential: &str) -> AskPut {
        AskPut {
            key: format!("{credential}:{VERSION}"),
            owner: HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: format!("`{credential}` has a new claim version to approve (sentry)"),
            message: vec![Block::Markdown { text: "claim `sentry` (intercept) (version 0123456789ab)\n".into() }],
            ask: HostAsk::Claim { credential: credential.into(), version: VERSION.into() },
        }
    }

    fn ask(inbox: &Inbox, key: &str) -> Option<Thread> {
        inbox.threads.iter().find(|t| t.kind == Kind::Ask && t.key.as_deref() == Some(key)).cloned()
    }

    fn sync(inbox: &mut Inbox, at: u64, live: &[AskPut], end: AskEnd) -> Vec<String> {
        inbox.ask_sync(Source::Access, at, live, &|_| end.clone())
    }

    fn feed_of(t: &Thread) -> Vec<String> {
        t.feed
            .iter()
            .map(|i| match &i.kind {
                ItemKind::Message { .. } => "message".to_string(),
                ItemKind::Action { action, label, client } => format!("{action}: {label} [{client}]"),
                ItemKind::Marker(Marker::Done { client }) => format!("done [{client}]"),
                ItemKind::Marker(Marker::Expired) => "expired".to_string(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_new_id_opens_one_thread_and_a_sync_again_changes_nothing() {
        let mut inbox = Inbox::default();
        assert_eq!(sync(&mut inbox, 1, &[scope("R-1"), scope("R-2")], AskEnd::Expired), ["R-1", "R-2"]);
        let before = inbox.to_json().unwrap();
        for at in 2..5 {
            assert!(sync(&mut inbox, at, &[scope("R-1"), scope("R-2")], AskEnd::Expired).is_empty());
        }
        assert_eq!(inbox.to_json().unwrap(), before, "nothing written");
        let t = ask(&inbox, "R-1").unwrap();
        assert!(t.unread && t.needs_you() && t.awaits_answer() && t.actions.is_empty(), "its answers come from the kind");
        assert_eq!((t.owner.as_str(), t.owner_name.as_str(), t.title.as_str()), ("web-id", "web", "`web` asks (R-1)"));
        assert_eq!(t.ask, Some(HostAsk::Access { answers: AccessAnswers::Scope }));
        let back = Inbox::from_json(&before).unwrap();
        assert_eq!(ask(&back, "R-1").unwrap().ask, t.ask, "the payload is stored");
    }

    #[test]
    fn an_id_gone_from_the_list_closes_with_what_the_source_reports() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1"), put("R-2", AccessAnswers::Presence), scope("R-3")], AskEnd::Expired);
        let end_of = |key: &str| match key {
            "R-1" => AskEnd::Answered("instance".into()),
            "R-2" => AskEnd::Answered("instance".into()),
            _ => AskEnd::Expired,
        };
        assert!(inbox.ask_sync(Source::Access, 5, &[], &end_of).is_empty());
        let one = ask(&inbox, "R-1").unwrap();
        assert_eq!(feed_of(&one), ["message", "instance: This instance [host]", "done [host]"]);
        assert_eq!((one.state, one.needs_you(), one.awaits_answer(), one.updated_at), (Some(State::Done), false, false, 5));
        assert_eq!(feed_of(&ask(&inbox, "R-2").unwrap()), ["message", "instance: This instance (this target) [host]", "done [host]"]);
        assert_eq!(feed_of(&ask(&inbox, "R-3").unwrap()), ["message", "expired"]);
        let closed = inbox.to_json().unwrap();
        sync(&mut inbox, 6, &[], AskEnd::Answered("deny".into()));
        assert_eq!(inbox.to_json().unwrap(), closed, "closed once");
        sync(&mut inbox, 7, &[scope("R-3")], AskEnd::Expired);
        assert_eq!(inbox.to_json().unwrap(), closed, "an id is never threaded twice");
    }

    #[test]
    fn a_request_denied_from_its_popup_closes_saying_so() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired);
        sync(&mut inbox, 2, &[], AskEnd::Answered("deny-once".into()));
        assert_eq!(feed_of(&ask(&inbox, "R-1").unwrap()), ["message", "deny-once: Deny, this request only (from its popup) [host]", "done [host]"]);
    }

    #[test]
    fn its_owner_never_sees_or_touches_an_ask_thread() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired);
        let before = ask(&inbox, "R-1").unwrap();
        assert!(inbox.threads_for("web-id").is_empty(), "thread ls");
        assert_eq!(ops::thread_id(&inbox, "web-id", "R-1"), None, "no owner address reaches it");

        let owner_put = ThreadPut { key: "R-1".into(), title: "mine".into(), state: State::Done, ..ThreadPut::default() };
        inbox.apply_sink("web-id", "web", 2, SinkAction::Put { at: 2, put: owner_put });
        inbox.apply_sink("web-id", "web", 3, SinkAction::Withdraw { thread: "R-1".into(), id: "R-1".into() });
        inbox.apply_sink("web-id", "web", 4, SinkAction::Rm { key: "R-1".into() });
        assert_eq!(ask(&inbox, "R-1"), Some(before.clone()), "a container's put, withdraw and rm leave it alone");

        let id = before.id;
        let ops = [
            Op::Act { thread: id, action: "once".into() },
            Op::Reply { thread: id, text: "x".into() },
            Op::MarkDone(id),
            Op::Reopen(id),
            Op::RemoveThread(id),
            Op::ClearNotify,
        ];
        for op in ops {
            inbox.apply(&op, 6, "tui");
        }
        assert!(inbox.events_for("web-id").is_empty(), "devsbd events");
        let t = ask(&inbox, "R-1").expect("no user op removes it");
        assert_eq!((t.state, t.feed.len()), (Some(State::NeedsYou), 1), "only the source's answer closes it");
    }

    #[test]
    fn a_pending_ask_thread_is_never_pruned_or_evicted_but_rm_archives_it() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired);
        for n in 0..THREADS_PER_OWNER {
            let owner_put = ThreadPut { key: format!("k{n}"), title: "t".into(), state: State::Active, ..ThreadPut::default() };
            inbox.put("web-id", "web", 2 + n as u64, owner_put);
        }
        assert!(ask(&inbox, "R-1").is_some(), "the oldest of the owner's, yet never evicted");
        assert_eq!(ops::thread_id(&inbox, "web-id", "k0"), None, "the oldest other thread went instead");

        assert_eq!(inbox.archive_owner("web-id"), THREADS_PER_OWNER);
        let t = ask(&inbox, "R-1").unwrap();
        assert!(t.archived && !t.needs_you() && t.awaits_answer(), "rm archives it: the question is moot");
        let late = 10 * RETENTION;
        inbox.prune(late);
        assert!(ask(&inbox, "R-1").is_some(), "archived and old, but its source still lists it");

        sync(&mut inbox, 3, &[], AskEnd::Expired);
        inbox.prune(late);
        assert!(ask(&inbox, "R-1").is_none(), "closed: retention as usual");
    }

    #[test]
    fn every_user_op_check_refuses_it_naming_the_access_commands() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired);
        let at = ThreadAddress::id(inbox.threads[0].id);
        let refusals = [
            wire::decide_act(&inbox, &at, "once"),
            wire::decide_done(&inbox, &at),
            wire::decide_reopen(&inbox, &at),
            wire::decide_reply(&inbox, &at, "hi"),
            wire::decide_submit(&inbox, &at, "R-1", &Default::default()),
        ];
        for r in refusals {
            let e = r.unwrap_err();
            assert_eq!(e.code, "invalid");
            assert!(e.message.contains("`devsandbox access approve R-1`") && e.message.contains("`devsandbox access deny R-1`"), "{}", e.message);
        }
        let detail = wire::ThreadDetail::of(&inbox.threads[0]);
        let actions: Vec<(String, Option<&str>, bool, bool)> = detail.actions.iter().map(|a| (a.id.clone(), a.host, a.done, a.sends_event)).collect();
        let answer = |id: &str| (id.to_string(), Some("access"), true, false);
        assert_eq!(actions, [answer("once"), answer("instance"), answer("always"), answer("deny")]);
        assert_eq!((detail.summary.kind, detail.summary.ask.clone()), ("ask", Some(HostAsk::Access { answers: AccessAnswers::Scope })));
    }

    #[test]
    fn each_kind_of_request_takes_its_own_answers() {
        let ids = |answers| HostAsk::Access { answers }.answers().into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(AccessAnswers::Scope), ["once", "instance", "always", "deny"]);
        assert_eq!(ids(AccessAnswers::Presence), ["once", "instance", "deny"], "a presence request is never answered always");
        assert_eq!(ids(AccessAnswers::Login), ["once", "deny"], "a login only confirmed or denied");
        #[cfg(unix)]
        for id in ids(AccessAnswers::Scope) {
            assert_eq!(crate::broker::asks::Answer::parse(id).map(|a| a.marker()), Some(id), "the registry's own markers");
        }
        let wire = serde_json::to_value(HostAsk::Access { answers: AccessAnswers::Presence }).unwrap();
        assert_eq!(wire, serde_json::json!({"type": "access", "answers": "presence"}));
    }

    #[test]
    fn the_two_sources_never_open_or_close_each_others_threads() {
        let mut inbox = Inbox::default();
        assert_eq!(sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired), ["R-1"]);
        assert!(inbox.ask_sync(Source::Pairing, 2, &[scope("R-2")], &|_| AskEnd::Expired).is_empty(), "an access put on the pairing sync");
        assert_eq!(inbox.ask_sync(Source::Pairing, 3, &[pairing("P-1")], &|_| AskEnd::Expired), ["P-1"]);

        sync(&mut inbox, 4, &[], AskEnd::Expired);
        assert_eq!(feed_of(&ask(&inbox, "R-1").unwrap()), ["message", "expired"]);
        let p = ask(&inbox, "P-1").unwrap();
        assert!(p.awaits_answer() && p.feed.len() == 1, "the access sync leaves the pairing thread alone");

        assert_eq!(sync(&mut inbox, 5, &[scope("R-3")], AskEnd::Expired), ["R-3"]);
        inbox.ask_sync(Source::Pairing, 6, &[], &|_| AskEnd::Answered("approve".into()));
        assert!(ask(&inbox, "R-3").unwrap().awaits_answer(), "the pairing sync leaves the access thread alone");
        let p = ask(&inbox, "P-1").unwrap();
        assert_eq!(feed_of(&p), ["message", "approve: Approve [host]", "done [host]"]);
        assert_eq!(p.state, Some(State::Done));
    }

    #[test]
    fn a_pairing_thread_is_the_hosts_and_takes_approve_or_deny() {
        let mut inbox = Inbox::default();
        let end_of = |key: &str| match key {
            "P-2" => AskEnd::Answered("deny".into()),
            _ => AskEnd::Expired,
        };
        inbox.ask_sync(Source::Pairing, 1, &[pairing("P-1"), pairing("P-2"), pairing("P-3")], &end_of);
        let t = ask(&inbox, "P-1").unwrap();
        assert_eq!((t.owner.as_str(), t.owner_name.as_str(), t.needs_you(), t.unread), (HOST_OWNER, "devsandbox", true, true));
        assert!(inbox.threads_for(HOST_OWNER).is_empty() && inbox.events_for(HOST_OWNER).is_empty());
        assert_eq!(ops::thread_id(&inbox, HOST_OWNER, "P-1"), None, "no owner address reaches it");
        assert_eq!(ops::thread_id(&inbox, "devsandbox", "P-1"), None);
        assert_eq!(HostAsk::Pairing.answers().into_iter().map(|(id, _)| id).collect::<Vec<_>>(), ["approve", "deny"]);
        assert_eq!(serde_json::to_value(HostAsk::Pairing).unwrap(), serde_json::json!({"type": "pairing"}));

        let detail = wire::ThreadDetail::of(&t);
        let actions: Vec<(String, Option<&str>, bool, bool)> = detail.actions.iter().map(|a| (a.id.clone(), a.host, a.done, a.sends_event)).collect();
        assert_eq!(actions, [("approve".to_string(), Some("pairing"), true, false), ("deny".to_string(), Some("pairing"), true, false)]);
        let e = wire::decide_act(&inbox, &ThreadAddress::id(t.id), "approve").unwrap_err();
        assert!(e.message.contains("`devsandbox web approve <code>`") && e.message.contains("`devsandbox web deny P-1`"), "{}", e.message);

        inbox.ask_sync(Source::Pairing, 2, &[pairing("P-1")], &end_of);
        assert_eq!(feed_of(&ask(&inbox, "P-2").unwrap()), ["message", "deny: Deny [host]", "done [host]"]);
        assert_eq!(feed_of(&ask(&inbox, "P-3").unwrap()), ["message", "expired"]);
        assert!(ask(&inbox, "P-1").unwrap().awaits_answer());
    }

    fn claim_threads(inbox: &Inbox, key: &str) -> Vec<Thread> {
        inbox.threads.iter().filter(|t| t.kind == Kind::Ask && t.key.as_deref() == Some(key)).cloned().collect()
    }

    #[test]
    fn a_claim_thread_is_the_hosts_and_takes_approve_or_drop() {
        let mut inbox = Inbox::default();
        let key = format!("s:{VERSION}");
        assert_eq!(inbox.ask_sync(Source::Claim, 1, &[claim("s")], &|_| AskEnd::Expired), std::slice::from_ref(&key));
        let t = ask(&inbox, &key).unwrap();
        assert_eq!((t.owner.as_str(), t.owner_name.as_str(), t.needs_you(), t.unread), (HOST_OWNER, "devsandbox", true, true));
        assert!(inbox.threads_for(HOST_OWNER).is_empty() && ops::thread_id(&inbox, HOST_OWNER, &key).is_none());
        let wire = serde_json::to_value(&t.ask).unwrap();
        assert_eq!(wire, serde_json::json!({"type": "claim", "credential": "s", "version": VERSION}));

        let detail = wire::ThreadDetail::of(&t);
        let actions: Vec<(String, String, Option<&str>, bool, bool)> =
            detail.actions.iter().map(|a| (a.id.clone(), a.label.clone(), a.host, a.done, a.sends_event)).collect();
        assert_eq!(actions, [
            ("approve".to_string(), "Approve".to_string(), Some("claim"), true, false),
            ("drop".to_string(), "Drop: revoke this pending version".to_string(), Some("claim"), true, false),
        ]);
        let e = wire::decide_act(&inbox, &ThreadAddress::id(t.id), "approve").unwrap_err();
        for cmd in ["`devsandbox access approve s --version 0123456789ab`", "`devsandbox access revoke s --version 0123456789ab`"] {
            assert!(e.message.contains(cmd), "{}", e.message);
        }
    }

    #[test]
    fn a_claim_version_leaving_closes_approved_or_dropped() {
        let mut inbox = Inbox::default();
        inbox.ask_sync(Source::Claim, 1, &[claim("a"), claim("b")], &|_| AskEnd::Expired);
        let end_of = |key: &str| AskEnd::Answered(if key.starts_with("a:") { "approve" } else { "drop" }.into());
        assert!(inbox.ask_sync(Source::Claim, 2, &[], &end_of).is_empty());
        let a = ask(&inbox, &format!("a:{VERSION}")).unwrap();
        assert_eq!((feed_of(&a), a.state), (vec!["message".to_string(), "approve: Approve [host]".into(), "done [host]".into()], Some(State::Done)));
        let b = ask(&inbox, &format!("b:{VERSION}")).unwrap();
        assert_eq!(feed_of(&b), ["message", "drop: Drop [host]", "done [host]"], "the feed says what was done, not the button's hint");
    }

    #[test]
    fn a_claim_version_recorded_again_after_its_thread_closed_asks_again() {
        let mut inbox = Inbox::default();
        let key = format!("s:{VERSION}");
        inbox.ask_sync(Source::Claim, 1, &[claim("s")], &|_| AskEnd::Expired);
        assert!(inbox.ask_sync(Source::Claim, 2, &[claim("s")], &|_| AskEnd::Expired).is_empty(), "open: not threaded twice");
        inbox.ask_sync(Source::Claim, 3, &[], &|_| AskEnd::Answered("drop".into()));
        assert_eq!(inbox.ask_sync(Source::Claim, 4, &[claim("s")], &|_| AskEnd::Expired), std::slice::from_ref(&key), "dropped, then recorded again");
        let threads = claim_threads(&inbox, &key);
        assert_eq!(threads.iter().map(|t| t.state).collect::<Vec<_>>(), [Some(State::NeedsYou), Some(State::Done)], "the closed one stays as it was");
        let again = inbox.to_json().unwrap();
        inbox.ask_sync(Source::Claim, 5, &[claim("s")], &|_| AskEnd::Expired);
        assert_eq!(inbox.to_json().unwrap(), again, "still idempotent");
    }

    #[test]
    fn the_claim_source_never_opens_or_closes_another_sources_threads() {
        let mut inbox = Inbox::default();
        sync(&mut inbox, 1, &[scope("R-1")], AskEnd::Expired);
        inbox.ask_sync(Source::Pairing, 2, &[pairing("P-1")], &|_| AskEnd::Expired);
        assert!(inbox.ask_sync(Source::Claim, 3, &[scope("R-2"), pairing("P-2")], &|_| AskEnd::Expired).is_empty(), "other sources' puts");
        let before = inbox.to_json().unwrap();
        inbox.ask_sync(Source::Claim, 4, &[], &|_| AskEnd::Answered("drop".into()));
        assert_eq!(inbox.to_json().unwrap(), before, "an empty claim sync closes no access or pairing thread");

        let key = format!("s:{VERSION}");
        inbox.ask_sync(Source::Claim, 5, &[claim("s")], &|_| AskEnd::Expired);
        assert!(sync(&mut inbox, 6, &[claim("t")], AskEnd::Expired).is_empty(), "a claim put on the access sync");
        sync(&mut inbox, 7, &[], AskEnd::Expired);
        inbox.ask_sync(Source::Pairing, 8, &[], &|_| AskEnd::Expired);
        assert!(ask(&inbox, &key).unwrap().awaits_answer(), "the access and pairing syncs leave the claim thread alone");
        assert_eq!(feed_of(&ask(&inbox, "R-1").unwrap()), ["message", "expired"]);
        assert_eq!(feed_of(&ask(&inbox, "P-1").unwrap()), ["message", "expired"]);
    }
}
