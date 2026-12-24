//! The run's GPU flags from `hostRequirements.gpu`, a sandbox's or a
//! service's (docs/architecture/instances/lifecycle.md, *GPUs*;
//! docs/architecture/instances/services.md).

use std::path::Path;

use anyhow::{bail, Result};

use crate::config::{Config, GpuNeed, HostRequirements, SandboxProperties};
use crate::runtime::gpu::GpuSupport;
use crate::runtime::Backend;
use crate::worker_policy::Refusal;

const OPTIONAL_HINT: &str = "set `hostRequirements.gpu = \"optional\"` to run without one";

pub(crate) fn gpu_decision(
    need: Option<GpuNeed>,
    support: impl FnOnce() -> Result<GpuSupport>,
    allowed: bool,
    service: Option<&str>,
) -> Result<(Vec<String>, Vec<String>)> {
    let Some(need) = need else { return Ok((Vec::new(), Vec::new())) };
    let owner = service.map(|s| format!("service `{s}`: ")).unwrap_or_default();
    let why = if !allowed {
        Refusal::new("GPUs", "gpus = true").to_string()
    } else {
        match support() {
            Ok(GpuSupport::None(reason)) => reason,
            Ok(usable) => return Ok((usable.run_args(), Vec::new())),
            Err(e) => format!("cannot tell whether the runtime has GPUs: {e:#}"),
        }
    };
    match need {
        GpuNeed::Required => {
            bail!("{owner}`hostRequirements.gpu` asks for a GPU and none is usable: {why}; {OPTIONAL_HINT}")
        }
        GpuNeed::Optional => {
            let warning = format!("{owner}no GPU, running without one (`hostRequirements.gpu` is optional): {why}");
            Ok((Vec::new(), vec![warning]))
        }
    }
}

pub(crate) fn check_gpus(rt: &dyn Backend, dir: &Path, config: &Config, props: &SandboxProperties) -> Result<()> {
    let needing = required(config, props)?;
    if needing.is_empty() {
        return Ok(());
    }
    let allowed = crate::worker_policy::Policy::for_dir(dir)?.is_none_or(|p| p.allow.gpus);
    needing.into_iter().try_for_each(|service| {
        gpu_decision(Some(GpuNeed::Required), || rt.gpu_support(None), allowed, service).map(drop)
    })
}

fn required<'a>(config: &Config, props: &'a SandboxProperties) -> Result<Vec<Option<&'a str>>> {
    let requires = |h: &Option<HostRequirements>| h.as_ref().and_then(|h| h.gpu_need()) == Some(GpuNeed::Required);
    let mut out: Vec<Option<&str>> = Vec::new();
    if requires(&props.host_requirements) {
        out.push(None);
    }
    for name in props.services.iter().flatten() {
        if requires(&config.resolve_service(name)?.spec.host_requirements) {
            out.push(Some(name));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> Result<GpuSupport> {
        Ok(GpuSupport::None("docker has no `nvidia` runtime".into()))
    }

    fn failed() -> Result<GpuSupport> {
        anyhow::bail!("docker info: connection refused")
    }

    #[test]
    fn a_move_checks_the_required_gpus_of_the_sandbox_and_its_services() {
        let needing = |sandbox: &str| {
            let config = Config::parse(&format!(
                "[services.gpu]\nimage = \"i\"\nhostRequirements.gpu = true\n[services.opt]\nimage = \"i\"\n\
                 hostRequirements.gpu = \"optional\"\n[sandbox.s]\nimage = \"i\"\nfolder = \".\"\n{sandbox}\n"
            ))
            .unwrap();
            let props = config.resolve_sandbox("s").unwrap().properties;
            required(&config, &props).unwrap().into_iter().map(|s| s.map(str::to_string)).collect::<Vec<_>>()
        };
        assert!(needing("").is_empty());
        assert!(needing("hostRequirements.gpu = \"optional\"\nservices = [\"opt\"]").is_empty(), "it runs without one");
        assert_eq!(needing("hostRequirements.gpu = true\nservices = [\"opt\", \"gpu\"]"), [None, Some("gpu".to_string())]);
    }

    #[test]
    fn no_need_asks_nothing() {
        let unasked = || -> Result<GpuSupport> { panic!("detection ran with no GPU asked for") };
        for allowed in [true, false] {
            assert_eq!(gpu_decision(None, unasked, allowed, None).unwrap(), (vec![], vec![]));
        }
    }

    #[test]
    fn usable_gives_the_runtimes_flags() {
        for need in [GpuNeed::Required, GpuNeed::Optional] {
            let (flags, warnings) = gpu_decision(Some(need), || Ok(GpuSupport::Gpus), true, None).unwrap();
            assert_eq!((flags, warnings), (vec!["--gpus".to_string(), "all".into()], vec![]));
            let (flags, _) = gpu_decision(Some(need), || Ok(GpuSupport::Cdi), true, Some("db")).unwrap();
            assert_eq!(flags, ["--device", "nvidia.com/gpu=all"]);
        }
    }

    #[test]
    fn required_refuses_naming_why() {
        let err = |support: fn() -> Result<GpuSupport>, allowed| {
            format!("{:#}", gpu_decision(Some(GpuNeed::Required), support, allowed, None).unwrap_err())
        };
        let e = err(none, true);
        assert!(e.contains("docker has no `nvidia` runtime") && e.contains("\"optional\""), "{e}");
        let e = err(failed, true);
        assert!(e.contains("connection refused") && e.contains("\"optional\""), "{e}");
        let e = err(|| panic!("detection ran under a refusing policy"), false);
        assert!(e.contains("worker policy") && e.contains("gpus = true") && e.contains("\"optional\""), "{e}");
        assert!(!e.contains("service"), "{e}");
    }

    #[test]
    fn a_service_is_named() {
        let e = gpu_decision(Some(GpuNeed::Required), none, true, Some("db")).unwrap_err().to_string();
        assert!(e.starts_with("service `db`: `hostRequirements.gpu`") && e.contains("\"optional\""), "{e}");
        let (flags, warnings) = gpu_decision(Some(GpuNeed::Optional), none, true, Some("db")).unwrap();
        assert!(flags.is_empty());
        assert!(warnings.len() == 1 && warnings[0].starts_with("service `db`: no GPU"), "{warnings:?}");
    }

    #[test]
    fn optional_warns_once_and_runs_without() {
        for (support, allowed, want) in [
            (none as fn() -> Result<GpuSupport>, true, "docker has no `nvidia` runtime"),
            (failed, true, "connection refused"),
            (|| Ok(GpuSupport::Gpus), false, "gpus = true"),
        ] {
            let (flags, warnings) = gpu_decision(Some(GpuNeed::Optional), support, allowed, None).unwrap();
            assert!(flags.is_empty(), "{want}");
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains(want), "{warnings:?}");
        }
    }
}
