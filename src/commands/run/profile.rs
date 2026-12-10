//! Which profile a new instance is in (docs/architecture/instances/profiles.md,
//! *Per instance*): chosen by `run` on this host, or by the placer for a
//! placed run ([`choose_at`]), never by the worker.

use std::path::Path;

use anyhow::{bail, Result};

use crate::config::{Config, ResolvedSandbox};
use crate::state::State;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub profile: Option<String>,
    pub note: Option<String>,
    pub project: String,
}

pub(crate) fn choose(
    config: &Config,
    sandbox_name: &str,
    sandbox: &ResolvedSandbox,
    state: &State,
    project: &str,
    requested: Option<&str>,
) -> Result<Chosen> {
    let allowed = config.allowed_profiles(sandbox);
    let last = state.last_profile.get(project).and_then(|m| m.get(sandbox_name));
    let profile = choose_profile(sandbox_name, &allowed, requested, last.map(String::as_str))?;
    let note = profile_note(&allowed, profile.as_deref(), requested.is_some());
    Ok(Chosen { profile, note, project: project.to_string() })
}

pub(crate) fn as_sent(config: &Config, sandbox_name: &str, sandbox: &ResolvedSandbox, sent: Option<&str>) -> Result<Option<String>> {
    match sent {
        Some(p) => choose_profile(sandbox_name, &config.allowed_profiles(sandbox), Some(p), None),
        None => Ok(None),
    }
}

pub(crate) fn choose_at(state: &Path, dir: &Path, sandbox_name: &str, requested: Option<&str>) -> Result<Chosen> {
    let config = Config::load(dir)?;
    let sandbox = config.resolve_sandbox(sandbox_name)?;
    let project = crate::commands::services::project_id(dir)?;
    choose(&config, sandbox_name, &sandbox, &State::load_at(state)?, &project, requested)
}

pub(crate) fn remember(state: &mut State, project: &str, sandbox_name: &str, profile: &str) {
    state.last_profile.entry(project.to_string()).or_default().insert(sandbox_name.to_string(), profile.to_string());
}

pub(crate) fn choose_profile(
    sandbox: &str,
    allowed: &[String],
    requested: Option<&str>,
    last: Option<&str>,
) -> Result<Option<String>> {
    if let Some(p) = requested {
        if allowed.is_empty() {
            bail!("sandbox `{sandbox}` has no profiles; drop --profile `{p}`");
        }
        if !allowed.iter().any(|a| a == p) {
            bail!("sandbox `{sandbox}` doesn't allow profile `{p}`; allowed: {}", allowed.join(", "));
        }
        return Ok(Some(p.to_string()));
    }
    Ok(last
        .filter(|l| allowed.iter().any(|a| a == l))
        .map(str::to_string)
        .or_else(|| allowed.first().cloned()))
}

pub(crate) fn profile_note(allowed: &[String], chosen: Option<&str>, requested: bool) -> Option<String> {
    let p = chosen.filter(|_| allowed.len() > 1)?;
    Some(if requested { format!("profile: {p}") } else { format!("profile: {p} (--profile to choose)") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn requested_must_be_allowed() {
        let allowed = names(&["work", "personal"]);
        assert_eq!(choose_profile("web", &allowed, Some("personal"), Some("work")).unwrap().as_deref(), Some("personal"));
        let err = choose_profile("web", &allowed, Some("other"), None).unwrap_err().to_string();
        assert_eq!(err, "sandbox `web` doesn't allow profile `other`; allowed: work, personal");
        let err = choose_profile("web", &[], Some("work"), None).unwrap_err().to_string();
        assert_eq!(err, "sandbox `web` has no profiles; drop --profile `work`");
    }

    #[test]
    fn last_while_still_allowed_else_first() {
        let allowed = names(&["work", "personal"]);
        assert_eq!(choose_profile("web", &allowed, None, Some("personal")).unwrap().as_deref(), Some("personal"));
        assert_eq!(choose_profile("web", &allowed, None, Some("gone")).unwrap().as_deref(), Some("work"));
        assert_eq!(choose_profile("web", &allowed, None, None).unwrap().as_deref(), Some("work"));
    }

    #[test]
    fn nothing_allowed_is_no_profile() {
        assert_eq!(choose_profile("web", &[], None, Some("work")).unwrap(), None);
        assert_eq!(choose_profile("web", &[], None, None).unwrap(), None);
    }

    #[test]
    fn choose_at_reads_the_hosts_last_profile_for_the_root() {
        let dir = std::env::temp_dir().join(format!("devsandbox-profile-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"img\"\nprofiles = [\"work\", \"personal\"]\n",
        )
        .unwrap();
        let state = dir.join("state.toml");
        let chosen = choose_at(&state, &dir, "web", None).unwrap();
        assert_eq!((chosen.profile.as_deref(), chosen.note.as_deref()), (Some("work"), Some("profile: work (--profile to choose)")));
        assert_eq!(chosen.project, crate::commands::services::project_id(&dir).unwrap());
        State::update_at(&state, |s| {
            remember(s, &chosen.project, "web", "personal");
            Ok(())
        })
        .unwrap();
        assert_eq!(choose_at(&state, &dir, "web", None).unwrap().profile.as_deref(), Some("personal"));
        assert_eq!(choose_at(&state, &dir, "web", Some("work")).unwrap().note.as_deref(), Some("profile: work"));
        assert!(choose_at(&state, &dir, "web", Some("other")).is_err());
        assert!(choose_at(&state, &dir, "nope", None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_placed_run_takes_the_profile_as_sent() {
        let config: Config = toml::from_str("[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"img\"\nprofiles = [\"work\", \"personal\"]\n").unwrap();
        let web = config.resolve_sandbox("web").unwrap();
        assert_eq!(as_sent(&config, "web", &web, Some("personal")).unwrap().as_deref(), Some("personal"));
        assert_eq!(as_sent(&config, "web", &web, None).unwrap(), None, "none sent: none, not the first allowed");
        let e = as_sent(&config, "web", &web, Some("other")).unwrap_err().to_string();
        assert_eq!(e, "sandbox `web` doesn't allow profile `other`; allowed: work, personal");
    }

    #[test]
    fn note_only_when_there_was_a_choice() {
        let two = names(&["work", "personal"]);
        assert_eq!(profile_note(&two, Some("work"), false).as_deref(), Some("profile: work (--profile to choose)"));
        assert_eq!(profile_note(&two, Some("work"), true).as_deref(), Some("profile: work"));
        assert_eq!(profile_note(&names(&["work"]), Some("work"), false), None);
        assert_eq!(profile_note(&[], None, false), None);
    }
}
