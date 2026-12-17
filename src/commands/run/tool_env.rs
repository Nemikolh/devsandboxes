//! The tool environment (docs/architecture/instances/identity.md, *Tool
//! environment*): whether Chromium's sandbox can work in the container, as
//! `devsbd userns check` finds it after create ([`check_argv`], [`check`],
//! [`browser_sandbox`]), and the env every exec then gets from it
//! ([`tool_env`]), recorded on the instance (`state::Instance::tool_env`).
//! On a root plan the browser goes through the helper's wrapper
//! (`devsbd/src/browser.rs`), which starts it at a non-root euid: its own
//! euid 0 is where Chromium refuses its sandbox.
//!
//! `BROWSER` points at the helper's opener on every plan with the helper:
//! Python's `webbrowser` reads it first and Node's `open` falls back to it
//! with no desktop, so the `xdg-open` link on `PATH` alone misses both. Keys
//! the sandbox sets itself (`containerEnv`/`remoteEnv`, `PATH` included) are
//! never overridden. `PLAYWRIGHT_MCP_SANDBOX` and `CHROMIUM_FLAGS` are
//! unverified knobs. A root plan's wrapper dir goes before the image's `PATH`
//! because `exec -e PATH` replaces it; an unreadable `PATH` reads as unset.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::runtime::backend;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserSandbox {
    On,
    Off(String),
}

const SANDBOX_OFF_KNOBS: [(&str, &str); 5] = [
    ("PUPPETEER_DANGEROUS_NO_SANDBOX", "1"),
    ("ELECTRON_DISABLE_SANDBOX", "1"),
    ("QTWEBENGINE_DISABLE_SANDBOX", "1"),
    ("PLAYWRIGHT_MCP_SANDBOX", "false"),
    ("CHROMIUM_FLAGS", "--no-sandbox"),
];

const ROOT_SILENCERS: [(&str, &str); 2] = [("PIP_ROOT_USER_ACTION", "ignore"), ("BUNDLE_SILENCE_ROOT_WARNING", "1")];

const SANDBOX_ON: (&str, &str) = ("DEVSANDBOX_BROWSER_SANDBOX", "1");

const WRAPPER_VARS: [&str; 4] = ["DEVSANDBOX_CHROME", "CHROME_PATH", "CHROME_BIN", "PUPPETEER_EXECUTABLE_PATH"];

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub(super) fn image_path(env: &[(String, String)]) -> Option<&str> {
    env.iter().rev().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str())
}

pub(super) fn check_argv(container: &str, exec_user: Option<&str>) -> Vec<String> {
    let mut args = vec!["exec".to_string()];
    if let Some(user) = exec_user {
        args.extend(["-u".into(), user.into()]);
    }
    args.extend([container, crate::devsbd::BIN, "userns", "check"].map(String::from));
    if root_plan(exec_user) {
        args.push("--as-root".into());
    }
    args
}

pub(crate) fn root_plan(exec_user: Option<&str>) -> bool {
    exec_user == Some("root")
}

pub(super) fn check(argv: &[String]) -> Option<BrowserSandbox> {
    let out = Command::new(backend().bin()).args(argv).stdin(Stdio::null()).output().ok()?;
    browser_sandbox(out.status.code(), &String::from_utf8_lossy(&out.stderr))
}

pub(super) fn browser_sandbox(code: Option<i32>, stderr: &str) -> Option<BrowserSandbox> {
    match code? {
        0 => Some(BrowserSandbox::On),
        1 => {
            let line = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("devsbd userns check failed");
            let parsed = line.strip_prefix("devsbd: userns: ").and_then(|rest| rest.rsplit_once(": "));
            let why = match parsed {
                Some(("unshare(CLONE_NEWUSER)" | "clone(CLONE_NEWPID)", "EPERM")) => "no user namespaces: seccomp",
                Some(("uid_map" | "gid_map" | "setgroups", "EPERM")) => {
                    "no user namespaces: AppArmor restriction on the host"
                }
                Some(("euid", "root")) => "execs run as root",
                _ => line,
            };
            Some(BrowserSandbox::Off(why.into()))
        }
        _ => None,
    }
}

