//! A verb refused for something devsandbox can install here: the modal that
//! offers it, the install `tui::mod` leaves the full screen for, and the
//! same verb once more after it (docs/architecture/instances/missing-deps.md,
//! *In the dashboard*). Refused again, or with another modal up, it is only
//! a status line. `tui::mod` never sends another machine's refusal here.

use crate::commands::install::install_argv;
use crate::deps::Dep;
use crate::tui::prompt::PromptAction;

use super::view::{ConfirmModal, Confirmed};
use super::{App, Modal};

fn subject(action: &PromptAction) -> String {
    match action {
        PromptAction::Run { sandbox, .. } => format!("sandbox `{sandbox}`"),
        PromptAction::Rebuild { instance, .. } | PromptAction::Start { instance } => format!("`{instance}`"),
        _ => "this".into(),
    }
}

impl App {
    fn sandbox_note(&self, action: &PromptAction) -> String {
        let (PromptAction::Rebuild { instance, .. } | PromptAction::Start { instance }) = action else { return String::new() };
        let row = self.snapshot.as_ref().and_then(|s| s.instances.iter().find(|r| r.name == *instance));
        row.map(|r| format!(" (sandbox `{}`)", r.sandbox)).unwrap_or_default()
    }

    pub(super) fn deps_missing(&mut self, action: &PromptAction, status: String, deps: Vec<Dep>) {
        if self.answered_after_install(action) || !matches!(self.modal, Modal::None) {
            self.not_done(action, status);
            return;
        }
        if let PromptAction::Start { instance } = action {
            self.starting.remove(instance);
        }
        self.status = None;
        let question = format!("{}{} needs what this host doesn't have. Install it?", subject(action), self.sandbox_note(action));
        let mut body: Vec<String> = deps.iter().map(|dep| format!("  {dep}")).collect();
        if deps.iter().any(|dep| dep.needs_root()) {
            body.push("what sudo runs is shown first; it may ask for your password".into());
        }
        self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::InstallDeps { deps, action: action.clone(), status }));
    }

    pub(super) fn answered_after_install(&mut self, action: &PromptAction) -> bool {
        let before = self.retried_after_install.len();
        self.retried_after_install.retain(|a| a != action);
        self.retried_after_install.len() != before
    }

    pub(super) fn not_done(&mut self, action: &PromptAction, status: String) {
        self.status = Some(status);
        if let PromptAction::Start { instance } = action {
            self.start_answered(instance, true);
        }
    }

    pub fn take_pending_install(&mut self) -> Option<(Vec<Dep>, PromptAction)> {
        self.pending_install.take()
    }

    pub fn install_argv(&self, deps: &[Dep]) -> Result<Vec<String>, String> {
        let cli = self.exec_cli.as_ref().map_err(String::clone)?;
        Ok(install_argv(cli.exe()?, &cli.root, deps, true))
    }

    pub fn install_ended(&mut self, action: PromptAction, installed: bool) {
        if !installed {
            let status = format!("{}: not started, as the install didn't succeed", subject(&action));
            self.not_done(&action, status);
            return;
        }
        if let PromptAction::Start { instance } = &action {
            self.starting.insert(instance.clone());
        }
        self.retried_after_install.push(action.clone());
        self.cleared_action = Some(action);
    }
}

#[cfg(test)]
mod tests {
    use crate::deps::Dep;
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    fn start() -> PromptAction {
        PromptAction::Start { instance: "inst0".into() }
    }

    fn run() -> PromptAction {
        PromptAction::Run { sandbox: "s".into(), name: None, branch: None, base: None, place: false }
    }

    fn missing(deps: &[Dep]) -> VerbEnd {
        VerbEnd::MissingDeps { status: "start inst0 failed: no bwrap".into(), deps: deps.to_vec() }
    }

