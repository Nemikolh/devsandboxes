//! `devsandbox rename`: only the state key moves. `instance_id`, and with it
//! the container name, `${instance}`-anchored mounts, worktree, shell history
//! and isolated services, stays what it was at creation, on this run and
//! every later `rebuild`. `name` must be the exact key (a rename changes
//! identity, so no fuzzy resolution or ambiguity prompt). [`rename_exact`] is
//! the silent core the daemon's `instances.rename` shares: it never touches
//! stdout, stderr or stdin, and a refusal is a typed [`Refused`] so the
//! daemon can answer `not-found` vs `invalid`.

use std::path::Path;

use anyhow::Result;

use crate::state::State;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Unknown(String),
    Invalid(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Unknown(m) | Refused::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Refused {}

pub fn rename(name: &str, new_name: &str) -> Result<()> {
    let new_name = rename_exact(name, new_name)?;
    println!("{}", renamed_line(name, &new_name));
    Ok(())
}

pub(crate) fn renamed_line(name: &str, new_name: &str) -> String {
    format!("renamed {name} -> {new_name}")
}

pub fn rename_exact(name: &str, new_name: &str) -> Result<String> {
    rename_exact_at(&State::path()?, name, new_name)
}

pub fn rename_exact_at(state: &Path, name: &str, new_name: &str) -> Result<String> {
    State::update_at(state, |state| {
        let Some(info) = state.instances.get(name) else {
            return Err(Refused::Unknown(format!("no instance named `{name}` (see `devsandbox ps -a`)")).into());
        };
        if let Some(why) = crate::commands::in_flight(name, info.progress.as_ref(), info.phase_view().as_ref()) {
            return Err(Refused::Invalid(why).into());
        }
        Ok(rename_in_state(state, name, new_name)?)
    })
}

fn rename_in_state(state: &mut State, key: &str, new_name: &str) -> Result<String, Refused> {
    let new_name = new_name.trim();
    let invalid = |m: String| Err(Refused::Invalid(m));
    if new_name.is_empty() {
        return invalid("new instance name is empty".into());
    }
    if new_name.chars().any(char::is_whitespace) {
        return invalid(format!("new instance name `{new_name}` must not contain spaces"));
    }
    if new_name.contains('/') {
        return invalid(format!("new instance name `{new_name}` must not contain `/`: `<machine>/<instance>` names another machine's"));
    }
    if new_name == key {
        return invalid(format!("instance is already named `{new_name}`"));
    }
    if state.instances.contains_key(new_name) {
        return invalid(format!("an instance named `{new_name}` already exists"));
    }
    let info = state.instances.remove(key).expect("key came from state");
    state.instances.insert(new_name.to_string(), info);
    Ok(new_name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Instance;

    fn insert(state: &mut State, name: &str) {
        state.instances.insert(
            name.into(),
            Instance {
                sandbox: "web".into(),
                instance_id: name.into(),
                project: "abc12345".into(),
                container: format!("devsandbox-{name}"),
                folder: "/home/u/web".into(),
                base_folder: "/home/u/web".into(),
                checkout: None,
                worktree: None,
                branch: None,
                branch_created: true,
                folders: Vec::new(),
                shell_history: None,
                workspace: "/workspaces/web".into(),
                workspace_file: None,
                remote_env: Default::default(),
                remote_user: None,
                home: None,
                browser_sandbox: None,
                tool_env: Default::default(),
                ssh_auth_sock: None,
                devsbd_arch: None,
                devsbd_error: None,
                volumes: Vec::new(),
                bind_dirs: Vec::new(),
                dispatcher: None,
                profile: None,
                placement: None,
                config_dir: None,
                extra_env: Default::default(),
                forwarded_ports: Default::default(),
                done: None,
                incarnation: None,
                intercept: None,
                claims: Vec::new(),
                endpoints: Vec::new(),
                progress: None,
                github_repos: Vec::new(),
                resend: None,
                placer_access: None,
                build_notes: Vec::new(),
                git_env: Default::default(),
                created_unix: 0,
            },
        );
    }

    #[test]
    fn moves_entry_but_keeps_container_and_id_so_a_rename_moves_nothing() {
        let mut state = State::default();
        insert(&mut state, "old");
        assert_eq!(rename_in_state(&mut state, "old", " new ").unwrap(), "new");
        assert!(!state.instances.contains_key("old"));
        assert_eq!(state.instances["new"].container, "devsandbox-old");
        assert_eq!(state.instances["new"].instance_id, "old");
    }

    #[test]
    fn rejects_empty_whitespace_a_slash_and_collision() {
        let mut state = State::default();
        insert(&mut state, "old");
        insert(&mut state, "taken");
        assert!(rename_in_state(&mut state, "old", "   ").is_err());
        assert!(rename_in_state(&mut state, "old", "a b").is_err());
        assert!(matches!(rename_in_state(&mut state, "old", "box/web-2"), Err(Refused::Invalid(m)) if m.contains("must not contain `/`")));
        assert!(rename_in_state(&mut state, "old", "old").is_err());
        assert!(rename_in_state(&mut state, "old", "taken").is_err());
        assert!(state.instances.contains_key("old"));
    }

    #[test]
    fn refuses_an_instance_a_run_is_still_materializing_which_would_resurrect_the_old_name() {
        use crate::state::{Phase, Progress};
        let dir = std::env::temp_dir().join(format!("devsandbox-rename-in-flight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.toml");
        State::update_at(&path, |s| {
            insert(s, "old");
            s.instances.get_mut("old").unwrap().progress =
                Some(Progress { phase: Phase::Building, pid: std::process::id(), boot: None, error: None });
            Ok(())
        })
        .unwrap();
        let err = rename_exact_at(&path, "old", "new").unwrap_err();
        assert!(matches!(err.downcast_ref::<Refused>(), Some(Refused::Invalid(_))), "{err}");
        assert!(State::load_at(&path).unwrap().instances.contains_key("old"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unknown_name_is_refused_as_unknown_so_the_daemon_answers_not_found() {
        let dir = std::env::temp_dir().join(format!("devsandbox-rename-unknown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = rename_exact_at(&dir.join("state.toml"), "ghost", "new").unwrap_err();
        assert!(matches!(err.downcast_ref::<Refused>(), Some(Refused::Unknown(_))), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
