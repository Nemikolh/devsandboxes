//! Embedded devsbd helper binaries (see docs/architecture/helper/overview.md and build.rs).
//! Both Linux arches are always embedded: the non-host one is the fallback
//! for emulated images. An empty blob means the helper wasn't built, and
//! callers fall back to the bind-mount path.
//!
//! Also installs the helper into containers (`ensure`): written through
//! `exec -i` stdin, which works on every runtime (no `docker cp`, no file
//! binds on Apple `container`).

#[cfg(unix)]
pub mod agent_filter;
#[cfg(unix)]
pub mod bridge;
// Shared with the helper; the parser is helper-only (the host only writes).
#[allow(dead_code)]
pub mod bootfile;
// Shared with the helper; the parser is helper-only (the host only writes).
#[allow(dead_code)]
pub mod brokerfile;
// Shared with the helper, which sends requests; the host decodes them and
// answers (`commands::dispatch`). Partly helper-only (`encode_request`,
// `decode_response`, exit codes).
#[allow(dead_code)]
pub mod control;
// Desktop delivery of container notifications, fed by `bridge`'s notify sink.
#[cfg(unix)]
pub mod desktop;
// Shared with the helper (its `endpoint_server`); the host's caller is
// `serve::helper`. Each side uses its half of the handshake.
#[allow(dead_code)]
pub mod endpoint;
mod escape;
// Shared with the helper, which writes records; the host reads them
// (`bridge`'s notify handler). Partly helper-only (`OUTBOX`, `encode`).
#[allow(dead_code)]
pub mod notify;
// The forwarder engine; the CLI (`devsandbox port`) drives its full public
// surface, the daemon's forwards registry (`serve::forwards`, behind the
// Ports tab) reuses it (docs/architecture/daemon/forwards.md).
#[cfg(unix)]
pub mod forward;
// Also carries the fleet's links (`serve::fleet::link`).
#[cfg(unix)]
pub(crate) mod mux;
// Partly helper-only (e.g. `Frame::encode` callers on the daemon side).
#[allow(dead_code)]
pub mod proto;
// Shared with the helper (its `rpc_server`); the host's caller is
// `serve::helper`. Partly one-sided (caller vs. daemon records).
#[allow(dead_code)]
pub mod rpc;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;

use serde::{Deserialize, Serialize};

use crate::config::LifecycleCommand;
use crate::runtime::backend;
use crate::state::{Instance, State};

/// Serialized as `x86_64` / `aarch64` in state.toml.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// Arch a local runtime runs natively (Windows x86_64 → linux x86_64,
    /// macOS arm64 → linux aarch64).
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

/// Decompressed helper for `arch`, or `None` when it wasn't embedded.
pub fn blob(arch: Arch) -> Option<Cow<'static, [u8]>> {
    decompress(compressed(arch)).map(Cow::Owned)
}

/// sha256 (hex) of the uncompressed helper, or `None` when not embedded.
pub fn hash(arch: Arch) -> Option<&'static str> {
    let h = match arch {
        Arch::X86_64 => X86_64_HASH,
        Arch::Aarch64 => AARCH64_HASH,
    };
    (!h.is_empty()).then_some(h)
}

/// Whether this build ships a helper for any arch. False for `cargo install`
/// builds (no `DEVSANDBOX_DEVSBD_DIR`): they keep the ssh-agent bind mount.
pub fn embedded() -> bool {
    hash(Arch::X86_64).is_some() || hash(Arch::Aarch64).is_some()
}

/// Whether `info`'s ssh-agent uses the relay (not the bind mount): the helper
/// runs in its container and no mount occupies the daemon's socket path. Not
/// cfg-gated so `exec_argv` can call it on every platform; the relay is
/// unix-only, so `false` off unix (`bridge` compiles only there). An instance
/// created with a mount keeps mount mode until recreated (`ssh_auth_sock` is
/// `Some`).
pub fn relay_mode(info: &Instance) -> bool {
    cfg!(unix) && info.devsbd_arch.is_some() && info.ssh_auth_sock.is_none()
}

/// Render a forward's listening processes for the UI: `node (pid 412)`,
/// several joined with `, `. Empty → `None` (nothing to show). Shared by both
/// lookups (the helper's `PortInfo`, the `lsof` fallback in `commands::port`)
/// so they read the same.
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

