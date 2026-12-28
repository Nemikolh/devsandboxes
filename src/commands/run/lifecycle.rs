//! Lifecycle hooks: `initializeCommand` on the host, the rest via `exec` in the
//! container, with the flags `commands::exec::exec_argv_with` passes so they
//! carry the same agent env as the CLI and TUI. Per hook, as in the
//! devcontainer spec, every feature's command runs in install order, then the
//! sandbox's own ([`hook_steps`]).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::config::{LifecycleCommand, SandboxProperties};
use crate::features::{FeatureMetadata, ResolvedFeature};
use crate::runtime::Backend;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hook {
    OnCreate,
    UpdateContent,
    PostCreate,
    PostStart,
    PostAttach,
}

impl Hook {
    pub(crate) const ALL: [Hook; 5] =
        [Hook::OnCreate, Hook::UpdateContent, Hook::PostCreate, Hook::PostStart, Hook::PostAttach];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Hook::OnCreate => "onCreateCommand",
            Hook::UpdateContent => "updateContentCommand",
            Hook::PostCreate => "postCreateCommand",
            Hook::PostStart => "postStartCommand",
            Hook::PostAttach => "postAttachCommand",
        }
    }

    fn of_sandbox(self, props: &SandboxProperties) -> Option<&LifecycleCommand> {
        match self {
            Hook::OnCreate => props.on_create_command.as_ref(),
            Hook::UpdateContent => props.update_content_command.as_ref(),
            Hook::PostCreate => props.post_create_command.as_ref(),
            Hook::PostStart => props.post_start_command.as_ref(),
            Hook::PostAttach => props.post_attach_command.as_ref(),
        }
    }

    fn of_feature(self, md: &FeatureMetadata) -> Option<&LifecycleCommand> {
        match self {
            Hook::OnCreate => md.on_create_command.as_ref(),
            Hook::UpdateContent => md.update_content_command.as_ref(),
            Hook::PostCreate => md.post_create_command.as_ref(),
            Hook::PostStart => md.post_start_command.as_ref(),
            Hook::PostAttach => md.post_attach_command.as_ref(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Step<'a> {
    pub(crate) label: String,
    pub(crate) cmd: &'a LifecycleCommand,
}

pub(crate) fn hook_steps<'a>(
    hook: Hook,
    features: &'a [ResolvedFeature],
    props: &'a SandboxProperties,
) -> Vec<Step<'a>> {
    let features = features.iter().filter_map(|f| {
        hook.of_feature(&f.metadata).map(|cmd| Step { label: format!("{} ({})", hook.name(), f.id()), cmd })
    });
    let sandbox = hook.of_sandbox(props).map(|cmd| Step { label: hook.name().to_string(), cmd });
    features.chain(sandbox).collect()
}

pub(crate) fn lifecycle_steps<'a>(features: &'a [ResolvedFeature], props: &'a SandboxProperties) -> Vec<Step<'a>> {
    Hook::ALL.into_iter().flat_map(|hook| hook_steps(hook, features, props)).collect()
}

pub(super) fn run_host_commands(
    dir: &Path,
    cmd: &LifecycleCommand,
    mut run: impl FnMut(&[String], std::process::Command) -> Result<std::process::ExitStatus>,
) -> Result<()> {
    for argv in cmd.commands() {
        let Some((program, rest)) = argv.split_first() else { continue };
        let mut command = std::process::Command::new(program);
        command.args(rest).current_dir(dir);
        let status = run(&argv, command).with_context(|| format!("cannot run `{program}`"))?;
        if !status.success() {
            bail!("`{}` exited with status {}", argv.join(" "), status.code().unwrap_or(1));
        }
    }
    Ok(())
}

pub(crate) fn exec_lifecycle(
    rt: &dyn Backend,
    container: &str,
    workspace: &str,
    env: Option<&BTreeMap<String, String>>,
    remote_user: Option<&str>,
    ssh_auth_sock: Option<&str>,
    cmd: &LifecycleCommand,
) -> Result<()> {
    for argv in cmd.commands() {
        if argv.is_empty() {
            continue;
        }
        let args = lifecycle_argv(container, workspace, env, remote_user, ssh_auth_sock, argv);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        rt.run_checked(&arg_refs)?;
    }
    Ok(())
}

