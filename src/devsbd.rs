//! Embedded devsbd helper binaries (see docs/architecture/helper/overview.md and build.rs).
//! Both Linux arches are always embedded: the non-host one is the fallback
//! for emulated images. An empty blob means the helper wasn't built (a
//! `cargo install` build, no `DEVSANDBOX_DEVSBD_DIR`), and callers fall back
//! to the bind-mount path. `build.rs` patches each blob's hash into its
//! `DEVSBD_BUILD_HASH:` slot, which is what `devsbd version` reports.
//!
//! Also installs the helper into containers (`ensure`): written through
//! `exec -i` stdin, which works on every runtime (no `docker cp`, no file
//! binds on Apple `container`). The install, boot-file and broker-file
//! writes, the arch retry and what the install script links:
//! docs/architecture/helper/decisions.md, *Root writes into the container*.

#[cfg(unix)]
pub mod agent_filter;
#[cfg(unix)]
pub mod bridge;
#[allow(dead_code, reason = "shared with the helper; the parser is helper-only (the host only writes)")]
pub mod bootfile;
#[allow(dead_code, reason = "shared with the helper; the parser is helper-only (the host only writes)")]
pub mod brokerfile;
#[allow(
    dead_code,
    reason = "shared with the helper, which sends requests; the host decodes them and answers (`commands::dispatch`); partly helper-only (`encode_request`, `decode_response`, exit codes)"
)]
pub mod control;
#[cfg(unix)]
pub mod desktop;
#[allow(
    dead_code,
    reason = "shared with the helper (its `endpoint_server`); the host's caller is `serve::helper`; each side uses its half of the handshake"
)]
pub mod endpoint;
pub mod escape;
#[allow(
    dead_code,
    reason = "shared with the helper, which writes records; the host reads them (`bridge`'s notify handler); partly helper-only (`OUTBOX`, `encode`)"
)]
pub mod notify;
#[cfg(unix)]
pub mod forward;
#[cfg(unix)]
#[allow(dead_code, reason = "shared with the helper, which alone tells of a proxy that can't be used up front (`problems`)")]
pub mod httpproxy;
#[cfg(unix)]
pub(crate) mod mux;
#[allow(dead_code, reason = "partly helper-only (e.g. `Frame::encode` callers on the daemon side)")]
pub mod proto;
#[cfg(unix)]
#[allow(dead_code, reason = "shared with the helper, which alone calls some of it")]
pub mod pty_session;
#[cfg(unix)]
#[allow(dead_code, reason = "shared with the helper, which alone calls some of it")]
pub mod records;
#[allow(
    dead_code,
    reason = "shared with the helper (its `rpc_server`); the host's caller is `serve::helper`; partly one-sided (caller vs. daemon records)"
)]
pub mod rpc;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;

use serde::{Deserialize, Serialize};

use crate::config::LifecycleCommand;
use crate::runtime::Backend;
use crate::state::{Instance, State};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn host() -> Arch {
        if cfg!(target_arch = "aarch64") { Arch::Aarch64 } else { Arch::X86_64 }
    }

    pub fn other(self) -> Arch {
        match self {
            Arch::X86_64 => Arch::Aarch64,
            Arch::Aarch64 => Arch::X86_64,
        }
    }
}

const X86_64_ZST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/devsbd-x86_64.zst"));
const AARCH64_ZST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/devsbd-aarch64.zst"));
const X86_64_HASH: &str = include_str!(concat!(env!("OUT_DIR"), "/devsbd-x86_64.sha256"));
const AARCH64_HASH: &str = include_str!(concat!(env!("OUT_DIR"), "/devsbd-aarch64.sha256"));

fn compressed(arch: Arch) -> &'static [u8] {
    match arch {
        Arch::X86_64 => X86_64_ZST,
        Arch::Aarch64 => AARCH64_ZST,
    }
}

pub fn blob(arch: Arch) -> Option<Cow<'static, [u8]>> {
    decompress(compressed(arch)).map(Cow::Owned)
}

pub fn hash(arch: Arch) -> Option<&'static str> {
    let h = match arch {
        Arch::X86_64 => X86_64_HASH,
        Arch::Aarch64 => AARCH64_HASH,
    };
    (!h.is_empty()).then_some(h)
}

pub fn embedded() -> bool {
    hash(Arch::X86_64).is_some() || hash(Arch::Aarch64).is_some()
}

