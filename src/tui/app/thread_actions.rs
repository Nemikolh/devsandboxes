//! Actions on an Inbox thread (docs/architecture/dashboard/inbox-tab.md,
//! *Thread actions*): the `1`-`9` buttons and the fixed `o`/`t`/`l`/`p`
//! keys. A host verb reuses the dashboard's plumbing for a selected
//! instance, aimed at the thread's target; a button's dispatcher half is an
//! [`Op::Act`] for the store, which enqueues the owner's event.
//!
//! The target is the one thing a thread body can't choose freely: its
//! `child` (one of the owner's dispatcher children), else the owner itself,
//! so nothing a container writes can aim a host action at another instance.
//! `vscode`, `terminal` and `forward` on a stopped target start it first
//! and run once a snapshot shows it up ([`Deferred`]): a detached start
//! answers right after spawning, so its answer can't say.
//!
//! A guard thread's two buttons come from its kind (`inbox::GuardAnswer`),
//! never from a list a container wrote, and answer on the host
//! ([`App::take_pending_guard`], [`App::guard_answered`]): the answer is
//! the host user's, so a removed owner doesn't stop it.

use crate::commands::vscode::Goto;
use crate::inbox::thread::HostVerb;
use crate::inbox::{GuardAnswer, Kind, Op, State, Thread};
use crate::snapshot::{ContainerStatus, PhaseRow};
use crate::tui::prompt::PromptAction;