    fn app() -> App {
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, crate::tui::data::ContainerStatus::Exited("Exited (0)".into())));
        app.take_pending_identity();
        app
    }

    fn modal(app: &App) -> Option<(String, String)> {
        match &app.modal {
            Modal::Confirm(m) => Some((m.question.clone(), m.body.join("\n"))),
            _ => None,
        }
    }

    #[test]
    fn the_modal_names_the_sandbox_what_is_missing_and_sudo_only_where_it_is_used() {
        let mut app = app();
        app.verb_answered(&start(), missing(&[Dep::Bubblewrap]));
        let (question, body) = modal(&app).unwrap();
        assert!(question.starts_with("`inst0` (sandbox `"), "{question}");
        assert!(body.contains("bubblewrap (with sudo)") && body.contains("password"), "{body}");
        app.modal = Modal::None;
        app.verb_answered(&run(), missing(&[Dep::GvisorPodman]));
        let (question, body) = modal(&app).unwrap();
        assert!(question.starts_with("sandbox `s` needs") && body == "  gVisor for podman", "{question} {body}");
    }

    #[test]
    fn a_yes_installs_then_runs_the_same_verb_once_more_and_never_asks_again() {
        for action in [start(), run()] {
            let mut app = app();
            app.verb_answered(&action, missing(&[Dep::Bubblewrap]));
            assert_eq!(app.take_pending_install(), None, "nothing before the yes");
            app.on_key(key(KeyCode::Char('y')));
            assert_eq!(app.take_pending_install(), Some((vec![Dep::Bubblewrap], action.clone())));
            assert_eq!(app.take_pending_action(), None, "nothing before the install ended");
            app.install_ended(action.clone(), true);
            assert_eq!(app.take_pending_action(), Some(action.clone()));
            assert_eq!(app.starting.contains("inst0"), action == start());

            app.verb_answered(&action, missing(&[Dep::Bubblewrap]));
            assert_eq!(modal(&app), None);
            assert_eq!(app.status.as_deref(), Some("start inst0 failed: no bwrap"));
            assert!(app.starting.is_empty());

            app.verb_answered(&action, missing(&[Dep::Bubblewrap]));
            assert!(modal(&app).is_some(), "asked for anew by the user: offered anew");
        }
    }

    #[test]
    fn a_verb_that_went_on_after_the_install_is_offered_one_again_later() {
        let mut app = app();
        app.install_ended(run(), true);
        app.verb_answered(&run(), VerbEnd::Done { status: "run s: started".into(), failed: false });
        app.verb_answered(&run(), missing(&[Dep::Bubblewrap]));
        assert!(modal(&app).is_some());
    }

    #[test]
    fn a_no_or_a_failed_install_starts_nothing_and_says_so() {
        let mut app = app();
        app.starting.insert("inst0".into());
        app.verb_answered(&start(), missing(&[Dep::Bubblewrap]));
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!((app.take_pending_install(), app.take_pending_action()), (None, None));
        assert_eq!(app.status.as_deref(), Some("start inst0 failed: no bwrap"));
        assert!(app.starting.is_empty());

        app.install_ended(start(), false);
        assert_eq!(app.take_pending_action(), None);
        assert_eq!(app.status.as_deref(), Some("`inst0`: not started, as the install didn't succeed"));
    }

    #[test]
    fn an_answer_never_replaces_a_modal_being_read() {
        let mut app = app();
        app.confirm_cancel_build("inst0".into());
        let before = modal(&app);
        app.verb_answered(&start(), missing(&[Dep::Bubblewrap]));
        assert_eq!(modal(&app), before);
        assert_eq!(app.status.as_deref(), Some("start inst0 failed: no bwrap"));
    }

    #[test]
    fn the_install_is_this_binarys_own_for_exactly_those_deps() {
        let mut app = app();
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/devsandbox".into()), root: "/cfg".into() });
        let argv = app.install_argv(&[Dep::GvisorDocker, Dep::BubblewrapProfile]).unwrap();
        assert_eq!(argv, ["/bin/devsandbox", "-C", "/cfg", "install", "deps", "--only=gvisor-docker,bubblewrap-profile", "--yes"]);
    }
}