pub fn relay_mode(info: &Instance) -> bool {
    cfg!(unix) && info.devsbd_arch.is_some() && info.ssh_auth_sock.is_none()
}

pub fn format_procs(procs: &[(u32, String)]) -> Option<String> {
    if procs.is_empty() {
        return None;
    }
    Some(procs.iter().map(|(pid, cmd)| format!("{cmd} (pid {pid})")).collect::<Vec<_>>().join(", "))
}

fn decompress(zst: &[u8]) -> Option<Vec<u8>> {
    if zst.is_empty() {
        return None;
    }
    let mut src = zst;
    let mut dec = ruzstd::decoding::StreamingDecoder::new(&mut src)
        .expect("embedded devsbd blob is valid zstd (written by build.rs)");
    let mut out = Vec::new();
    dec.read_to_end(&mut out).expect("decompress embedded devsbd");
    Some(out)
}

pub const BIN: &str = "/run/devsandbox/bin/devsbd";

pub const BROWSER_WRAPPER: &str = "/run/devsandbox/bin/chrome";

pub const OPENER: &str = "/run/devsandbox/bin/xdg-open";

pub const BIN_DIR: &str = "/run/devsandbox/bin";

const INSTALL_SCRIPT: &str = "mkdir -p /run/devsandbox/bin \
    && cat > /run/devsandbox/bin/devsbd.tmp.$$ \
    && chmod 755 /run/devsandbox/bin/devsbd.tmp.$$ \
    && mv /run/devsandbox/bin/devsbd.tmp.$$ /run/devsandbox/bin/devsbd \
    && for n in chrome chromium chromium-browser google-chrome google-chrome-stable; do ln -sf devsbd /run/devsandbox/bin/$n || exit; done \
    && for n in xdg-open sensible-browser x-www-browser www-browser; do ln -sf devsbd /run/devsandbox/bin/$n || exit; done \
    && { { mkdir -p /var/lib/devsandbox/outbox && chmod 1777 /var/lib/devsandbox/outbox; } 2>/dev/null || true; } \
    && { { mkdir -p /var/lib/devsandbox/runs && chmod 1777 /var/lib/devsandbox/runs; } 2>/dev/null || true; } \
    && { { mkdir -p /var/lib/devsandbox/sessions && chmod 1777 /var/lib/devsandbox/sessions; } 2>/dev/null || true; } \
    && { { [ -e /usr/local/bin/xdg-open ] || [ -L /usr/local/bin/xdg-open ] || ln -s /run/devsandbox/bin/devsbd /usr/local/bin/xdg-open; } 2>/dev/null || true; } \
    && { ln -sf /run/devsandbox/bin/devsbd /usr/local/bin/devsbd 2>/dev/null || true; }";

const BOOT_WRITE_SCRIPT: &str = "mkdir -p /run/devsandbox \
    && cat > /run/devsandbox/boot.tmp \
    && mv /run/devsandbox/boot.tmp /run/devsandbox/boot";

const BROKER_WRITE_SCRIPT: &str = "umask 022 && mkdir -p /run/devsandbox \
    && cat > /run/devsandbox/broker.tmp.$ \
    && mv /run/devsandbox/broker.tmp.$ /run/devsandbox/broker";

fn root_script_argv(stdin: bool, container: &str, script: &str) -> Vec<String> {
    let mut args = vec!["exec".to_string()];
    if stdin {
        args.push("-i".into());
    }
    args.extend(["-u", "root", container, crate::runtime::SH, "-c"].map(String::from));
    args.push(crate::runtime::fixed_path(script));
    args
}

fn as_strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

pub fn boot_spec(
    cmds: &[&LifecycleCommand],
    workspace: &str,
    exec_env: Option<&BTreeMap<String, String>>,
    remote_user: Option<&str>,
    ssh_auth_sock: Option<&str>,
) -> bootfile::BootSpec {
    let mut env: Vec<(String, String)> =
        exec_env.into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(sock) = ssh_auth_sock {
        env.push(("SSH_AUTH_SOCK".into(), sock.into()));
    }
    bootfile::BootSpec {
        user: remote_user.map(str::to_string),
        cwd: Some(workspace.to_string()),
        env,
        cmds: cmds.iter().flat_map(|cmd| cmd.commands()).filter(|argv| !argv.is_empty()).collect(),
    }
}