pub(super) fn tool_env(
    root_plan: bool,
    helper: bool,
    sandbox: Option<&BrowserSandbox>,
    image_path: Option<&str>,
    user_keys: &BTreeSet<&str>,
) -> BTreeMap<String, String> {
    let mut env: Vec<(&str, String)> = match (root_plan, sandbox) {
        (false, Some(BrowserSandbox::On)) => vec![(SANDBOX_ON.0, SANDBOX_ON.1.into())],
        (true, Some(BrowserSandbox::On)) => {
            let mut env = vec![(SANDBOX_ON.0, SANDBOX_ON.1.into())];
            env.extend(WRAPPER_VARS.map(|k| (k, crate::devsbd::BROWSER_WRAPPER.to_string())));
            env.push(("PATH", format!("{}:{}", crate::devsbd::BIN_DIR, image_path.unwrap_or(DEFAULT_PATH))));
            env
        }
        _ => SANDBOX_OFF_KNOBS.map(|(k, v)| (k, v.to_string())).to_vec(),
    };
    if root_plan {
        env.extend(ROOT_SILENCERS.map(|(k, v)| (k, v.to_string())));
    }
    if helper {
        env.push(("BROWSER", crate::devsbd::OPENER.to_string()));
    }
    env.into_iter().filter(|(k, _)| !user_keys.contains(k)).map(|(k, v)| (k.to_string(), v)).collect()
}

pub(super) fn sandbox_browser<'a>(
    remote_env: &'a BTreeMap<String, String>,
    container_env: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    remote_env.get("BROWSER").or_else(|| container_env.get("BROWSER")).map(String::as_str)
}

pub(super) fn opened_logins(brokered: &[(String, crate::credentials::claim::Brokered)]) -> BTreeSet<&str> {
    brokered.iter().filter(|(_, b)| !b.authorize.is_empty()).map(|(kind, _)| kind.as_str()).collect()
}

pub(super) fn unbrokered_login(brokered: &BTreeSet<&str>, sandbox_browser: Option<&str>) -> Option<String> {
    if brokered.is_empty() || sandbox_browser.is_none_or(|b| b == crate::devsbd::OPENER) {
        return None;
    }
    let kinds = brokered.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(" or ");
    Some(format!(
        "`BROWSER` is set by the sandbox: the {kinds} login an agent opens can't be brokered \
         (unset it, or set it to {})",
        crate::devsbd::OPENER
    ))
}

pub(crate) fn summary(root_plan: bool, sandbox: Option<&BrowserSandbox>) -> String {
    match sandbox {
        Some(on @ BrowserSandbox::On) => format!("browser sandbox: {}", label(root_plan, on)),
        Some(off) => format!("browser sandbox: {}; sandbox-off knobs set", label(root_plan, off)),
        None => "browser sandbox: off (unknown: the userns check didn't run); sandbox-off knobs set".into(),
    }
}

