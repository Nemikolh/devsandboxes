//! `devsandbox profile` and the daemon's `instances.setProfile`: show or
//! switch a running instance's profile (docs/architecture/instances/profiles.md,
//! *Switching*). Only the user switches: nothing a container can send
//! reaches this (no control request names a profile). `name` is the exact
//! instance key, as `rename` takes it. `set_profile_at` is the silent core the
//! daemon shares (no stdout, stderr or prompts): it judges the record it
//! writes by reading it inside the locked state update, and restarts nothing,
//! as the container doesn't know its profile. A refusal is a typed
//! [`Refused`] so the daemon can answer `not-found` vs `invalid`.

use std::path::Path;

use anyhow::{Result, bail};

use crate::config::Config;
use crate::state::{Instance, State};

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

fn unknown(name: &str) -> Refused {
    Refused::Unknown(format!("no instance named `{name}` (see `devsandbox ps -a`)"))
}

pub fn profile(name: &str, profile: Option<&str>) -> Result<()> {
    let state_path = State::path()?;
    let style = crate::style::Style::stdout();
    match profile {
        Some(p) => {
            let p = set_profile_at(&state_path, name, p)?;
            println!("{}", profile_line(style, name, Some(&p), false));
        }
        None => {
            let state = State::load_at(&state_path)?;
            let Some(inst) = state.instances.get(name) else { bail!(unknown(name)) };
            let allowed = allowed_for(&mut None, inst);
            let disallowed = crate::snapshot::profile_disallowed(inst.profile.as_deref(), allowed.as_deref().ok());
            for line in show_lines(style, name, inst.profile.as_deref(), disallowed, Some(&allowed)) {
                println!("{line}");
            }
        }
    }
    Ok(())
}

pub(crate) fn profile_line(style: crate::style::Style, name: &str, profile: Option<&str>, disallowed: bool) -> String {
    let p = profile.unwrap_or("(none)");
    let flag = if disallowed { style.warn(" (its sandbox doesn't allow it any more)") } else { String::new() };
    format!("profile {}: {p}{flag}", style.paint(crate::style::Role::Name, name))
}

pub(crate) fn show_lines(
    style: crate::style::Style,
    name: &str,
    profile: Option<&str>,
    disallowed: bool,
    allowed: Option<&Result<Vec<String>, String>>,
) -> Vec<String> {
    let mut lines = vec![profile_line(style, name, profile, disallowed)];
    let label = style.dim("allowed:");
    match allowed {
        Some(Ok(a)) if a.is_empty() => lines.push(format!("{label} (none: its sandbox has no profiles)")),
        Some(Ok(a)) => lines.push(format!("{label} {}", a.join(", "))),
        Some(Err(why)) => lines.push(format!("{label} unknown ({why})")),
        None => {}
    }
    lines
}

fn allowed_for(loaded: &mut Option<Config>, inst: &Instance) -> Result<Vec<String>, String> {
    let Some(dir) = inst.config_dir.as_ref() else {
        return Err("it has no recorded config root (`devsandbox rebuild` records one)".into());
    };
    let config = match loaded {
        Some(c) => c,
        None => loaded.insert(Config::load(dir).map_err(|e| format!("can't read the config in {}: {e:#}", dir.display()))?),
    };
    let resolved = config
        .resolve_sandbox(&inst.sandbox)
        .map_err(|_| format!("sandbox `{}` isn't in the config in {} any more", inst.sandbox, dir.display()))?;
    Ok(config.allowed_profiles(&resolved))
}

fn check(sandbox: &str, allowed: &[String], profile: &str) -> Result<(), Refused> {
    if allowed.is_empty() {
        return Err(Refused::Invalid(format!("sandbox `{sandbox}` has no profiles")));
    }
    if !allowed.iter().any(|a| a == profile) {
        return Err(Refused::Invalid(format!(
            "sandbox `{sandbox}` doesn't allow profile `{profile}`; allowed: {}",
            allowed.join(", ")
        )));
    }
    Ok(())
}

pub fn set_profile_at(state: &Path, name: &str, profile: &str) -> Result<String> {
    State::update_at(state, |state| {
        let mut config = None;
        set_in_state(state, name, profile, &mut config)
    })
}

fn set_in_state(state: &mut State, name: &str, profile: &str, config: &mut Option<Config>) -> Result<String> {
    let Some(info) = state.instances.get(name) else { return Err(unknown(name).into()) };
    if let Some(why) = crate::commands::in_flight(name, info.progress.as_ref(), info.phase_view().as_ref()) {
        return Err(Refused::Invalid(why).into());
    }
    let allowed = allowed_for(config, info).map_err(|why| Refused::Invalid(format!("can't switch `{name}`'s profile: {why}")))?;
    check(&info.sandbox, &allowed, profile)?;
    let project = last_profile_key(info)?;
    let sandbox = info.sandbox.clone();
    state.instances.get_mut(name).expect("checked above").profile = Some(profile.to_string());
    state.last_profile.entry(project).or_default().insert(sandbox, profile.to_string());
    Ok(profile.to_string())
}