/// Install path inside the container. On docker `/run` is in the writable
/// layer, so the binary survives a restart (the daemon doesn't — the bridge
/// self-heals that); the reinstall on every `start` is for CLI upgrades and
/// images that mount a tmpfs at `/run`.
pub const BIN: &str = "/run/devsandbox/bin/devsbd";

/// The browser wrapper (`devsbd` as `chrome`, linked by `INSTALL_SCRIPT`).
pub const BROWSER_WRAPPER: &str = "/run/devsandbox/bin/chrome";

/// The opener (`devsbd` as `xdg-open`, linked by `INSTALL_SCRIPT`), what
/// the tool env's `BROWSER` points at.
pub const OPENER: &str = "/run/devsandbox/bin/xdg-open";

/// The dir of [`BIN`] and the wrapper's links, first on a root plan's `PATH`.
pub const BIN_DIR: &str = "/run/devsandbox/bin";

/// Write stdin to a temp file and rename, so a concurrent `devsbd version`
/// never sees a half-written binary; the temp name is per shell (`$$`), so
/// two installs at once (the daemon's and `start`'s) can't interleave their
/// writes into one file. The notify outbox (`notify::OUTBOX`), the
/// runs dir (`devsbd/src/runs.rs`) and the sessions dir
/// (`devsbd/src/sessions.rs`) are made world-writable + sticky because
/// `devsbd notify` / `devsbd run start` / `devsbd session new` run as the
/// sandbox user; the `/usr/local/bin` symlink puts `devsbd` on `PATH` for scripts.
/// The browser names next to it are the helper's browser wrapper
/// (`devsbd/src/browser.rs` `NAMES`; [`BROWSER_WRAPPER`] is the one the tool env
/// points at), and so are the opener names (`devsbd/src/open.rs` `NAMES`;
/// [`OPENER`] is `BROWSER`'s). `/usr/local/bin/xdg-open` (ahead of
/// `/usr/bin` on every default `PATH`, so it covers processes outside
/// `devsandbox exec`'s env too) is linked only when nothing is there, not
/// even a dangling link: an image's own `xdg-open` is never clobbered, and
/// one this script made already points at `devsbd`. The dirs and the
/// `/usr/local/bin` links are best-effort (read-only or missing dirs), each
/// wrapped in `{ …; }` so it can't turn a good install into a failure.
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

/// Boot file write, atomic for the same reason as `INSTALL_SCRIPT`: a hook
/// firing mid-write must see the old file or the new one, never half.
const BOOT_WRITE_SCRIPT: &str = "mkdir -p /run/devsandbox \
    && cat > /run/devsandbox/boot.tmp \
    && mv /run/devsandbox/boot.tmp /run/devsandbox/boot";

/// Broker file write: atomic like [`BOOT_WRITE_SCRIPT`] (a daemon starting
/// mid-write reads the old file or the new one). World-readable: `devsbd
/// boot` may start the daemon as the container command's user, and the
/// file holds nothing secret (phantoms are on the container env anyway).
const BROKER_WRITE_SCRIPT: &str = "umask 022 && mkdir -p /run/devsandbox \
    && cat > /run/devsandbox/broker.tmp.$ \
    && mv /run/devsandbox/broker.tmp.$ /run/devsandbox/broker";

/// `exec [-i] -u root <container> /bin/sh -c <script>` with `PATH` pinned
/// (`runtime::fixed_path`): these run as root, so neither the shell nor the
/// tools the script names may resolve through the container's `PATH`.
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

/// What `devsbd boot` should run on the container's next start: `cmd` (a
/// `postStartCommand`) with the context the host's lifecycle exec gives it
/// (`run::exec_lifecycle`: `-w workspace`, `-u remote_user`, `exec_env` — the
/// instance's `Instance::exec_env` — then `SSH_AUTH_SOCK`). Empty argvs are
/// dropped, as the exec path skips them.
pub fn boot_spec(
    cmd: &LifecycleCommand,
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
        cmds: cmd.commands().into_iter().filter(|argv| !argv.is_empty()).collect(),
    }
}