pub(crate) fn label(root_plan: bool, sandbox: &BrowserSandbox) -> String {
    match (root_plan, sandbox) {
        (false, BrowserSandbox::On) => "on".into(),
        (true, BrowserSandbox::On) => format!("on (through {})", crate::devsbd::BROWSER_WRAPPER),
        (_, BrowserSandbox::Off(why)) => format!("off ({why})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn off(why: &str) -> Option<BrowserSandbox> {
        Some(BrowserSandbox::Off(why.into()))
    }

    #[test]
    fn check_argv_per_plan() {
        let tail = ["c", crate::devsbd::BIN, "userns", "check"];
        assert_eq!(check_argv("c", Some("vscode"))[..3], ["exec", "-u", "vscode"]);
        assert_eq!(check_argv("c", Some("vscode"))[3..], tail);
        let root = check_argv("c", Some("root"));
        assert_eq!(root[3..7], tail);
        assert_eq!(root[7..], ["--as-root"]);
        assert_eq!(check_argv("c", None)[1..], tail);
    }

    #[test]
    fn browser_sandbox_reads_the_outcome() {
        assert_eq!(browser_sandbox(Some(0), ""), Some(BrowserSandbox::On));
        let seccomp = off("no user namespaces: seccomp");
        let apparmor = off("no user namespaces: AppArmor restriction on the host");
        for (line, want) in [
            ("devsbd: userns: unshare(CLONE_NEWUSER): EPERM\n", &seccomp),
            ("devsbd: userns: clone(CLONE_NEWPID): EPERM\n", &seccomp),
            ("devsbd: userns: euid: root\n", &off("execs run as root")),
            ("devsbd: userns: uid_map: EPERM\n", &apparmor),
            ("devsbd: userns: gid_map: EPERM\n", &apparmor),
            ("devsbd: userns: setgroups: EPERM\n", &apparmor),
        ] {
            assert_eq!(&browser_sandbox(Some(1), line), want, "{line}");
        }
    }

    #[test]
    fn other_errnos_steps_or_no_line_are_read_raw() {
        assert_eq!(
            browser_sandbox(Some(1), "devsbd: userns: unshare(CLONE_NEWUSER): ENOSPC\n"),
            off("devsbd: userns: unshare(CLONE_NEWUSER): ENOSPC")
        );
        assert_eq!(browser_sandbox(Some(1), "devsbd: userns: fork: 11\n"), off("devsbd: userns: fork: 11"));
        assert_eq!(browser_sandbox(Some(1), "\n"), off("devsbd userns check failed"));
    }

    #[test]
    fn an_old_helpers_usage_error_exec_failures_and_signals_are_unknown() {
        for code in [Some(2), Some(126), Some(127), None] {
            assert_eq!(browser_sandbox(code, "usage: devsbd …"), None, "{code:?}");
        }
    }

    fn keys(env: &BTreeMap<String, String>) -> Vec<&str> {
        env.keys().map(String::as_str).collect()
    }

    const OPENER: &str = "/run/devsandbox/bin/xdg-open";

    const KNOBS: [&str; 6] = [
        "BROWSER",
        "CHROMIUM_FLAGS",
        "ELECTRON_DISABLE_SANDBOX",
        "PLAYWRIGHT_MCP_SANDBOX",
        "PUPPETEER_DANGEROUS_NO_SANDBOX",
        "QTWEBENGINE_DISABLE_SANDBOX",
    ];

    fn on() -> Option<BrowserSandbox> {
        Some(BrowserSandbox::On)
    }

    fn seccomp() -> Option<BrowserSandbox> {
        off("no user namespaces: seccomp")
    }

    #[test]
    fn a_non_root_plan_with_a_working_sandbox_gets_the_opt_in_and_the_opener_only() {
        let env = tool_env(false, true, on().as_ref(), Some("/usr/bin"), &BTreeSet::new());
        assert_eq!(
            env,
            BTreeMap::from([("BROWSER".into(), OPENER.into()), ("DEVSANDBOX_BROWSER_SANDBOX".into(), "1".into())])
        );
    }

    #[test]
    fn a_non_root_plan_with_the_sandbox_off_or_unknown_gets_the_knobs() {
        for sandbox in [seccomp().as_ref(), None] {
            let env = tool_env(false, true, sandbox, Some("/usr/bin"), &BTreeSet::new());
            assert_eq!(keys(&env), KNOBS, "{sandbox:?}");
            assert_eq!((env["PLAYWRIGHT_MCP_SANDBOX"].as_str(), env["CHROMIUM_FLAGS"].as_str()), ("false", "--no-sandbox"));
            assert_eq!(env["BROWSER"], OPENER);
        }
    }

    #[test]
    fn a_root_plan_with_the_sandbox_off_or_unknown_gets_the_knobs_and_the_silencers() {
        let mut root = KNOBS.to_vec();
        root.extend(["PIP_ROOT_USER_ACTION", "BUNDLE_SILENCE_ROOT_WARNING"]);
        root.sort();
        for sandbox in [seccomp().as_ref(), None] {
            let env = tool_env(true, true, sandbox, Some("/usr/bin"), &BTreeSet::new());
            assert_eq!(keys(&env), root, "{sandbox:?}");
            assert_eq!(env["PIP_ROOT_USER_ACTION"], "ignore");
            assert_eq!(env["BROWSER"], OPENER);
        }
    }

    #[test]
    fn a_root_plan_with_a_working_sandbox_goes_through_the_wrapper_without_knobs() {
        let env = tool_env(true, true, on().as_ref(), Some("/opt/x/bin:/usr/bin"), &BTreeSet::new());
        let wrapper = "/run/devsandbox/bin/chrome";
        assert_eq!(
            env,
            BTreeMap::from(
                [
                    ("DEVSANDBOX_BROWSER_SANDBOX", "1"),
                    ("DEVSANDBOX_CHROME", wrapper),
                    ("CHROME_PATH", wrapper),
                    ("CHROME_BIN", wrapper),
                    ("PUPPETEER_EXECUTABLE_PATH", wrapper),
                    ("PATH", "/run/devsandbox/bin:/opt/x/bin:/usr/bin"),
                    ("PIP_ROOT_USER_ACTION", "ignore"),
                    ("BUNDLE_SILENCE_ROOT_WARNING", "1"),
                    ("BROWSER", OPENER),
                ]
                .map(|(k, v)| (k.to_string(), v.to_string()))
            )
        );
    }

    #[test]
    fn without_an_image_path_the_wrapper_dir_goes_before_debians_default() {
        let env = tool_env(true, true, on().as_ref(), None, &BTreeSet::new());
        assert_eq!(env["PATH"], "/run/devsandbox/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    }

    #[test]
    fn keys_the_sandbox_sets_itself_are_left_out_path_included() {
        let user = BTreeSet::from(["CHROMIUM_FLAGS", "PIP_ROOT_USER_ACTION", "DEVSANDBOX_BROWSER_SANDBOX", "PATH", "CHROME_BIN"]);
        let env = tool_env(true, true, None, None, &user);
        assert!(!env.contains_key("CHROMIUM_FLAGS") && !env.contains_key("PIP_ROOT_USER_ACTION"), "{env:?}");
        assert_eq!(keys(&tool_env(false, true, on().as_ref(), None, &user)), ["BROWSER"]);
        let env = tool_env(true, true, on().as_ref(), Some("/usr/bin"), &user);
        assert_eq!(
            keys(&env),
            ["BROWSER", "BUNDLE_SILENCE_ROOT_WARNING", "CHROME_PATH", "DEVSANDBOX_CHROME", "PUPPETEER_EXECUTABLE_PATH"]
        );
    }

    #[test]
    fn a_sandboxs_own_browser_wins_and_no_helper_means_no_opener() {
        let user = BTreeSet::from(["BROWSER"]);
        assert!(!tool_env(true, true, on().as_ref(), None, &user).contains_key("BROWSER"));
        assert!(!tool_env(false, true, None, None, &user).contains_key("BROWSER"));
        assert!(!tool_env(false, false, None, None, &BTreeSet::new()).contains_key("BROWSER"));
    }

    #[test]
    fn image_path_is_the_last_path_entry() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        assert_eq!(image_path(&env(&[("A", "1"), ("PATH", "/a"), ("PATH", "/b")])), Some("/b"));
        assert_eq!(image_path(&env(&[("A", "1")])), None);
    }

    #[test]
    fn summary_lines() {
        assert_eq!(summary(false, Some(&BrowserSandbox::On)), "browser sandbox: on");
        assert_eq!(
            summary(false, off("no user namespaces: seccomp").as_ref()),
            "browser sandbox: off (no user namespaces: seccomp); sandbox-off knobs set"
        );
        assert_eq!(summary(true, Some(&BrowserSandbox::On)), "browser sandbox: on (through /run/devsandbox/bin/chrome)");
        assert_eq!(
            summary(true, off("no user namespaces: seccomp").as_ref()),
            "browser sandbox: off (no user namespaces: seccomp); sandbox-off knobs set"
        );
        assert_eq!(
            summary(false, None),
            "browser sandbox: off (unknown: the userns check didn't run); sandbox-off knobs set"
        );
        assert_eq!(label(false, &BrowserSandbox::On), "on");
        assert_eq!(label(true, &BrowserSandbox::Off("seccomp".into())), "off (seccomp)");
    }

    #[test]
    fn a_brokered_login_is_warned_of_only_when_browser_bypasses_the_opener() {
        let anthropic = BTreeSet::from(["anthropic"]);
        assert_eq!(unbrokered_login(&anthropic, Some(OPENER)), None);
        assert_eq!(unbrokered_login(&anthropic, None), None);
        assert_eq!(
            unbrokered_login(&anthropic, Some("/usr/bin/firefox")).as_deref(),
            Some(
                "`BROWSER` is set by the sandbox: the `anthropic` login an agent opens can't be brokered \
                 (unset it, or set it to /run/devsandbox/bin/xdg-open)"
            )
        );
        assert_eq!(unbrokered_login(&BTreeSet::new(), Some("/usr/bin/firefox")), None, "no brokered claim");
        let two = unbrokered_login(&BTreeSet::from(["b", "a"]), Some("")).unwrap();
        assert!(two.contains("the `a` or `b` login"), "{two}");
    }

    #[test]
    fn only_a_login_opened_in_a_browser_is_warned_of() {
        let brokered: Vec<(String, crate::credentials::claim::Brokered)> = ["anthropic", "chatgpt"]
            .into_iter()
            .map(|k| (k.to_string(), crate::credentials::builtin::by_kind(k).unwrap().pinned.brokered.clone().unwrap()))
            .collect();
        assert_eq!(opened_logins(&brokered), BTreeSet::from(["anthropic"]), "chatgpt's device login opens nothing");
        assert_eq!(unbrokered_login(&opened_logins(&brokered[1..]), Some("/usr/bin/firefox")), None);
        let mut registered = brokered[0].1.clone();
        (registered.client_id, registered.register) = (None, Some("https://mcp.example.com/register".into()));
        let with = [brokered.clone(), vec![("mcp:example".to_string(), registered)]].concat();
        assert_eq!(opened_logins(&with), BTreeSet::from(["anthropic", "mcp:example"]), "a client registered per login opens its page too");
    }

    #[test]
    fn the_sandboxes_browser_is_its_substituted_value_remote_env_first() {
        use crate::config::{ContainerEnv, MountContext, substitute};
        let ctx = MountContext {
            config_dir: "/cfg",
            workspace_folder: "/w",
            workspace_folder_basename: "w",
            shared_volumes: "/s",
            instance: "i",
            container_env: None,
        };
        let image = vec![("DSB_BIN".to_string(), "/run/devsandbox/bin".to_string())];
        let template = BTreeMap::from([("BROWSER".to_string(), "${containerEnv:DSB_BIN}/xdg-open".to_string())]);
        let container_env = ContainerEnv::resolve(Some(&template), image, "/root".into(), &ctx);
        let none = BTreeMap::new();
        assert_eq!(sandbox_browser(&none, &container_env.sandbox), Some(OPENER));
        assert_eq!(unbrokered_login(&BTreeSet::from(["anthropic"]), sandbox_browser(&none, &container_env.sandbox)), None);
        let ctx = MountContext { container_env: Some(&container_env), ..ctx };
        let remote: BTreeMap<String, String> = [("BROWSER", "${containerEnv:DSB_BIN}/other")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), substitute(v, &ctx)))
            .collect();
        assert_eq!(sandbox_browser(&remote, &container_env.sandbox), Some("/run/devsandbox/bin/other"));
        assert_eq!(sandbox_browser(&none, &none), None);
    }

    #[test]
    fn serde_shape() {
        #[derive(Serialize, Deserialize)]
        struct T {
            browser_sandbox: BrowserSandbox,
        }
        let on = toml::to_string(&T { browser_sandbox: BrowserSandbox::On }).unwrap();
        assert_eq!(on.trim(), "browser_sandbox = \"on\"");
        let text = toml::to_string(&T { browser_sandbox: BrowserSandbox::Off("x y".into()) }).unwrap();
        let back: T = toml::from_str(&text).unwrap();
        assert_eq!(back.browser_sandbox, BrowserSandbox::Off("x y".into()));
        let inline: T = toml::from_str("browser_sandbox = { off = \"why\" }").unwrap();
        assert_eq!(inline.browser_sandbox, BrowserSandbox::Off("why".into()));
    }
}