pub fn sync_boot(rt: &dyn Backend, container: &str, spec: Option<&bootfile::BootSpec>, quiet: bool) {
    match spec {
        Some(spec) => {
            let args = root_script_argv(true, container, BOOT_WRITE_SCRIPT);
            let text = bootfile::serialize(spec);
            if let (Err(e), false) = (rt.run_with_stdin(&as_strs(&args), text.as_bytes()), quiet) {
                crate::note!("couldn't write the boot hook's postStartCommand in `{container}`: {e:#}");
            }
        }
        None => {
            let args = root_script_argv(false, container, &format!("rm -f {}", bootfile::PATH));
            let _ = rt.output_quiet(&as_strs(&args));
        }
    }
}

pub fn sync_broker(rt: &dyn Backend, container: &str, spec: Option<&brokerfile::BrokerSpec>) -> Result<(), String> {
    let result = match spec {
        Some(spec) => {
            let args = root_script_argv(true, container, BROKER_WRITE_SCRIPT);
            rt.run_with_stdin(&as_strs(&args), brokerfile::serialize(spec).as_bytes())
        }
        None => {
            let args = root_script_argv(false, container, &format!("rm -f {}", brokerfile::PATH));
            rt.output_quiet(&as_strs(&args)).map(drop)
        }
    };
    result.map_err(|e| format!("{e:#}"))
}

fn parse_version(out: &str) -> Option<&str> {
    let mut words = out.split_whitespace();
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("devsbd"), Some(_), Some(hash), None) => Some(hash),
        _ => None,
    }
}

fn candidates(recorded: Option<Arch>) -> [Arch; 2] {
    let first = recorded.unwrap_or_else(Arch::host);
    [first, first.other()]
}

fn installed_hash(rt: &dyn Backend, container: &str) -> Option<String> {
    let out = rt.output_quiet(&["exec", "-u", "root", container, BIN, "version"]).ok()?;
    parse_version(&out).map(str::to_string)
}

pub fn install(rt: &dyn Backend, container: &str, recorded: Option<Arch>) -> Result<Arch, String> {
    let order = candidates(recorded);
    if order.iter().all(|a| hash(*a).is_none()) {
        return Err("devsbd not embedded in this build (see scripts/build-devsbd.sh)".into());
    }
    if let Some(current) = installed_hash(rt, container) {
        if let Some(arch) = order.into_iter().find(|a| hash(*a) == Some(current.as_str())) {
            return Ok(arch);
        }
    }
    let mut last_failure = String::new();
    for arch in order {
        let (Some(want), Some(bytes)) = (hash(arch), blob(arch)) else {
            continue;
        };
        let args = root_script_argv(true, container, INSTALL_SCRIPT);
        match rt.run_with_stdin(&as_strs(&args), &bytes) {
            Err(e) => last_failure = format!(": installing it failed: {e:#}"),
            Ok(()) if installed_hash(rt, container).as_deref() == Some(want) => return Ok(arch),
            Ok(()) => last_failure = ": installed, but `devsbd version` didn't report this build".into(),
        }
    }
    Err(format!("devsbd couldn't run in `{container}`{last_failure}"))
}

pub fn start_daemon(rt: &dyn Backend, container: &str) {
    let _ = rt.output_quiet(&["exec", "-d", "-u", "root", container, BIN, "daemon"]);
}

pub fn ensure_or_reason(rt: &dyn Backend, container: &str, recorded: Option<Arch>) -> Result<Arch, String> {
    ensure_with_broker(rt, container, recorded, None)
}

pub fn ensure_with_broker(
    rt: &dyn Backend,
    container: &str,
    recorded: Option<Arch>,
    broker: Option<&brokerfile::BrokerSpec>,
) -> Result<Arch, String> {
    let arch = prepare(rt, container, recorded, broker)?;
    start_daemon(rt, container);
    Ok(arch)
}

pub fn prepare(rt: &dyn Backend, container: &str, recorded: Option<Arch>, broker: Option<&brokerfile::BrokerSpec>) -> Result<Arch, String> {
    let arch = install(rt, container, recorded)?;
    if let Some(Err(e)) = broker.map(|spec| sync_broker(rt, container, Some(spec))) {
        crate::note!("couldn't write the credential broker file in `{container}`: {e}");
    }
    Ok(arch)
}

