//! The run flags that give a sandbox the boundary its `isolation` asks for
//! (docs/architecture/instances/lifecycle.md, *Isolation*). A host that
//! can't give it refuses, never falls back: a sandbox that quietly ran with
//! less would be trusted for more than it has. No flags means the runtime's
//! ordinary container, so everything else keys on whether there are some.

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::config::{Isolation, SandboxProperties};
use crate::deps::{Dep, INSTALL, Missing};
use crate::runtime::gvisor::{never_on, GvisorSupport};
use crate::runtime::installed::installed_on;
use crate::runtime::{every_network, Backend, Runtime};

use super::enabled_features;

fn isolation_decision(
    wanted: Option<Isolation>,
    support: impl FnOnce() -> Result<GvisorSupport>,
) -> Result<Vec<String>> {
    match wanted {
        None => return Ok(Vec::new()),
        Some(Isolation::Gvisor) => {}
        Some(Isolation::None) => bail!(
            "it was made in a container, and its sandbox now says `isolation = \"none\"`: `devsandbox rm` it, then \
             `devsandbox run` makes it on this host"
        ),
        Some(Isolation::Vm) => return Err(Isolation::Vm.unsupported()),
    }
    let why = match support() {
        Ok(GvisorSupport::None(reason)) => reason,
        Ok(usable) => return Ok(usable.run_args()),
        Err(e) => format!("cannot tell whether the runtime has gVisor: {e:#}"),
    };
    bail!("`isolation = \"gvisor\"` can't be had here: {why}")
}

pub(crate) fn isolation_on(rt: &dyn Backend, wanted: Option<Isolation>) -> Result<Vec<String>> {
    isolation_decision(wanted, || rt.gvisor_support()).map_err(|e| {
        let hint = docker_hint(wanted, rt.runtime(), || installed_on(Runtime::Docker));
        refused(format!("{e:#}{hint}"), wanted, || gvisor_installable(rt.runtime()))
    })
}

fn refused(why: String, wanted: Option<Isolation>, installable: impl FnOnce() -> Option<Dep>) -> anyhow::Error {
    match (wanted == Some(Isolation::Gvisor)).then(installable).flatten() {
        Some(dep) => Missing::refusal(Some(dep), format!("{why} ({INSTALL} sets up all that this config needs)")),
        None => Missing::refusal(None, why),
    }
}

fn gvisor_installable(on: Runtime) -> Option<Dep> {
    #[cfg(unix)]
    return crate::commands::install::gvisor_installable(on);
    #[cfg(not(unix))]
    {
        let _ = on;
        None
    }
}

fn docker_hint(wanted: Option<Isolation>, on: Runtime, docker_installed: impl FnOnce() -> bool) -> &'static str {
    if wanted == Some(Isolation::Gvisor) && never_on(on).is_some() && docker_installed() {
        " (docker is installed here: `runtime = \"docker\"` on the sandbox runs it there)"
    } else {
        ""
    }
}

pub(super) fn refuse_privileged(isolation_args: &[String], features: &[String]) -> Result<()> {
    let Some(feature) = features.first().filter(|_| !isolation_args.is_empty()) else { return Ok(()) };
    bail!(
        "feature `{feature}` asks for `privileged`, which can't go with `isolation = \"gvisor\"`: a privileged \
         container is given the host's devices; drop the feature or the isolation"
    )
}

pub(crate) fn check_start(
    wanted: Option<Isolation>,
    under_gvisor: impl FnOnce() -> Result<bool>,
    key: &str,
) -> Result<()> {
    if wanted == Some(Isolation::None) {
        bail!(
            "`{key}` was made in a container, and its sandbox now says `isolation = \"none\"`: `devsandbox rm {key}`, \
             then `devsandbox run` makes it on this host"
        );
    }
    if wanted.is_none() || under_gvisor()? {
        return Ok(());
    }
    bail!(
        "`{key}` was created without the `isolation = \"gvisor\"` its config asks for; \
         `devsandbox rebuild {key}` recreates it under gVisor"
    )
}

pub(crate) fn check_rebuild(rt: &dyn Backend, dir: &Path, props: &SandboxProperties) -> Result<()> {
    let isolation_args = isolation_on(rt, props.isolation)?;
    if isolation_args.is_empty() {
        return Ok(());
    }
    let mut privileged_by = Vec::new();
    for (reference, feature) in enabled_features(props, |_, source| crate::features::resolve(source, dir)) {
        if feature.with_context(|| format!("fetching feature `{reference}`"))?.metadata.privileged == Some(true) {
            privileged_by.push(reference);
        }
    }
    refuse_privileged(&isolation_args, &privileged_by)
}

pub(super) fn network_args(rt: &dyn Backend, isolation_args: &[String], networks: &[String]) -> Vec<String> {
    match isolation_args {
        [] => rt.network_run_args(networks),
        _ => every_network(networks),
    }
}