fn last_profile_key(info: &Instance) -> Result<String> {
    match &info.project {
        p if !p.is_empty() => Ok(p.clone()),
        _ => crate::commands::services::project_id(info.config_dir.as_deref().expect("allowed_for checked it")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"x\"\nprofiles = [\"work\", \"personal\"]\n\
                          [sandbox.bare]\nimage = \"x\"\nprofiles = []\n";

    fn state(root: Option<&str>, sandbox: &str) -> State {
        let root = root.map(|r| format!("config_dir = \"{r}\"\n")).unwrap_or_default();
        toml::from_str(&format!(
            "[instance.a]\nsandbox = \"{sandbox}\"\nproject = \"abc12345\"\ncontainer = \"c\"\nfolder = \"/f\"\n\
             workspace = \"/w\"\ncreated_unix = 0\nprofile = \"work\"\n{root}"
        ))
        .unwrap()
    }

    fn config() -> Option<Config> {
        Some(Config::parse(CONFIG).unwrap())
    }

    #[test]
    fn sets_the_profile_and_last_profile() {
        let mut s = state(Some("/cfg"), "web");
        assert_eq!(set_in_state(&mut s, "a", "personal", &mut config()).unwrap(), "personal");
        assert_eq!(s.instances["a"].profile.as_deref(), Some("personal"));
        assert_eq!(s.last_profile["abc12345"]["web"], "personal");
    }

    #[test]
    fn refusals_change_nothing() {
        let refused = |s: &mut State, name: &str, p: &str, c: &mut Option<Config>| {
            set_in_state(s, name, p, c).unwrap_err().downcast::<Refused>().unwrap()
        };
        let mut s = state(Some("/cfg"), "web");
        assert_eq!(
            refused(&mut s, "nope", "work", &mut config()),
            Refused::Unknown("no instance named `nope` (see `devsandbox ps -a`)".into())
        );
        assert_eq!(
            refused(&mut s, "a", "other", &mut config()),
            Refused::Invalid("sandbox `web` doesn't allow profile `other`; allowed: work, personal".into())
        );
        let mut bare = state(Some("/cfg"), "bare");
        assert_eq!(refused(&mut bare, "a", "work", &mut config()), Refused::Invalid("sandbox `bare` has no profiles".into()));
        let mut gone = state(Some("/cfg"), "gone");
        let Refused::Invalid(m) = refused(&mut gone, "a", "work", &mut config()) else { panic!() };
        assert_eq!(m, "can't switch `a`'s profile: sandbox `gone` isn't in the config in /cfg any more");
        let mut rootless = state(None, "web");
        let Refused::Invalid(m) = refused(&mut rootless, "a", "work", &mut config()) else { panic!() };
        assert!(m.contains("no recorded config root"), "{m}");
        let mut unreadable = state(Some("/nonexistent/devsandbox-profile-test"), "web");
        let Refused::Invalid(m) = refused(&mut unreadable, "a", "work", &mut None) else { panic!() };
        assert!(m.contains("can't read the config in /nonexistent/devsandbox-profile-test"), "{m}");
        for s in [&s, &bare, &gone, &rootless, &unreadable] {
            assert_eq!(s.instances["a"].profile.as_deref(), Some("work"));
            assert!(s.last_profile.is_empty());
        }
    }

    #[test]
    fn in_flight_is_refused_because_its_run_would_save_the_old_profile_back() {
        let mut s = state(Some("/cfg"), "web");
        let me = std::process::id();
        s.instances.get_mut("a").unwrap().progress =
            Some(toml::from_str(&format!("phase = \"building\"\npid = {me}\n")).unwrap());
        let e = set_in_state(&mut s, "a", "personal", &mut config()).unwrap_err().downcast::<Refused>().unwrap();
        assert!(matches!(e, Refused::Invalid(m) if m.contains("still building")));
    }

    #[test]
    fn show_lines_read_as_the_switch() {
        let plain = crate::style::Style::plain();
        assert_eq!(profile_line(plain, "web-1", Some("work"), false), "profile web-1: work");
        let two = Ok(vec!["work".to_string(), "personal".to_string()]);
        assert_eq!(show_lines(plain, "web-1", Some("work"), false, Some(&two)), ["profile web-1: work", "allowed: work, personal"]);
        assert_eq!(
            show_lines(plain, "web-1", Some("gone"), true, None),
            ["profile web-1: gone (its sandbox doesn't allow it any more)"]
        );
        assert_eq!(
            show_lines(plain, "web-1", None, false, Some(&Ok(Vec::new()))),
            ["profile web-1: (none)", "allowed: (none: its sandbox has no profiles)"]
        );
        assert_eq!(show_lines(plain, "web-1", None, false, Some(&Err("why".into())))[1], "allowed: unknown (why)");
    }

    #[test]
    fn show_lines_colors_the_name_and_a_disallowed_profile() {
        let on = crate::style::Style { on: true };
        assert_eq!(profile_line(on, "web-1", Some("work"), false), "profile \x1b[1;36mweb-1\x1b[0m: work");
        let flagged = profile_line(on, "web-1", Some("gone"), true);
        assert!(flagged.ends_with("\x1b[33m (its sandbox doesn't allow it any more)\x1b[0m"), "{flagged}");
    }
}