/// Write `spec` as `container`'s boot file, or remove the file when `None`.
/// Best-effort: removal is silent (no file is the common case); a failed write
/// gets a note, since the hook then won't rerun `postStartCommand` on restart.
///
/// Known gap: on `start` the runtime fires the hook before the host rewrites
/// the file, so that one start runs the previously recorded command. Changing
/// `postStartCommand` is config drift (rebuild) anyway.
pub fn sync_boot(container: &str, spec: Option<&bootfile::BootSpec>, quiet: bool) {
    match spec {
        Some(spec) => {
            let args = root_script_argv(true, container, BOOT_WRITE_SCRIPT);
            let text = bootfile::serialize(spec);
            if let (Err(e), false) = (backend().run_with_stdin(&as_strs(&args), text.as_bytes()), quiet) {
                eprintln!("note: couldn't write the boot hook's postStartCommand in `{container}`: {e:#}");
            }
        }
        None => {
            let args = root_script_argv(false, container, &format!("rm -f {}", bootfile::PATH));
            let _ = backend().output_quiet(&as_strs(&args));
        }
    }
}

/// Write `spec` as `container`'s broker file, or remove the file when
/// `None`. A daemon reads it when it starts, so call this before
/// [`start_daemon`] (a daemon already running keeps what it read). `Err` is
/// the runtime's failure, for the caller's note.
pub fn sync_broker(container: &str, spec: Option<&brokerfile::BrokerSpec>) -> Result<(), String> {
    let result = match spec {
        Some(spec) => {
            let args = root_script_argv(true, container, BROKER_WRITE_SCRIPT);
            backend().run_with_stdin(&as_strs(&args), brokerfile::serialize(spec).as_bytes())
        }
        None => {
            let args = root_script_argv(false, container, &format!("rm -f {}", brokerfile::PATH));
            backend().output_quiet(&as_strs(&args)).map(drop)
        }
    };
    result.map_err(|e| format!("{e:#}"))
}

/// Build hash from `devsbd version` output (`devsbd <protocol> <hash>`). The
/// hash pins the exact build, protocol version included.
fn parse_version(out: &str) -> Option<&str> {
    let mut words = out.split_whitespace();
    match (words.next(), words.next(), words.next(), words.next()) {
        (Some("devsbd"), Some(_), Some(hash), None) => Some(hash),
        _ => None,
    }
}

/// Arch try order: the one recorded as working (so emulated images go
/// straight to the right blob), else the host's, then the other. No
/// `uname`/inspect probe: local runtimes run host-arch containers except
/// emulated images, which the blind second try covers. Real probing is
/// deferred to remote-container support (docs/architecture/helper/overview.md).
fn candidates(recorded: Option<Arch>) -> [Arch; 2] {
    let first = recorded.unwrap_or_else(Arch::host);
    [first, first.other()]
}

/// Hash reported by the helper installed in `container`; `None` when it is
/// missing or can't run (wrong arch, no binary, container down).
fn installed_hash(container: &str) -> Option<String> {
    let out = backend().output_quiet(&["exec", "-u", "root", container, BIN, "version"]).ok()?;
    parse_version(&out).map(str::to_string)
}

/// Make sure `container` runs this build's helper; returns the arch that works.
/// Skips the write when the installed helper already reports an embedded hash
/// (so a CLI upgrade rewrites it). Otherwise writes each candidate arch and
/// keeps the first whose `version` reports its hash — one blind retry rather
/// than matching `exec format error`, whose code/text differ per runtime. `Err`
/// is a one-line note: the helper is unavailable for this container.
pub fn install(container: &str, recorded: Option<Arch>) -> Result<Arch, String> {
    let order = candidates(recorded);
    if order.iter().all(|a| hash(*a).is_none()) {
        return Err("devsbd not embedded in this build (see scripts/build-devsbd.sh)".into());
    }
    if let Some(current) = installed_hash(container) {
        if let Some(arch) = order.into_iter().find(|a| hash(*a) == Some(current.as_str())) {
            return Ok(arch);
        }
    }
    // The last attempt's failure: the note is recorded on the instance
    // (`devsbd_error`), and "couldn't run" alone doesn't say what to fix.
    let mut why = String::new();
    for arch in order {
        let (Some(want), Some(bytes)) = (hash(arch), blob(arch)) else {
            continue;
        };
        let args = root_script_argv(true, container, INSTALL_SCRIPT);
        match backend().run_with_stdin(&as_strs(&args), &bytes) {
            Err(e) => why = format!(": installing it failed: {e:#}"),
            Ok(()) if installed_hash(container).as_deref() == Some(want) => return Ok(arch),
            Ok(()) => why = ": installed, but `devsbd version` didn't report this build".into(),
        }
    }
    Err(format!("devsbd couldn't run in `{container}`{why}"))
}