fn lifecycle_argv(
    container: &str,
    workspace: &str,
    env: Option<&BTreeMap<String, String>>,
    remote_user: Option<&str>,
    ssh_auth_sock: Option<&str>,
    argv: Vec<String>,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into(), "-w".into(), workspace.into()];
    if let Some(user) = remote_user {
        args.push("-u".into());
        args.push(user.to_string());
    }
    for (key, value) in env.into_iter().flatten() {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    if let Some(sock) = ssh_auth_sock {
        args.push("-e".into());
        args.push(format!("SSH_AUTH_SOCK={sock}"));
    }
    args.push(container.into());
    args.extend(crate::runtime::EXEC_UMASK.map(String::from));
    args.extend(argv);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(reference: &str, json: &str) -> ResolvedFeature {
        ResolvedFeature {
            source: crate::features::FeatureSource::parse(reference).unwrap(),
            dir: Default::default(),
            metadata: serde_json::from_str(json).unwrap(),
        }
    }

    fn labels(steps: &[Step]) -> Vec<String> {
        steps.iter().map(|s| s.label.clone()).collect()
    }

    #[test]
    fn hook_steps_run_each_features_command_in_install_order_then_the_sandboxs() {
        let features = [
            feature("ghcr.io/x/features/zeta:1", r#"{"postStartCommand": "zeta-up", "onCreateCommand": ["zeta", "init"]}"#),
            feature("ghcr.io/x/features/plain:1", r#"{"id": "plain"}"#),
            feature("./features/alpha", r#"{"id": "alpha", "postStartCommand": {"b": "b-up", "a": ["a-up"]}}"#),
        ];
        let props: SandboxProperties = toml::from_str("postStartCommand = \"own-up\"\npostAttachCommand = \"attach\"").unwrap();
        let steps = hook_steps(Hook::PostStart, &features, &props);
        assert_eq!(
            labels(&steps),
            ["postStartCommand (zeta)", "postStartCommand (alpha)", "postStartCommand"]
        );
        let argvs: Vec<Vec<Vec<String>>> = steps.iter().map(|s| s.cmd.commands()).collect();
        let sh = |s: &str| vec!["sh".to_string(), "-c".into(), s.into()];
        assert_eq!(argvs, [vec![sh("zeta-up")], vec![vec!["a-up".to_string()], sh("b-up")], vec![sh("own-up")]]);

        assert_eq!(
            labels(&lifecycle_steps(&features, &props)),
            [
                "onCreateCommand (zeta)",
                "postStartCommand (zeta)",
                "postStartCommand (alpha)",
                "postStartCommand",
                "postAttachCommand",
            ]
        );
    }

    #[test]
    fn hook_steps_without_any_command_are_empty() {
        let features = [feature("ghcr.io/x/features/plain:1", "{}")];
        let props = SandboxProperties::default();
        assert!(lifecycle_steps(&features, &props).is_empty());
        assert!(lifecycle_steps(&[], &props).is_empty());
        let props: SandboxProperties = toml::from_str("onCreateCommand = \"own\"").unwrap();
        assert_eq!(labels(&lifecycle_steps(&features, &props)), ["onCreateCommand"]);
    }

    #[test]
    fn lifecycle_argv_puts_sorted_env_then_ssh_sock_before_the_container() {
        let mut env = BTreeMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        env.insert("BAZ".to_string(), "qux".to_string());
        let argv = lifecycle_argv(
            "devsandbox-repo-abc1",
            "/workspaces/repository-1",
            Some(&env),
            Some("vscode"),
            Some("/run/devsandbox/ssh-agent.sock"),
            vec!["sh".into(), "-c".into(), "echo hi".into()],
        );
        assert_eq!(
            argv,
            vec![
                "exec",
                "-w",
                "/workspaces/repository-1",
                "-u",
                "vscode",
                "-e",
                "BAZ=qux",
                "-e",
                "FOO=bar",
                "-e",
                "SSH_AUTH_SOCK=/run/devsandbox/ssh-agent.sock",
                "devsandbox-repo-abc1",
                crate::runtime::SH,
                "-c",
                "umask 022 && exec \"$@\"",
                "sh",
                "sh",
                "-c",
                "echo hi",
            ]
        );
    }

    #[test]
    fn lifecycle_argv_omits_sock_when_none() {
        let argv = lifecycle_argv(
            "devsandbox-repo-abc1",
            "/workspaces/repository-1",
            None,
            None,
            None,
            vec!["true".into()],
        );
        assert_eq!(
            argv,
            [&["exec", "-w", "/workspaces/repository-1", "devsandbox-repo-abc1"][..], &crate::runtime::EXEC_UMASK, &["true"]].concat()
        );
    }
}