use super::{App, PortRequest};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardRefusal {
    pub why: String,
    pub set_aside: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Deferred {
    Code { goto: Option<Goto>, note: Option<String> },
    Terminal,
    Forward(PortRequest),
    PortPrompt,
}

pub(super) fn starts_target(host: &HostVerb) -> bool {
    matches!(host, HostVerb::Vscode(_) | HostVerb::Terminal(_) | HostVerb::Forward(_))
}

impl App {
    pub fn thread_target_stopped(&self, t: &Thread) -> bool {
        self.thread_target(t).is_ok_and(|name| {
            self.instance_row(&name).is_some_and(|r| {
                r.phase.is_none() && matches!(r.status, ContainerStatus::Exited(_) | ContainerStatus::Missing)
            })
        })
    }

    fn instance_row(&self, name: &str) -> Option<&crate::snapshot::InstanceRow> {
        self.snapshot.as_ref()?.instances.iter().find(|r| r.name == name)
    }

    fn when_up(&mut self, name: String, verb: Deferred) {
        self.after_start = None;
        if let Some(r) = self.instance_row(&name)
            && !matches!(r.status, ContainerStatus::Running(_))
        {
            match &r.phase {
                Some(PhaseRow::InFlight { step }) => {
                    self.status = Some(format!("`{name}` is still {}", crate::commands::doing(step)));
                    return;
                }
                Some(PhaseRow::Failed { step, .. }) => {
                    self.status = Some(format!("`{name}` failed at {step}: rebuild it first (`s` on its row)"));
                    return;
                }
                None => {}
            }
        }
        match self.instance_row(&name).map(|r| &r.status) {
            Some(ContainerStatus::Exited(_)) => {
                self.status = Some(format!("starting {name}…"));
                if self.starting.insert(name.clone()) {
                    self.pending_action = Some(PromptAction::Start { instance: name.clone() });
                }
                self.after_start = Some((name, verb));
            }
            Some(ContainerStatus::Missing) => {
                self.status = Some(format!("`{name}` has no container: rebuild it first (`s` on its row)"));
            }
            _ => self.run_deferred(&name, verb),
        }
    }

    fn run_deferred(&mut self, name: &str, verb: Deferred) {
        match verb {
            Deferred::Code { goto, note } => {
                self.code_note = note;
                self.pending_action = Some(PromptAction::Code { instance: name.to_string(), goto, allow_credential_leak: false });
            }
            Deferred::Terminal => self.open_instance_terminal(name),
            Deferred::Forward(req) => self.request_port(req),
            Deferred::PortPrompt => self.open_port_prompt_for(name),
        }
    }

    pub(super) fn start_answered(&mut self, instance: &str, failed: bool) {
        self.starting.remove(instance);
        if failed && self.after_start.as_ref().is_some_and(|(name, _)| name == instance) {
            self.after_start = None;
        }
    }

    pub(super) fn run_after_start(&mut self) {
        let Some((name, _)) = &self.after_start else {
            return;
        };
        let up = self
            .instance_row(name)
            .is_some_and(|r| r.phase.is_none() && matches!(r.status, ContainerStatus::Running(_)));
        if up && let Some((name, verb)) = self.after_start.take() {
            self.run_deferred(&name, verb);
        }
    }

    pub(super) fn thread_target(&self, t: &Thread) -> Result<String, String> {
        if t.archived {
            return Err(format!("archived: `{}` was removed", t.owner_name));
        }
        if let Some(key) = &t.child {
            return self
                .thread_children
                .get(&t.owner)
                .and_then(|keys| keys.get(key))
                .cloned()
                .ok_or_else(|| format!("child `{key}` not found (removed, renamed or ambiguous)"));
        }
        self.snapshot
            .as_ref()
            .and_then(|s| s.instances.iter().find(|r| !r.instance_id.is_empty() && r.instance_id == t.owner))
            .map(|r| r.name.clone())
            .ok_or_else(|| format!("`{}` not found", t.owner_name))
    }

    pub(super) fn run_thread_action(&mut self, t: &Thread, n: usize) {
        if t.kind == Kind::Guard {
            self.answer_guard(t, n);
            return;
        }
        if t.kind == Kind::Ask {
            self.status = Some(super::inbox::ANSWER_ASK.into());
            return;
        }
        let Some(action) = t.actions.get(n) else {
            self.status = Some(format!("no action {}", n + 1));
            return;
        };
        if t.archived {
            self.status = Some(format!("archived: `{}` was removed", t.owner_name));
            return;
        }
        let queued = action.enqueues_event().then(|| {
            let what = if action.done { "done" } else { "event" };
            format!("{what} queued for {}", t.owner_name)
        });
        let act = Op::Act { thread: t.id, action: action.id.clone() };
        let Some(host) = &action.host else {
            let child = self.send_act(t, act, action.done);
            let parts: Vec<String> =
                [Some(format!("[{}] {}", n + 1, action.label)), child, queued].into_iter().flatten().collect();
            self.status = Some(parts.join(" · "));
            return;
        };
        let later = queued.as_deref();
        let target = match host {
            HostVerb::Open(_) if !t.archived => String::new(),
            _ => match self.thread_target(t) {
                Ok(name) => name,
                Err(why) => {
                    self.status = Some(why);
                    return;
                }
            },
        };
        match host {
            HostVerb::Vscode(v) => {
                let (goto, dropped) = match v.path.as_deref().map(|p| Goto::new(p, v.line, v.col)) {
                    Some(Ok(goto)) => (Some(goto), None),
                    Some(Err(why)) => (None, Some(format!("--goto dropped ({why})"))),
                    None => (None, None),
                };
                let child = later.is_some().then(|| self.send_act(t, act, action.done)).flatten();
                let note: Vec<&str> =
                    dropped.as_deref().into_iter().chain(child.as_deref()).chain(later).collect();
                let note = (!note.is_empty()).then(|| note.join(" · "));
                self.when_up(target, Deferred::Code { goto, note });
                return;
            }
            HostVerb::Terminal(_) => self.when_up(target, Deferred::Terminal),
            HostVerb::Logs(_) => self.logs_on(&target),
            HostVerb::Forward(f) => {
                match super::command_line::port_request(self.snapshot.as_ref(), &target, None, None, f.port.to_string()) {
                    Ok(req) => self.when_up(target, Deferred::Forward(req)),
                    Err(why) => self.status = Some(why),
                }
            }
            HostVerb::Open(o) => self.request_open_link(o.url.clone()),
            HostVerb::Rm(_) => {
                self.pending_action = Some(PromptAction::Rm { instance: target, force: false, delete_branch: None })
            }
        }
        if let Some(later) = later {
            let child = self.send_act(t, act, action.done);
            let parts: Vec<String> =
                [self.status.take(), child, Some(later.to_string())].into_iter().flatten().collect();
            self.status = Some(parts.join(" · "));
        }
    }

    fn answer_guard(&mut self, t: &Thread, n: usize) {
        let (Some(answer), Some(id), true) = (GuardAnswer::ALL.get(n).copied(), t.key.clone(), t.is_guard_item()) else {
            self.status = Some(format!("no action {}", n + 1));
            return;
        };
        if t.state == Some(State::Done) {
            self.status = Some(format!("{id} is answered already; `devsandbox guard ls` shows how"));
            return;
        }
        if self.guard_running.contains(&id) {
            self.status = Some(format!("still answering {id}…"));
            return;
        }
        self.guard_running.insert(id.clone());
        self.status = Some(match answer {
            GuardAnswer::Keep => format!("keeping {id}…"),
            GuardAnswer::Dismiss => format!("leaving {id} set aside…"),
        });
        self.pending_guard = Some((id, answer));
    }

    pub fn take_pending_guard(&mut self) -> Option<(String, GuardAnswer)> {
        self.pending_guard.take()
    }

    pub fn guard_answered(&mut self, id: &str, outcome: Result<String, GuardRefusal>) {
        self.guard_running.remove(id);
        self.status = Some(match outcome {
            Ok(line) => line,
            Err(GuardRefusal { why, set_aside: true }) => format!("{why}; {id} stays set aside"),
            Err(GuardRefusal { why, set_aside: false }) => why,
        });
    }

    fn send_act(&mut self, t: &Thread, act: Op, done: bool) -> Option<String> {
        self.request_inbox(act);
        if done { self.mark_thread_child(t, true) } else { None }
    }

    pub(super) fn mark_thread_child(&mut self, t: &Thread, done: bool) -> Option<String> {
        let key = t.child.as_ref()?;
        let what = if done { "done" } else { "not done" };
        match self.thread_children.get(&t.owner).and_then(|keys| keys.get(key)).cloned() {
            Some(name) => {
                let note = format!("child {name} {what}");
                self.request_child_done(name, done);
                Some(note)
            }
            None => Some(format!("child `{key}` not found: not marked {what}")),
        }
    }

    pub(super) fn thread_code(&mut self, t: &Thread) {
        match self.thread_target(t) {
            Ok(name) => self.when_up(name, Deferred::Code { goto: None, note: None }),
            Err(why) => self.status = Some(why),
        }
    }

    pub(super) fn thread_terminal(&mut self, t: &Thread) {
        match self.thread_target(t) {
            Ok(name) => self.when_up(name, Deferred::Terminal),
            Err(why) => self.status = Some(why),
        }
    }

    pub(super) fn thread_logs(&mut self, t: &Thread) {
        match self.thread_target(t) {
            Ok(name) => self.logs_on(&name),
            Err(why) => self.status = Some(why),
        }
    }

    pub(super) fn thread_port_prompt(&mut self, t: &Thread) {
        match self.thread_target(t) {
            Ok(name) => self.when_up(name, Deferred::PortPrompt),
            Err(why) => self.status = Some(why),
        }
    }

    fn logs_on(&mut self, name: &str) {
        let container = self
            .snapshot
            .as_ref()
            .and_then(|s| s.instances.iter().find(|r| r.name == name))
            .map(|r| r.container.clone());
        match container {
            Some(container) => self.open_logs_for(&container),
            None => self.status = Some(format!("logs: `{name}` not in the snapshot")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;

    use super::super::test_support::*;
    use super::super::{Focus, InboxFocus, Modal, Tab, VerbEnd};
    use super::*;
    use crate::inbox::thread::{Forward, NoArgs, Open, Vscode};
    use crate::inbox::{Action, Inbox, State, ThreadPut};

    fn app_with_instances() -> App {
        let mut app = new_app();
        let mut snap = snapshot_with_status(2, running());
        snap.instances[0].instance_id = "d-id".into();
        snap.instances[1].instance_id = "c-id".into();
        app.set_snapshot(snap);
        app
    }

    fn act(label: &str, host: Option<HostVerb>) -> Action {
        Action { id: label.to_lowercase(), label: label.into(), host, ..Action::default() }
    }

    fn open_thread(app: &mut App, child: Option<&str>, actions: Vec<Action>) {
        let mut inbox = Inbox::default();
        let put = ThreadPut {
            key: "k".into(),
            title: "asks".into(),
            state: State::NeedsYou,
            child: child.map(str::to_string),
            actions,
            ..ThreadPut::default()
        };
        inbox.put("d-id", "inst0", 10, put);
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        app.take_pending_inbox();
    }

    fn children(app: &mut App, owner: &str, key: &str, name: &str) {
        app.thread_children.entry(owner.into()).or_default().insert(key.into(), name.into());
    }

    fn target(app: &App) -> Result<String, String> {
        app.thread_target(app.selected_inbox_thread().unwrap())
    }

    #[test]
    fn target_is_the_child_else_the_owner() {
        let mut app = app_with_instances();
        open_thread(&mut app, None, Vec::new());
        assert_eq!(target(&app), Ok("inst0".into()), "no child: the owner, by id");

        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), Vec::new());
        assert_eq!(target(&app), Ok("inst1".into()));
    }

    #[test]
    fn missing_or_foreign_child_is_refused_without_owner_fallback() {
        let mut app = app_with_instances();
        open_thread(&mut app, Some("pr-1"), Vec::new());
        let why = target(&app).unwrap_err();
        assert!(why.contains("child `pr-1` not found"), "{why}");

        children(&mut app, "other-id", "pr-1", "inst1");
        assert!(target(&app).is_err());

        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(app.pending_action, None);
        assert!(app.status.as_deref().unwrap().contains("not found"));
    }

    #[test]
    fn archived_and_unknown_owner_are_refused() {
        let mut app = app_with_instances();
        let mut inbox = Inbox::default();
        let put = ThreadPut {
            key: "k".into(),
            title: "asks".into(),
            state: State::NeedsYou,
            actions: vec![act("Open", Some(HostVerb::Open(Open { url: "https://x/1".into() })))],
            ..ThreadPut::default()
        };
        inbox.put("d-id", "inst0", 10, put);
        inbox.archive_owner("d-id");
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.inbox.view = super::super::View::All;
        app.on_key(key(KeyCode::Enter));
        assert!(target(&app).unwrap_err().starts_with("archived"));
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_open(), None, "even `open` is refused on an archived thread");
        assert!(app.status.as_deref().unwrap().starts_with("archived"));

        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, running()));
        open_thread(&mut app, None, Vec::new());
        assert_eq!(target(&app), Err("`inst0` not found".into()));
    }

    #[test]
    fn vscode_and_rm_queue_prompt_actions_on_the_target() {
        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        let vscode = HostVerb::Vscode(Vscode { path: Some("src/a.rs".into()), line: Some(3), col: Some(5) });
        let col_only = HostVerb::Vscode(Vscode { path: Some("a.rs".into()), line: None, col: Some(2) });
        open_thread(&mut app, Some("pr-1"), vec![
            act("Code", Some(vscode)),
            act("Remove", Some(HostVerb::Rm(NoArgs {}))),
            act("Plain", Some(HostVerb::Vscode(Vscode::default()))),
            act("Col", Some(col_only)),
        ]);
        app.on_key(key(KeyCode::Char('1')));
        let goto = Goto { path: "src/a.rs".into(), line: Some(3), col: Some(5) };
        assert_eq!(
            app.pending_action.take(),
            Some(PromptAction::Code { instance: "inst1".into(), goto: Some(goto), allow_credential_leak: false })
        );
        assert_eq!(app.code_note, None);

        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.pending_action.take(), Some(PromptAction::Code { instance: "inst1".into(), goto: None, allow_credential_leak: false }));
        assert_eq!(app.code_note.take().as_deref(), Some("--goto dropped (goto column needs a line)"));

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.pending_action.take(), Some(PromptAction::Rm { instance: "inst1".into(), force: false, delete_branch: None }));

        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.pending_action.take(), Some(PromptAction::Code { instance: "inst1".into(), goto: None, allow_credential_leak: false }));
        assert_eq!(app.code_note, None);

        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(app.pending_action.take(), Some(PromptAction::Code { instance: "inst1".into(), goto: None, allow_credential_leak: false }));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
    }

    #[test]
    fn forward_and_open_queue_their_requests() {
        let mut app = app_with_instances();
        open_thread(&mut app, None, vec![
            act("Forward", Some(HostVerb::Forward(Forward { port: 3000 }))),
            act("PR", Some(HostVerb::Open(Open { url: "https://x/pr/1".into() }))),
        ]);
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_open().as_deref(), Some("https://x/pr/1"));

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(
            app.take_pending_port(),
            Some(PortRequest { instance: "inst0".into(), spec: "3000".into(), ..Default::default() })
        );
        assert_eq!(app.tab, Tab::Ports);
        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
    }

    #[test]
    fn terminal_targets_the_child_and_keeps_the_pane() {
        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), vec![act("Shell", Some(HostVerb::Terminal(NoArgs {})))]);
        app.terms.open(term_sess("inst0", "devsandbox-inst0"));
        app.terms.open(term_sess("inst1", "devsandbox-inst1"));
        app.terms.set_active(0);

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.focus, Focus::Terminal);
        assert_eq!(app.terms.active(), 1);

        app.on_key(crossterm::event::KeyEvent::new(KeyCode::Char(']'), crossterm::event::KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Dashboard);
        assert_eq!(app.inbox.focus, InboxFocus::Thread);

        app.terms.set_active(0);
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.terms.active(), 1);
        app.focus = Focus::Dashboard;
        let mut snap = app.snapshot.clone().unwrap();
        snap.instances[1].status = crate::tui::data::ContainerStatus::Missing;
        app.set_snapshot(snap);
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.status.as_deref(), Some("`inst1` has no container: rebuild it first (`s` on its row)"));
        assert_eq!((take_start(&mut app), app.after_start.clone()), (None, None));
    }

    fn take_start(app: &mut App) -> Option<String> {
        match app.pending_action.take() {
            Some(PromptAction::Start { instance }) => Some(instance),
            other => {
                app.pending_action = other;
                None
            }
        }
    }

    fn answer_start(app: &mut App, name: &str, failed: bool) {
        let status =
            if failed { format!("start {name} failed: boom") } else { format!("start {name}: started (b opens its build log)") };
        app.verb_answered(&PromptAction::Start { instance: name.into() }, VerbEnd::Done { status, failed });
    }

    fn snapshot_up(app: &mut App, i: usize, phase: Option<PhaseRow>) {
        let mut snap = app.snapshot.clone().unwrap();
        snap.instances[i].status = running();
        snap.instances[i].phase = phase;
        app.set_snapshot(snap);
    }

    fn stopped_child(actions: Vec<Action>) -> App {
        let mut app = app_with_instances();
        let mut snap = app.snapshot.clone().unwrap();
        snap.instances[1].status = ContainerStatus::Exited("Exited (0)".into());
        app.set_snapshot(snap);
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), actions);
        app
    }

    #[test]
    fn host_verbs_on_a_stopped_child_start_it_then_run() {
        let vscode = HostVerb::Vscode(Vscode { path: Some("a.rs".into()), line: Some(2), col: None });
        let mut app = stopped_child(vec![
            act("Code", Some(vscode)),
            act("Forward", Some(HostVerb::Forward(Forward { port: 3000 }))),
        ]);

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.as_deref(), Some("starting inst1…"));
        assert_eq!(take_start(&mut app).as_deref(), Some("inst1"));
        assert!(app.starting.contains("inst1"));
        assert_eq!(app.pending_action, None);

        answer_start(&mut app, "inst1", false);
        assert!(!app.starting.contains("inst1"));
        assert_eq!(app.pending_action, None);
        assert!(app.after_start.is_some());
        app.set_snapshot(app.snapshot.clone().unwrap());
        snapshot_up(&mut app, 1, Some(in_flight("postStartCommand")));
        assert_eq!(app.pending_action, None);
        assert!(app.after_start.is_some());

        snapshot_up(&mut app, 1, None);
        let goto = Goto { path: "a.rs".into(), line: Some(2), col: None };
        assert_eq!(app.pending_action.take(), Some(PromptAction::Code { instance: "inst1".into(), goto: Some(goto), allow_credential_leak: false }));
        assert_eq!(app.after_start, None, "run once");
        snapshot_up(&mut app, 1, None);
        assert_eq!(app.pending_action, None);

        let mut snap = app.snapshot.clone().unwrap();
        snap.instances[1].status = ContainerStatus::Exited("Exited (0)".into());
        app.set_snapshot(snap);
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(take_start(&mut app).as_deref(), Some("inst1"));
        answer_start(&mut app, "inst1", true);
        assert_eq!(app.status.as_deref(), Some("start inst1 failed: boom"));
        assert_eq!(app.after_start, None);
        assert!(app.starting.is_empty());
        snapshot_up(&mut app, 1, None);
        assert_eq!(app.take_pending_port(), None);
    }

    #[test]
    fn another_instances_start_leaves_the_action_waiting() {
        let mut app = stopped_child(Vec::new());
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(take_start(&mut app).as_deref(), Some("inst1"));
        answer_start(&mut app, "inst0", true);
        snapshot_up(&mut app, 0, None);
        assert_eq!(app.pending_action, None);
        assert!(app.starting.contains("inst1"));
        assert!(app.after_start.is_some());
    }

    #[test]
    fn a_second_action_replaces_the_pending_one_without_a_second_start() {
        let mut app = stopped_child(vec![act("Forward", Some(HostVerb::Forward(Forward { port: 3000 })))]);
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(take_start(&mut app).as_deref(), Some("inst1"));
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(take_start(&mut app), None, "one start");
        answer_start(&mut app, "inst1", false);
        snapshot_up(&mut app, 1, None);
        assert_eq!(app.pending_action, None, "the `o` was replaced");
        assert_eq!(
            app.take_pending_port(),
            Some(PortRequest { instance: "inst1".into(), spec: "3000".into(), ..Default::default() })
        );
    }

    #[test]
    fn target_keys_on_a_stopped_child_wait_for_the_start() {
        let mut app = stopped_child(Vec::new());
        app.terms.open(term_sess("inst1", "devsandbox-inst1"));
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(app.status.as_deref(), Some("starting inst1…"));
        assert_eq!(app.focus, Focus::Dashboard);
        answer_start(&mut app, "inst1", false);
        assert_eq!(app.focus, Focus::Dashboard);
        snapshot_up(&mut app, 1, None);
        assert_eq!(app.focus, Focus::Terminal);

        let mut app = stopped_child(Vec::new());
        app.on_key(key(KeyCode::Char('p')));
        assert!(app.prompt.is_none());
        snapshot_up(&mut app, 1, None);
        assert_eq!(prompt(&app).input(), "port inst1 ");
    }

    #[test]
    fn logs_open_rm_on_a_stopped_child_start_nothing() {
        let mut app = stopped_child(vec![
            act("Logs", Some(HostVerb::Logs(NoArgs {}))),
            act("Remove", Some(HostVerb::Rm(NoArgs {}))),
            act("PR", Some(HostVerb::Open(Open { url: "https://x/1".into() }))),
        ]);
        app.on_key(key(KeyCode::Char('1')));
        assert!(matches!(app.modal, Modal::Logs(_)), "logs of a stopped container say why it stopped");
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('l')));
        assert!(matches!(app.modal, Modal::Logs(_)));
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.pending_action.take(), Some(PromptAction::Rm { instance: "inst1".into(), force: false, delete_branch: None }));
        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.take_pending_open().as_deref(), Some("https://x/1"));
        assert_eq!((take_start(&mut app), app.after_start.clone()), (None, None));
        assert!(app.starting.is_empty());
    }

    #[test]
    fn a_stopped_owner_is_started_too() {
        let mut app = app_with_instances();
        let mut snap = app.snapshot.clone().unwrap();
        snap.instances[0].status = ContainerStatus::Exited("Exited (0)".into());
        app.set_snapshot(snap);
        open_thread(&mut app, None, Vec::new());
        app.on_key(key(KeyCode::Char('o')));
        assert_eq!(take_start(&mut app).as_deref(), Some("inst0"));
        answer_start(&mut app, "inst0", false);
        snapshot_up(&mut app, 0, None);
        assert_eq!(app.pending_action.take(), Some(PromptAction::Code { instance: "inst0".into(), goto: None, allow_credential_leak: false }));
    }

    #[test]
    fn logs_open_on_the_target() {
        let mut app = app_with_instances();
        open_thread(&mut app, None, vec![act("Logs", Some(HostVerb::Logs(NoArgs {})))]);
        app.on_key(key(KeyCode::Char('1')));
        match &app.modal {
            Modal::Logs(v) => assert!(v.title.contains("devsandbox-inst0"), "{}", v.title),
            _ => panic!("logs modal not open"),
        }
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);

        app.on_key(key(KeyCode::Char('l')));
        assert!(matches!(app.modal, Modal::Logs(_)));
    }

    #[test]
    fn p_prefills_the_port_prompt_for_the_target() {
        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), Vec::new());
        app.on_key(key(KeyCode::Char('p')));
        assert_eq!(prompt(&app).input(), "port inst1 ");
    }

    #[test]
    fn dispatcher_parts_and_out_of_range_keys() {
        let mut app = app_with_instances();
        let open = HostVerb::Open(Open { url: "https://x/1".into() });
        open_thread(&mut app, None, vec![
            act("Post", None),
            Action { notify: true, ..act("Look", Some(open.clone())) },
            Action { done: true, ..act("Code", Some(HostVerb::Vscode(Vscode::default()))) },
        ]);

        let id = app.selected_inbox_thread().unwrap().id;
        let acted = |action: &str| vec![Op::Act { thread: id, action: action.into() }];

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_inbox(), acted("post"));
        assert_eq!(app.status.as_deref(), Some("[1] Post · event queued for inst0"));
        assert_eq!((app.take_pending_open(), app.pending_action.take()), (None, None));
        assert!(app.selected_inbox_thread().unwrap().events.is_empty(), "not applied to the local copy");

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_open().as_deref(), Some("https://x/1"));
        assert_eq!(app.take_pending_inbox(), acted("look"));
        assert!(app.status.as_deref().unwrap().ends_with("event queued for inst0"), "{:?}", app.status);
        app.on_key(key(KeyCode::Char('3')));
        assert!(app.pending_action.take().is_some());
        assert_eq!(app.take_pending_inbox(), acted("code"));
        assert_eq!(app.code_note.take().as_deref(), Some("done queued for inst0"));

        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.status.as_deref(), Some("no action 4"));
        assert_eq!(app.tab, Tab::Inbox, "`4` stays shadowed");
        assert_eq!((app.take_pending_open(), app.pending_action.take(), app.take_pending_port()), (None, None, None));
        assert!(app.terms.is_empty() && matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_inbox(), []);
    }

    fn child_done(name: &str, done: bool) -> Vec<super::super::PendingDone> {
        vec![super::super::PendingDone { instance: name.into(), done, report: false }]
    }

    #[test]
    fn done_and_reopen_carry_to_the_child() {
        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), Vec::new());
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_done(), child_done("inst1", true));
        assert_eq!(app.status.as_deref(), Some("marked done · child inst1 done · event queued for inst0"));

        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        let mut inbox = Inbox::default();
        let put = ThreadPut { key: "k".into(), title: "asks".into(), state: State::Done, child: Some("pr-1".into()), ..ThreadPut::default() };
        inbox.put("d-id", "inst0", 10, put);
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.inbox.view = super::super::View::All;
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        app.on_key(key(KeyCode::Char('u')));
        assert_eq!(app.take_pending_done(), child_done("inst1", false));
        assert!(app.status.as_deref().unwrap().starts_with("reopened · child inst1 not done"), "{:?}", app.status);
    }

    #[test]
    fn done_without_a_resolvable_child_is_thread_only() {
        let mut app = app_with_instances();
        open_thread(&mut app, None, Vec::new());
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_done(), []);
        assert_eq!(app.status.as_deref(), Some("marked done · event queued for inst0"));
        let mut app = app_with_instances();
        open_thread(&mut app, Some("pr-1"), Vec::new());
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_done(), []);
        assert!(!app.take_pending_inbox().is_empty());
        assert!(app.status.as_deref().unwrap().contains("child `pr-1` not found: not marked done"), "{:?}", app.status);
    }

    #[test]
    fn a_done_action_marks_the_child_done() {
        let mut app = app_with_instances();
        children(&mut app, "d-id", "pr-1", "inst1");
        open_thread(&mut app, Some("pr-1"), vec![
            Action { done: true, ..act("Merged", None) },
            Action { done: true, ..act("Code", Some(HostVerb::Vscode(Vscode::default()))) },
            Action { done: true, ..act("Logs", Some(HostVerb::Logs(NoArgs {}))) },
            act("Post", None),
        ]);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_done(), child_done("inst1", true));
        assert_eq!(app.status.as_deref(), Some("[1] Merged · child inst1 done · done queued for inst0"));

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_done(), child_done("inst1", true));
        assert_eq!(app.code_note.take().as_deref(), Some("child inst1 done · done queued for inst0"));

        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.take_pending_done(), child_done("inst1", true));
        app.on_key(key(KeyCode::Esc));

        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.take_pending_done(), []);
    }

    fn open_guard(app: &mut App, answered: bool) {
        let mut inbox = Inbox::default();
        let ask = crate::inbox::GuardAsk { key: "G-1".into(), title: "A sandbox changed x".into(), body: "b".into() };
        inbox.guard_put("d-id", "inst0", 10, ask);
        if answered {
            inbox.guard_done("G-1", 11, GuardAnswer::Dismiss);
        }
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.inbox.view = super::super::View::All;
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        app.take_pending_inbox();
    }

    fn buttons(app: &App) -> Vec<String> {
        let header = super::super::inbox::pane_header(app.selected_inbox_thread().unwrap(), None, false, 0);
        header
            .into_iter()
            .filter_map(|row| match row {
                super::super::inbox::HeaderRow::Buttons(b) => Some(b),
                _ => None,
            })
            .flatten()
            .map(|b| b.into_iter().map(|(_, s)| s).collect())
            .collect()
    }

    #[test]
    fn a_guard_threads_buttons_answer_it_on_the_host_and_show_a_refusal() {
        let mut app = app_with_instances();
        open_guard(&mut app, false);
        assert_eq!(buttons(&app), ["[1] Keep it: I made this change ⌂", "[2] Leave it set aside ⌂"], "no target keys either");
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_guard(), None, "neither enter nor `d` answers it");

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_guard(), Some(("G-1".into(), GuardAnswer::Keep)));
        assert_eq!(app.status.as_deref(), Some("keeping G-1…"));
        assert_eq!(app.take_pending_inbox(), [], "no owner event");
        app.on_key(key(KeyCode::Char('1')));
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_guard(), None, "a second press while G-1 runs is ignored");
        assert_eq!(app.status.as_deref(), Some("still answering G-1…"));
        let refusal = |why: &str, set_aside| Err(GuardRefusal { why: why.into(), set_aside });
        app.guard_answered("G-1", refusal("not putting x back: it changed since", true));
        assert_eq!(app.status.as_deref(), Some("not putting x back: it changed since; G-1 stays set aside"));

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_guard(), Some(("G-1".into(), GuardAnswer::Dismiss)));
        app.guard_answered("G-1", refusal("G-1 is kept already: you said you made this change", false));
        assert_eq!(app.status.as_deref(), Some("G-1 is kept already: you said you made this change"), "no claim it stays set aside");

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_guard(), Some(("G-1".into(), GuardAnswer::Dismiss)));
        app.guard_answered("G-1", Ok("left `x` as devsandbox put it back (G-1)".into()));
        assert_eq!(app.status.as_deref(), Some("left `x` as devsandbox put it back (G-1)"));

        app.on_key(key(KeyCode::Char('3')));
        assert_eq!((app.take_pending_guard(), app.status.as_deref()), (None, Some("no action 3")));
    }

    #[test]
    fn a_gone_owner_doesnt_stop_the_answer_but_an_answered_item_isnt_asked_again() {
        let mut app = new_app();
        open_guard(&mut app, false);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_guard(), Some(("G-1".into(), GuardAnswer::Keep)));

        let mut app = app_with_instances();
        open_guard(&mut app, true);
        assert!(buttons(&app).is_empty());
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.take_pending_guard(), None);
        assert!(app.status.as_deref().unwrap().contains("answered already"), "{:?}", app.status);
    }

    #[test]
    fn the_overflow_thread_has_no_answers() {
        let mut app = app_with_instances();
        let mut inbox = Inbox::default();
        let pending: Vec<String> = (0..11).map(|n| format!("G-{n:02}")).collect();
        let ask = |key: &str| Some(crate::inbox::GuardAsk { key: key.into(), title: key.into(), body: "b".into() });
        inbox.guard_sync("d-id", "inst0", 10, &pending, &ask);
        let at = inbox.threads.iter().position(|t| t.key.as_deref() == Some(crate::inbox::guard::OVERFLOW)).unwrap();
        inbox.threads[at].updated_at = 99;
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some(crate::inbox::guard::OVERFLOW));
        assert!(buttons(&app).is_empty());
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!((app.take_pending_guard(), app.status.as_deref()), (None, Some("no action 1")));
    }

    #[test]
    fn an_ask_thread_shows_no_answers_yet_and_points_at_access() {
        use crate::inbox::{ask::Source, AccessAnswers, AskEnd, AskPut, HostAsk};
        let mut app = app_with_instances();
        let mut inbox = Inbox::default();
        let put = AskPut {
            key: "R-1".into(),
            owner: "d-id".into(),
            owner_name: "inst0".into(),
            title: "`inst0` (sandbox s) asks for credential `gh` (github)".into(),
            message: vec![],
            ask: HostAsk::Access { answers: AccessAnswers::Scope },
        };
        inbox.ask_sync(Source::Access, 10, &[put], &|_| AskEnd::Expired);
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('4')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        app.take_pending_inbox();
        assert!(buttons(&app).is_empty(), "no answers on the pane this step, and no target keys");
        for code in [KeyCode::Enter, KeyCode::Char('1'), KeyCode::Char('d')] {
            app.status = None;
            app.on_key(key(code));
            assert_eq!(app.status.as_deref(), Some("answer it with :access"), "{code:?}");
        }
        assert_eq!(app.take_pending_inbox(), [], "no op on it");
        assert_eq!(app.take_pending_decide(), None);
    }

    #[test]
    fn host_only_and_refused_targets_queue_no_event() {
        let mut app = app_with_instances();
        open_thread(&mut app, Some("gone"), vec![
            act("Shell", Some(HostVerb::Terminal(NoArgs {}))),
            Action { notify: true, ..act("Logs", Some(HostVerb::Logs(NoArgs {}))) },
        ]);
        app.on_key(key(KeyCode::Char('1')));
        app.on_key(key(KeyCode::Char('2')));
        assert!(app.status.as_deref().unwrap().contains("child `gone` not found"), "{:?}", app.status);
        assert_eq!(app.take_pending_inbox(), []);
    }
}