/// Start `devsbd daemon` detached. Idempotent: a second daemon sees the
/// pidfile lock and exits 0. Failures are silent; bridges then fail their
/// handshake and the relay is simply off.
pub fn start_daemon(container: &str) {
    let _ = backend().output_quiet(&["exec", "-d", "-u", "root", container, BIN, "daemon"]);
}

/// `install` + `start_daemon`; `Err` carries the reason so the caller can word
/// its own note (relay-first `run` says "ssh-agent forwarding off"). Never
/// fails the command: the helper is optional.
pub fn ensure_or_reason(container: &str, recorded: Option<Arch>) -> Result<Arch, String> {
    ensure_with_broker(container, recorded, None)
}

/// [`ensure_or_reason`] writing `broker` (an instance's claims'
/// listeners and phantom files) between the install and the daemon start,
/// since the daemon reads it only as it starts.
pub fn ensure_with_broker(
    container: &str,
    recorded: Option<Arch>,
    broker: Option<&brokerfile::BrokerSpec>,
) -> Result<Arch, String> {
    let arch = prepare(container, recorded, broker)?;
    start_daemon(container);
    Ok(arch)
}

/// [`install`], then `broker` written, the daemon left to the caller
/// ([`start_daemon`]): `run` fits the account to the identity plan in
/// between, so the daemon writes phantom files as the account's final ids.
/// A failed write is a note, not the helper's failure.
pub fn prepare(container: &str, recorded: Option<Arch>, broker: Option<&brokerfile::BrokerSpec>) -> Result<Arch, String> {
    let arch = install(container, recorded)?;
    if let Some(Err(e)) = broker.map(|spec| sync_broker(container, Some(spec))) {
        eprintln!("note: couldn't write the credential broker file in `{container}`: {e}");
    }
    Ok(arch)
}

/// `ensure_or_reason`, printing the plain note on failure unless `quiet` (a
/// forward's resolver, which may run in the daemon). The common path; relay-first `run` calls
/// `ensure_or_reason` directly to reword the note.
pub fn ensure(container: &str, recorded: Option<Arch>, quiet: bool) -> Option<Arch> {
    match ensure_or_reason(container, recorded) {
        Ok(arch) => Some(arch),
        Err(note) => {
            if !quiet {
                eprintln!("note: {note}");
            }
            None
        }
    }
}

/// `ensure` for an existing instance, persisting `devsbd_arch` and
/// `devsbd_error` under `key` when they changed (a [`State::update`], so writes made since the caller
/// loaded its `info` survive). Returns the resulting arch so callers can act
/// on the fresh value rather than the pre-ensure `info` (e.g. `start`'s relay
/// decision, whose `info` snapshot may carry a stale `devsbd_arch`).
pub fn ensure_recorded(key: &str, info: &Instance, quiet: bool) -> Option<Arch> {
    let result = ensure_recorded_or_reason(key, info, quiet);
    if let (Err(note), false) = (&result, quiet) {
        eprintln!("note: {note}");
    }
    result.ok()
}

/// [`ensure_recorded`] with the reason instead of the note, for a caller
/// that reports it elsewhere (the daemon's `serve.log`).
pub fn ensure_recorded_or_reason(key: &str, info: &Instance, quiet: bool) -> Result<Arch, String> {
    // Every time: `/run` may be a tmpfs that a restart emptied.
    let broker = crate::credentials::instance::broker_spec(&info.claims, info.intercept.as_ref());
    let result = ensure_with_broker(&info.container, info.devsbd_arch, broker.as_ref());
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
        eprintln!("note: couldn't record devsbd arch: {e:#}");
    }
    result
}