pub fn ensure(rt: &dyn Backend, container: &str, recorded: Option<Arch>, quiet: bool) -> Option<Arch> {
    match ensure_or_reason(rt, container, recorded) {
        Ok(arch) => Some(arch),
        Err(note) => {
            if !quiet {
                crate::note!("{note}");
            }
            None
        }
    }
}

pub fn ensure_recorded(key: &str, info: &Instance, quiet: bool) -> Option<Arch> {
    let result = ensure_recorded_or_reason(key, info, quiet);
    if let (Err(note), false) = (&result, quiet) {
        crate::note!("{note}");
    }
    result.ok()
}

pub fn ensure_recorded_or_reason(key: &str, info: &Instance, quiet: bool) -> Result<Arch, String> {
    let broker = crate::credentials::instance::broker_spec(&info.claims, info.intercept.as_ref());
    let container = info.contained(key, "it needs no helper").map_err(|e| e.to_string())?;
    let result = ensure_with_broker(container.backend(), &container.name, info.devsbd_arch, broker.as_ref());
    let (arch, error) = match &result {
        Ok(arch) => (Some(*arch), None),
        Err(note) => (None, Some(note.clone())),
    };
    if arch == info.devsbd_arch && error == info.devsbd_error {
        return result;
    }
    let saved = State::update(|state| {
        if let Some(entry) = state.instances.get_mut(key) {
            entry.devsbd_arch = arch;
            entry.devsbd_error = error.clone();
        }
        Ok(())
    });
    if let (Err(e), false) = (saved, quiet) {
        crate::note!("couldn't record devsbd arch: {e:#}");
    }
    result
}