pub(super) fn connect_networks(
    rt: &dyn Backend,
    isolation_args: &[String],
    container: &str,
    networks: &[String],
) -> Result<()> {
    match isolation_args {
        [] => rt.connect_networks(container, networks),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unset_asks_nothing_and_adds_no_flag() {
        let unasked = || -> Result<GvisorSupport> { panic!("detection ran with no isolation asked for") };
        assert!(isolation_decision(None, unasked).unwrap().is_empty());
    }

    #[test]
    fn gvisor_gives_the_runtimes_flags() {
        let args = isolation_decision(Some(Isolation::Gvisor), || Ok(GvisorSupport::Runsc)).unwrap();
        assert_eq!(args, ["--runtime", "runsc"]);
        let args = isolation_decision(Some(Isolation::Gvisor), || Ok(GvisorSupport::Podman)).unwrap();
        assert_eq!(args, ["--runtime", "devsandbox-gvisor"]);
    }

    #[test]
    fn gvisor_is_refused_naming_the_key_and_why() {
        let err = |support: fn() -> Result<GvisorSupport>| {
            format!("{:#}", isolation_decision(Some(Isolation::Gvisor), support).unwrap_err())
        };
        let e = err(|| Ok(GvisorSupport::None("docker has no `runsc` runtime".into())));
        assert_eq!(e, "`isolation = \"gvisor\"` can't be had here: docker has no `runsc` runtime");
        let e = err(|| bail!("docker info: connection refused"));
        assert!(e.contains("`isolation = \"gvisor\"`") && e.contains("connection refused"), "{e}");
    }

    #[test]
    fn a_refusal_points_at_docker_only_where_docker_would_help() {
        let gvisor = Some(Isolation::Gvisor);
        assert!(docker_hint(gvisor, Runtime::Apple, || true).contains("`runtime = \"docker\"`"));
        assert_eq!(docker_hint(gvisor, Runtime::Apple, || false), "");
        assert_eq!(docker_hint(Some(Isolation::Vm), Runtime::Apple, || true), "");
        for can_have_it in [Runtime::Docker, Runtime::Podman] {
            assert_eq!(docker_hint(gvisor, can_have_it, || true), "", "{can_have_it:?}: its own reason names the install");
        }
    }

    #[test]
    fn a_refusal_carries_what_is_missing_only_when_it_can_be_installed() {
        let gvisor = Some(Isolation::Gvisor);
        let deps = |e: &anyhow::Error| e.downcast_ref::<Missing>().map(|m| m.deps.clone());
        let e = refused("no runsc".into(), gvisor, || Some(Dep::GvisorPodman));
        assert_eq!(deps(&e), Some(vec![Dep::GvisorPodman]));
        assert!(e.to_string().starts_with("no runsc (") && e.to_string().contains(INSTALL), "{e}");
        let e = refused("rootless docker".into(), gvisor, || None);
        assert_eq!((deps(&e), e.to_string().as_str()), (None, "rootless docker"));
        let e = refused("not built".into(), Some(Isolation::Vm), || panic!("nothing to install for a VM"));
        assert_eq!(deps(&e), None);
    }

    #[test]
    fn unbuilt_isolations_never_run_as_something_else() {
        let e = isolation_decision(Some(Isolation::Vm), || Ok(GvisorSupport::Runsc)).unwrap_err().to_string();
        assert!(e.contains("vm") && e.contains(crate::NOT_SUPPORTED_YET), "{e}");
    }

    #[test]
    fn a_container_never_follows_its_sandbox_onto_the_host() {
        let unasked = || -> Result<bool> { panic!("inspected for a sandbox that has no container") };
        let start = check_start(Some(Isolation::None), unasked, "web").unwrap_err().to_string();
        let rebuild = isolation_decision(Some(Isolation::None), || Ok(GvisorSupport::Runsc)).unwrap_err().to_string();
        for e in [start, rebuild] {
            assert!(e.contains("`isolation = \"none\"`") && e.contains("`devsandbox rm"), "{e}");
        }
    }

    #[test]
    fn a_container_made_without_the_isolation_asked_for_never_starts() {
        let unasked = || -> Result<bool> { panic!("inspected with no isolation asked for") };
        assert!(check_start(None, unasked, "web").is_ok());
        assert!(check_start(Some(Isolation::Gvisor), || Ok(true), "web").is_ok());
        let e = check_start(Some(Isolation::Gvisor), || Ok(false), "web").unwrap_err().to_string();
        assert!(e.contains("`isolation = \"gvisor\"`") && e.contains("`devsandbox rebuild web`"), "{e}");
        assert!(check_start(Some(Isolation::Gvisor), || bail!("no such container"), "web").is_err());
    }

    #[test]
    fn a_privileged_feature_is_refused_by_name_only_when_isolated() {
        let runsc = strings(&["--runtime", "runsc"]);
        let dind = strings(&["ghcr.io/devcontainers/features/docker-in-docker:2"]);
        let e = refuse_privileged(&runsc, &dind).unwrap_err().to_string();
        assert!(e.contains(&dind[0]) && e.contains("`isolation = \"gvisor\"`"), "{e}");
        assert!(refuse_privileged(&runsc, &[]).is_ok());
        assert!(refuse_privileged(&[], &dind).is_ok());
    }

    #[test]
    fn an_isolated_container_gets_every_network_at_create() {
        let nets = strings(&["global", "own"]);
        assert_eq!(network_args(backend(), &strings(&["--runtime", "runsc"]), &nets), ["--network", "global", "--network", "own"]);
        assert!(network_args(backend(), &strings(&["--runtime", "runsc"]), &[]).is_empty());
        assert!(connect_networks(backend(), &strings(&["--runtime", "runsc"]), "no-such-container", &nets).is_ok());
    }
}