/// A fake attached VS Code window in the running python:alpine `container`
/// (busybox can't listen on a unix socket), for `vscode-goto` tests: a python
/// "node" with argv `--type=extensionHost` listening on
/// `/tmp/vscode-ipc-x.sock` as non-root user `u` (uid 1234), a newer decoy
/// socket (an integrated terminal's), and a remote-cli script that records its
/// uid, env and argv under `/tmp/rec/`. Returns the server's `bin/<commit>` dir.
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
    fn embedded_blob_carries_its_hash() {
        // build.rs patches the hash into the helper's BUILD_HASH slot, which is
        // what `devsbd version` reports.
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

    /// Docker-gated, and skipped when no helper is embedded: installs into a
    /// throwaway alpine container, checks the hash-matching no-op, then the
    /// wrong-arch-first retry.
    #[test_utils::docker_test(helper)]
    fn installs_into_container_with_docker() -> Result<(), &'static str> {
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
            let arch = install(&name, None).unwrap();
            assert_eq!(installed_hash(&name).as_deref(), hash(arch));
            // Current helper: no rewrite (mv would change the inode).
            let before = inode();
            assert_eq!(install(&name, Some(arch.other())), Ok(arch));
            assert_eq!(inode(), before);
            // Missing helper, wrong arch recorded: blind retry lands on one that
            // runs (the other arch too, where qemu binfmt is registered).
            crate::test_support::runtime_cmd().args(["exec", &name, "rm", BIN]).output().unwrap();
            let retried = install(&name, Some(Arch::host().other())).unwrap();
            assert_eq!(installed_hash(&name).as_deref(), hash(retried));
        });
        Ok(())
    }

    /// The reviewer's PoC: a container whose env puts a planted dir first on
    /// `PATH` (as a dispatcher's `--env PATH=…` could) gets none of its fakes
    /// run by the host's root execs (install, boot file write and removal).
    #[test_utils::docker_test(helper)]
    fn root_execs_ignore_the_containers_path_with_docker() -> Result<(), &'static str> {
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
            install(&name, None).unwrap();
            let spec = bootfile::BootSpec { user: None, cwd: None, env: vec![], cmds: vec![vec!["true".into()]] };
            sync_boot(&name, Some(&spec), false);
            sync_boot(&name, None, false);
            assert!(!pwned(), "a root exec ran a planted binary");
            let ok = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", "true"]).status().unwrap();
            assert!(ok.success() && pwned(), "the fakes are live (sanity)");
        });
        Ok(())
    }

    /// `devsbd vscode-goto` against a fake VS Code server: a python "node"
    /// with argv `--type=extensionHost` listening on a `/tmp/vscode-ipc-*.sock`
    /// as a non-root user, a newer decoy socket (an integrated terminal's), and
    /// a remote-cli script that records how it was run. Root (no
    /// `CAP_SYS_PTRACE`) can't read the user's fds, so this also covers the
    /// helper rerunning itself as the owner. python:alpine because busybox
    /// can't listen on a unix socket.
    #[test_utils::docker_test(helper)]
    fn vscode_goto_runs_the_window_cli_as_its_owner_with_docker() -> Result<(), &'static str> {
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
            install(&name, None).unwrap();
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
            let mut vars: Vec<&str> = env
                .lines()
                // Set by the shell running the script, not passed in.
                .filter(|l| !l.starts_with("PWD=") && !l.starts_with("SHLVL="))
                .collect();
            vars.sort();
            assert_eq!(
                vars,
                ["HOME=/home/u", "PATH=/usr/local/bin:/usr/bin:/bin", "VSCODE_IPC_HOOK_CLI=/tmp/vscode-ipc-x.sock"]
            );
        });
        Ok(())
    }

    /// `devsbd userns check` in alpine under docker's default seccomp profile
    /// and under ours (`runtime::seccomp`), as uid 1000 and with `--as-root`
    /// as root. Root has no `CAP_SYS_ADMIN` in docker's default cap set, so
    /// the default profile blocks both, rootful or rootless.
    #[test_utils::docker_test(helper, docker_only)]
    fn userns_check_follows_the_seccomp_profile_with_docker() -> Result<(), &'static str> {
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
                install(name, None).unwrap();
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

    /// `devsbd cgroup check` in a plain alpine container: an exec lands in
    /// the container's cgroup (no nested controllers, so even a rootless runc
    /// joins it), exit 0 with no output, which `run::cgroup` reads as inside.
    #[test_utils::docker_test(helper)]
    fn cgroup_check_passes_in_a_plain_container() -> Result<(), &'static str> {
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
            install(&name, None).unwrap();
            let out = crate::test_support::runtime_cmd()
                .args(["exec", &name, BIN, "cgroup", "check"])
                .output()
                .unwrap();
            assert_eq!(
                (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned()),
                (Some(0), String::new())
            );
            assert_eq!(crate::commands::run::cgroup::outside(&name), None);
        });
        Ok(())
    }

    /// The browser wrapper (`devsbd/src/browser.rs`) as root, in alpine with
    /// a fake `chrome` on `PATH`: under our profile it starts the browser at
    /// uid 1001 in its own user namespace, fd 3 still open; under docker's
    /// default it falls back to `--no-sandbox` at uid 0. No browser (a link
    /// back to the wrapper doesn't count) is exit 127. Root has no
    /// `CAP_SYS_ADMIN` in docker's default cap set, so this holds rootful or
    /// rootless.
    #[test_utils::docker_test(helper, docker_only)]
    fn browser_wrapper_drops_root_with_docker() -> Result<(), &'static str> {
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
                install(name, None).unwrap();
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
            // Nothing to find; a link back to the wrapper is skipped, not looped.
            let (code, out, err) = sh(&names[0], "ln -s /run/devsandbox/bin/devsbd /usr/bin/google-chrome && /run/devsandbox/bin/chrome");
            assert_eq!(code, Some(127), "{out}{err}");
            assert_eq!(err.lines().count(), 1, "{err}");
            assert!(err.starts_with("devsbd: chrome: no browser found"), "{err}");

            put_fake(&names[0]);
            // Invoked as `chromium` (none on PATH), it falls back to `chrome`.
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
    fn boot_spec_mirrors_the_lifecycle_exec() {
        #[derive(Deserialize)]
        struct W {
            c: LifecycleCommand,
        }
        let w: W = toml::from_str("c = { b = [\"make\", \"up\"], a = \"echo hi\", z = [] }").unwrap();
        let env = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
        let spec = boot_spec(&w.c, "/workspaces/repo", Some(&env), Some("vscode"), Some("/run/sock"));
        assert_eq!(
            spec,
            bootfile::BootSpec {
                user: Some("vscode".into()),
                cwd: Some("/workspaces/repo".into()),
                // remote_env first, then SSH_AUTH_SOCK (`lifecycle_argv`'s order).
                env: vec![("FOO".into(), "bar".into()), ("SSH_AUTH_SOCK".into(), "/run/sock".into())],
                // Map form in key order, the empty argv dropped.
                cmds: vec![
                    vec!["sh".into(), "-c".into(), "echo hi".into()],
                    vec!["make".into(), "up".into()],
                ],
            }
        );
        let bare = boot_spec(&w.c, "/w", None, None, None);
        assert_eq!((bare.user, bare.env), (None, vec![]));
        // What the host writes is what the helper reads.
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
    fn install_links_the_browser_wrapper_names() {
        assert_eq!(BROWSER_WRAPPER, format!("{BIN_DIR}/chrome"));
        assert_eq!(BIN, format!("{BIN_DIR}/devsbd"));
        // The helper's `browser::NAMES`, linked relative to `devsbd` and
        // required (the tool env points at them).
        assert!(INSTALL_SCRIPT.contains(
            "&& for n in chrome chromium chromium-browser google-chrome google-chrome-stable; \
             do ln -sf devsbd /run/devsandbox/bin/$n || exit; done &&"
        ));
    }

    #[test]
    fn install_links_the_opener_names() {
        assert_eq!(OPENER, format!("{BIN_DIR}/xdg-open"));
        // The helper's `open::NAMES`, required like the browser's (`BROWSER`
        // points at one).
        assert!(INSTALL_SCRIPT.contains(
            "&& for n in xdg-open sensible-browser x-www-browser www-browser; \
             do ln -sf devsbd /run/devsandbox/bin/$n || exit; done &&"
        ));
        // `/usr/local/bin/xdg-open` only where nothing (not even a dangling
        // link) is, never forced, best-effort.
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

    /// Runs the embedded host-arch helper directly and checks `version` reports
    /// `devsbd <proto::VERSION> <hash(host)>`. Catches a stale `target/devsbd`
    /// after a protocol change (the blob's built-in `VERSION` wouldn't match
    /// this crate's). Skipped when no helper is embedded (`cargo install`).
    #[cfg(target_os = "linux")]
    #[test_utils::helper_test]
    fn embedded_host_helper_reports_version() -> Result<(), &'static str> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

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

        // Exec of a just-written file races other test threads' `fork()`: a
        // child forked while our write fd was open inherits it until its own
        // exec closes it (O_CLOEXEC), and meanwhile our exec fails ETXTBSY.
        // That window is brief, so a bounded retry is the standard fix.
        let mut tries = 0;
        let out = loop {
            match Command::new(&path).arg("version").output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        };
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