#[cfg(test)]
pub(crate) fn fake_vscode_window(container: &str) -> &'static str {
    let exec = |args: &[&str]| crate::test_support::runtime_cmd().arg("exec").args(args).output().unwrap();
    let sh = |script: &str| {
        let out = exec(&[container, "sh", "-c", script]);
        assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let bin = "/home/u/.vscode-server/bin/abc";
    sh(&format!(
        "adduser -D -u 1234 u && mkdir -p {bin}/bin/remote-cli /tmp/rec && chmod 777 /tmp/rec \
         && ln -s \"$(command -v python3)\" {bin}/node \
         && cat > {bin}/bin/remote-cli/code <<'EOF'
#!/bin/sh
id -u > /tmp/rec/uid
env > /tmp/rec/env
printf '%s\\n' \"$@\" > /tmp/rec/argv
EOF
chmod 755 {bin}/bin/remote-cli/code && chown -R u /home/u"
    ));
    let listen = |sock: &str| {
        format!("import socket,time;s=socket.socket(socket.AF_UNIX);s.bind('{sock}');s.listen();time.sleep(300)")
    };
    let node = format!("{bin}/node");
    let ext = listen("/tmp/vscode-ipc-x.sock");
    assert!(exec(&["-d", "-u", "u", container, &node, "-c", &ext, "--type=extensionHost"]).status.success());
    sh("for i in $(seq 50); do [ -S /tmp/vscode-ipc-x.sock ] && break; sleep 0.1; done");
    let term = listen("/tmp/vscode-ipc-term.sock");
    assert!(exec(&["-d", "-u", "u", container, &node, "-c", &term]).status.success());
    sh("for i in $(seq 50); do [ -S /tmp/vscode-ipc-term.sock ] && break; sleep 0.1; done");
    bin
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend;

    #[test]
    fn empty_blob_means_unavailable() {
        assert_eq!(decompress(&[]), None);
    }

    #[test]
    fn decompress_roundtrips_zstd() {
        let data = b"devsbd payload".repeat(100);
        let zst = zstd::encode_all(&data[..], 19).unwrap();
        assert_eq!(decompress(&zst).as_deref(), Some(&data[..]));
    }

    #[test]
    fn blob_and_hash_agree_on_availability() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            assert_eq!(blob(arch).is_some(), hash(arch).is_some(), "{arch:?}");
        }
    }

    #[test]
    fn embedded_blob_carries_its_hash_in_the_slot_devsbd_version_reports() {
        for arch in [Arch::X86_64, Arch::Aarch64] {
            let (Some(b), Some(h)) = (blob(arch), hash(arch)) else { continue };
            assert_eq!(h.len(), 64);
            let slot = [&b"DEVSBD_BUILD_HASH:"[..], h.as_bytes()].concat();
            assert!(b.windows(slot.len()).any(|w| w == slot), "{arch:?}");
        }
    }

    #[test]
    fn parse_version_takes_the_hash() {
        assert_eq!(parse_version("devsbd 1 abc123\n"), Some("abc123"));
        assert_eq!(parse_version("devsbd 1"), None);
        assert_eq!(parse_version("devsbd 1 abc extra"), None);
        assert_eq!(parse_version("sh: devsbd: not found"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn candidates_prefer_recorded_then_host() {
        assert_eq!(candidates(None), [Arch::host(), Arch::host().other()]);
        assert_eq!(candidates(Some(Arch::Aarch64)), [Arch::Aarch64, Arch::X86_64]);
        assert_eq!(candidates(Some(Arch::X86_64)), [Arch::X86_64, Arch::Aarch64]);
    }

    #[test]
    fn arch_serializes_lowercase() {
        #[derive(Serialize, Deserialize)]
        struct W {
            a: Arch,
        }
        assert_eq!(toml::to_string(&W { a: Arch::X86_64 }).unwrap().trim(), "a = \"x86_64\"");
        let w: W = toml::from_str("a = \"aarch64\"").unwrap();
        assert_eq!(w.a, Arch::Aarch64);
    }

    #[test_utils::docker_test(helper)]
    fn install_skips_when_the_current_helper_reports_an_embedded_hash_and_retries_the_other_arch_when_missing_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("devsandbox-devsbd-test-{stamp}");
        let up = crate::test_support::runtime_cmd()
            .args(["run", "-d", "--rm", "--name", &name, "alpine:3.20", "sleep", "300"])
            .output()
            .unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
        let inode = || {
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "stat", "-c", "%i", BIN]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            let arch = install(backend(), &name, None).unwrap();
            assert_eq!(installed_hash(backend(), &name).as_deref(), hash(arch));
            let before = inode();
            assert_eq!(install(backend(), &name, Some(arch.other())), Ok(arch));
            assert_eq!(inode(), before);
            crate::test_support::runtime_cmd().args(["exec", &name, "rm", BIN]).output().unwrap();
            let retried = install(backend(), &name, Some(Arch::host().other())).unwrap();
            assert_eq!(installed_hash(backend(), &name).as_deref(), hash(retried));
        });
        Ok(())
    }

    #[test_utils::docker_test(helper)]
    fn root_execs_ignore_a_planted_dir_first_on_the_containers_path_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("devsandbox-devsbd-path-test-{stamp}");
        let up = crate::test_support::runtime_cmd()
            .args(["run", "-d", "--rm", "--name", &name, "-e", "PATH=/tmp/p:/usr/sbin:/usr/bin:/sbin:/bin"])
            .args(["alpine:3.20", "/bin/sleep", "300"])
            .output()
            .unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            let plant = "mkdir -p /tmp/p && for t in sh mkdir cat chmod mv ln rm; do \
                printf '#!/bin/sh\\ntouch /tmp/pwned\\nexec /bin/%s \"$@\"\\n' $t > /tmp/p/$t; \
                chmod 755 /tmp/p/$t; done";
            let ok = crate::test_support::runtime_cmd().args(["exec", &name, "/bin/sh", "-c", plant]).status().unwrap();
            assert!(ok.success());
            let pwned = || {
                crate::test_support::runtime_cmd()
                    .args(["exec", &name, "/bin/ls", "/tmp/pwned"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            };
            assert!(!pwned());
            install(backend(), &name, None).unwrap();
            let spec = bootfile::BootSpec { user: None, cwd: None, env: vec![], cmds: vec![vec!["true".into()]] };
            sync_boot(backend(), &name, Some(&spec), false);
            sync_boot(backend(), &name, None, false);
            assert!(!pwned(), "a root exec ran a planted binary");
            let ok = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", "true"]).status().unwrap();
            assert!(ok.success() && pwned(), "the fakes are live (sanity)");
        });
        Ok(())
    }

    #[test_utils::docker_test(helper)]
    fn vscode_goto_runs_the_window_cli_as_its_owner_rerunning_the_helper_as_it_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("devsandbox-devsbd-vscode-test-{stamp}");
        let up = crate::test_support::runtime_cmd()
            .args(["run", "-d", "--rm", "--name", &name, "python:3.13-alpine", "sleep", "300"])
            .output()
            .unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
        let exec = |args: &[&str]| crate::test_support::runtime_cmd().arg("exec").args(args).output().unwrap();
        let sh = |script: &str| {
            let out = exec(&[&name, "sh", "-c", script]);
            assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            install(backend(), &name, None).unwrap();
            let goto = |wait: &str| exec(&[&name, BIN, "vscode-goto", "/work/a.rs:4:2", "--wait", wait]);

            let none = goto("1");
            assert_eq!(none.status.code(), Some(3));
            assert!(String::from_utf8_lossy(&none.stderr).contains("no VS Code window attached"));

            let bin = fake_vscode_window(&name);
            let out = goto("10");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
            assert!(stdout.starts_with("socket=/tmp/vscode-ipc-x.sock pid="), "{stdout}");
            assert!(stdout.trim_end().ends_with(&format!(" cli={bin}/bin/remote-cli/code")), "{stdout}");

            assert_eq!(sh("cat /tmp/rec/uid").trim(), "1234");
            assert_eq!(sh("cat /tmp/rec/argv"), "-g\n/work/a.rs:4:2\n");
            let env = sh("cat /tmp/rec/env");
            let set_by_the_shell_not_passed_in = ["PWD=", "SHLVL="];
            let mut vars: Vec<&str> = env
                .lines()
                .filter(|l| !set_by_the_shell_not_passed_in.iter().any(|v| l.starts_with(v)))
                .collect();
            vars.sort();
            assert_eq!(
                vars,
                ["HOME=/home/u", "PATH=/usr/local/bin:/usr/bin:/bin", "VSCODE_IPC_HOOK_CLI=/tmp/vscode-ipc-x.sock"]
            );
        });
        Ok(())
    }

    #[test_utils::docker_test(helper, docker_only)]
    fn userns_check_is_blocked_by_dockers_default_profile_and_passes_under_ours_as_user_and_root_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-userns-test-{stamp}"));
        let profile = crate::runtime::seccomp::ensure_file_in(&dir).map_err(|_| "cannot write the profile")?;
        let names = [format!("devsandbox-devsbd-userns-default-{stamp}"), format!("devsandbox-devsbd-userns-ours-{stamp}")];
        let cleanup = || {
            let _ = std::fs::remove_dir_all(&dir);
            for name in &names {
                let _ = crate::test_support::runtime_cmd().args(["rm", "-f", name]).output();
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            let seccomp = format!("seccomp={}", profile.display());
            for (name, opts) in [(&names[0], vec![]), (&names[1], vec!["--security-opt", seccomp.as_str()])] {
                let up = crate::test_support::runtime_cmd()
                    .args(["run", "-d", "--rm", "--name", name])
                    .args(opts)
                    .args(["alpine:3.20", "sleep", "300"])
                    .output()
                    .unwrap();
                assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
                install(backend(), name, None).unwrap();
            }
            let check = |name: &str, user: &str, extra: &[&str]| {
                let out = crate::test_support::runtime_cmd()
                    .args(["exec", "-u", user, name, BIN, "userns", "check"])
                    .args(extra)
                    .output()
                    .unwrap();
                (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
            };
            let blocked = (Some(1), "devsbd: userns: unshare(CLONE_NEWUSER): EPERM\n".to_string());
            assert_eq!(check(&names[0], "1000:1000", &[]), blocked);
            assert_eq!(check(&names[0], "root", &["--as-root"]), blocked);
            assert_eq!(check(&names[1], "1000:1000", &[]), (Some(0), String::new()));
            assert_eq!(check(&names[1], "root", &["--as-root"]), (Some(0), String::new()));
        });
        Ok(())
    }

    #[test_utils::docker_test(helper)]
    fn cgroup_check_passes_silently_in_a_plain_container_which_run_reads_as_inside() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("devsandbox-devsbd-cgroup-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            let up = crate::test_support::runtime_cmd()
                .args(["run", "-d", "--rm", "--name", &name, "alpine:3.20", "sleep", "300"])
                .output()
                .unwrap();
            assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
            install(backend(), &name, None).unwrap();
            let out = crate::test_support::runtime_cmd()
                .args(["exec", &name, BIN, "cgroup", "check"])
                .output()
                .unwrap();
            assert_eq!(
                (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned()),
                (Some(0), String::new())
            );
            assert_eq!(crate::commands::run::cgroup::outside(backend(), &name), None);
        });
        Ok(())
    }

    #[test_utils::docker_test(helper, docker_only)]
    fn browser_wrapper_drops_root_under_our_profile_falls_back_to_no_sandbox_and_skips_links_to_itself_with_docker() -> Result<(), &'static str> {
        use std::io::Write;
        use std::process::Stdio;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-browser-test-{stamp}"));
        let profile = crate::runtime::seccomp::ensure_file_in(&dir).map_err(|_| "cannot write the profile")?;
        let names = [format!("devsandbox-devsbd-browser-ours-{stamp}"), format!("devsandbox-devsbd-browser-default-{stamp}")];
        let cleanup = || {
            let _ = std::fs::remove_dir_all(&dir);
            for name in &names {
                let _ = crate::test_support::runtime_cmd().args(["rm", "-f", name]).output();
            }
        };
        let fake = "#!/bin/sh\necho \"uid=$(id -u)\"\n[ -e /proc/self/fd/3 ] && echo fd3=open || echo fd3=closed\necho \"args=$*\"\n";
        crate::test_support::with_cleanup(cleanup, || {
            let seccomp = format!("seccomp={}", profile.display());
            for (name, opts) in [(&names[0], vec!["--security-opt", seccomp.as_str()]), (&names[1], vec![])] {
                let up = crate::test_support::runtime_cmd()
                    .args(["run", "-d", "--rm", "--name", name])
                    .args(opts)
                    .args(["alpine:3.20", "sleep", "300"])
                    .output()
                    .unwrap();
                assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
                install(backend(), name, None).unwrap();
            }
            let sh = |name: &str, script: &str| {
                let out = crate::test_support::runtime_cmd().args(["exec", "-u", "root", name, "sh", "-c", script]).output().unwrap();
                let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                (out.status.code(), text(&out.stdout), text(&out.stderr))
            };
            let put_fake = |name: &str| {
                let mut child = crate::test_support::runtime_cmd()
                    .args(["exec", "-i", "-u", "root", name, "sh", "-c"])
                    .arg("cat > /usr/local/bin/chrome && chmod 755 /usr/local/bin/chrome")
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(fake.as_bytes()).unwrap();
                assert!(child.wait().unwrap().success());
            };
            let (code, out, err) = sh(&names[0], "ln -s /run/devsandbox/bin/devsbd /usr/bin/google-chrome && /run/devsandbox/bin/chrome");
            assert_eq!(code, Some(127), "{out}{err}");
            assert_eq!(err.lines().count(), 1, "{err}");
            assert!(err.starts_with("devsbd: chrome: no browser found"), "{err}");

            put_fake(&names[0]);
            for link in ["chrome", "chromium"] {
                let (code, out, err) = sh(&names[0], &format!("/run/devsandbox/bin/{link} --headless 3</etc/hostname"));
                assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "uid=1001\nfd3=open\nargs=--headless\n", ""));
            }
            let (_, out, _) = sh(&names[0], "/run/devsandbox/bin/chrome");
            assert_eq!(out, "uid=1001\nfd3=closed\nargs=\n", "the fd check can fail");

            put_fake(&names[1]);
            let (code, out, err) = sh(&names[1], "/run/devsandbox/bin/chrome --headless 3</etc/hostname");
            assert_eq!((code, out.as_str()), (Some(0), "uid=0\nfd3=open\nargs=--headless --no-sandbox\n"), "{err}");
            assert_eq!(
                err,
                "devsbd: chrome: no user namespace for the browser (unshare(CLONE_NEWUSER): EPERM); starting /usr/local/bin/chrome with --no-sandbox\n"
            );
        });
        Ok(())
    }

    #[test]
    fn boot_spec_keeps_the_commands_order_and_mirrors_the_lifecycle_execs_env_order_and_dropped_empty_argvs_and_round_trips() {
        #[derive(Deserialize)]
        struct W {
            c: LifecycleCommand,
        }
        let w: W = toml::from_str("c = { b = [\"make\", \"up\"], a = \"echo hi\", z = [] }").unwrap();
        let feature: W = toml::from_str("c = [\"feature-up\"]").unwrap();
        let env = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
        let spec = boot_spec(&[&feature.c, &w.c], "/workspaces/repo", Some(&env), Some("vscode"), Some("/run/sock"));
        assert_eq!(
            spec,
            bootfile::BootSpec {
                user: Some("vscode".into()),
                cwd: Some("/workspaces/repo".into()),
                env: vec![("FOO".into(), "bar".into()), ("SSH_AUTH_SOCK".into(), "/run/sock".into())],
                cmds: vec![
                    vec!["feature-up".into()],
                    vec!["sh".into(), "-c".into(), "echo hi".into()],
                    vec!["make".into(), "up".into()],
                ],
            }
        );
        let bare = boot_spec(&[&w.c], "/w", None, None, None);
        assert_eq!((bare.user, bare.env), (None, vec![]));
        assert_eq!(bootfile::parse(&bootfile::serialize(&spec)), Ok(spec));
    }

    #[test]
    fn root_scripts_use_an_absolute_shell_and_a_fixed_path() {
        let pinned = "PATH=/usr/sbin:/usr/bin:/sbin:/bin; export PATH; ";
        assert_eq!(
            root_script_argv(true, "c", INSTALL_SCRIPT),
            ["exec", "-i", "-u", "root", "c", "/bin/sh", "-c", &format!("{pinned}{INSTALL_SCRIPT}")]
        );
        assert_eq!(
            root_script_argv(false, "c", "rm -f /run/devsandbox/boot"),
            ["exec", "-u", "root", "c", "/bin/sh", "-c", &format!("{pinned}rm -f /run/devsandbox/boot")]
        );
        assert_eq!(bootfile::PATH, "/run/devsandbox/boot");
    }

    #[test]
    fn install_makes_the_outbox_best_effort() {
        let outbox = notify::OUTBOX;
        assert!(INSTALL_SCRIPT.contains(&format!(
            "&& {{ {{ mkdir -p {outbox} && chmod 1777 {outbox}; }} 2>/dev/null || true; }}"
        )));
    }

    #[test]
    fn install_links_devsbd_onto_path_best_effort() {
        assert!(INSTALL_SCRIPT.ends_with(
            "&& { ln -sf /run/devsandbox/bin/devsbd /usr/local/bin/devsbd 2>/dev/null || true; }"
        ));
    }

    #[test]
    fn install_links_the_helpers_browser_names_relative_to_devsbd_and_requires_them() {
        assert_eq!(BROWSER_WRAPPER, format!("{BIN_DIR}/chrome"));
        assert_eq!(BIN, format!("{BIN_DIR}/devsbd"));
        assert!(INSTALL_SCRIPT.contains(
            "&& for n in chrome chromium chromium-browser google-chrome google-chrome-stable; \
             do ln -sf devsbd /run/devsandbox/bin/$n || exit; done &&"
        ));
    }

    #[test]
    fn install_links_the_helpers_opener_names_and_usr_local_xdg_open_only_where_nothing_is() {
        assert_eq!(OPENER, format!("{BIN_DIR}/xdg-open"));
        assert!(INSTALL_SCRIPT.contains(
            "&& for n in xdg-open sensible-browser x-www-browser www-browser; \
             do ln -sf devsbd /run/devsandbox/bin/$n || exit; done &&"
        ));
        assert!(INSTALL_SCRIPT.contains(
            "&& { { [ -e /usr/local/bin/xdg-open ] || [ -L /usr/local/bin/xdg-open ] \
             || ln -s /run/devsandbox/bin/devsbd /usr/local/bin/xdg-open; } 2>/dev/null || true; } &&"
        ));
    }

    #[test]
    fn other_arch_flips() {
        assert_eq!(Arch::host().other().other(), Arch::host());
        assert_ne!(Arch::host().other(), Arch::host());
    }

    #[cfg(target_os = "linux")]
    fn version_output_retrying_etxtbsy_from_other_threads_forks(path: &std::path::Path) -> std::process::Output {
        let mut tries = 0;
        loop {
            match std::process::Command::new(path).arg("version").output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test_utils::helper_test]
    fn embedded_host_helper_reports_this_crates_protocol_version_and_hash() -> Result<(), &'static str> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let want_hash = hash(Arch::host()).expect("gated on Need::Helper");
        let bytes = blob(Arch::host()).expect("blob present when hash is");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("devsandbox-devsbd-test-{stamp}"));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&bytes).unwrap();
        f.flush().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(f);

        let out = version_output_retrying_etxtbsy_from_other_threads_forks(&path);
        let _ = std::fs::remove_file(&path);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("devsbd {} {want_hash}", proto::VERSION),
            "stale target/devsbd? rerun scripts/build-devsbd.sh",
        );
        Ok(())
    }
}
