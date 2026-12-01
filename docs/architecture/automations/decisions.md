# Automations decisions

The rules that shape autostart and dispatchers, each with why and what was
rejected.

## Autostart once per boot

`autostart = true` starts every autostart sandbox's stopped instances (and
creates one for a sandbox that has none) once per host boot. "Once" is keyed
on the boot id (Linux `/proc/sys/kernel/random/boot_id`, macOS
`kern.boottime`), recorded per config root in `state.toml`
(`autostart_boot`), claimed under the state lock before acting. The pass runs
at daemon start and after a user's `run`/`rebuild`/`start`, no other command.
An instance the user stops after autostart stays stopped until the next boot.
`autostart = "runtime"` instead carries a runtime `--restart unless-stopped`
policy where the backend has one.

- Why: automations must come back after a reboot without the user running
  anything, and the daemon (or their next command) brings them back with the
  full start path (helper install, `postStartCommand`, bridges).
- Rejected: runtime restart policies alone: Apple `container` has none,
  podman needs `podman-restart.service` devsandbox won't install, and a bare
  restart skips devsandbox's own start steps; a unit file or launch agent per
  sandbox: a sprawl of host state to install and clean up; a single
  `last_autostart_boot`: autostart is a config property, so the record is per
  project id; a lock-file lease for exclusion: the state lock and the daemon's
  single-bridge routing already serialize it.
- Code: `commands::autostart::autostart`, `commands::autostart::due`,
  `commands::autostart::actions`, `commands::autostart::boot_id`,
  `serve::host::autostart_all`, `state::State::autostart_boot`

## Dispatcher control on the host

A dispatcher asks the host over the helper's `CONTROL` stream
(`commands::dispatch`) to create, start, stop, remove and run commands in its
child instances; only a sandbox declaring `dispatcher` gets these ops. Every
request is authorized against the config as it is now: `ensure` only for
sandboxes in `spawn`, `max-instances` enforced, stop/rm/done/exec only on the
requester's own children, children can't be dispatchers, denied `--env` names
refused. Control fails fast with exit 75 when no host is connected; there is
no durable command queue (notify, by contrast, is queued). Git questions are
answered by the host through [host git](../instances/decisions.md#host-git), so
host paths never reach a container.

- Why: a dispatcher is container code with power over the host, so the grant
  must come from the user's config and re-checking it on every request lets a
  config edit revoke or narrow that power at once.
- Rejected: a grant baked in at spawn time: an edit couldn't revoke it; a
  durable control queue like notify's: a stale queued op would act on a
  config that no longer allows it, so control reconciles via `ls` and retries
  instead; children as dispatchers: unbounded recursion and escalation; the
  dispatcher reading git itself: a worktree's `.git` points at a host path
  the container can't see.
- Code: `commands::dispatch::handle`, `commands::dispatch::authorize`,
  `commands::dispatch::check_fields`, `commands::dispatch::child_name`,
  `commands::dispatch::branches`, `commands::run::DISPATCHER_LABEL`
