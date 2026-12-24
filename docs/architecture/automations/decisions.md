# Automations decisions

The rules that shape autostart and dispatchers, each with why and what was
rejected.

## Autostart once per boot

`autostart = true` starts every autostart sandbox's stopped instances (and
creates one for a sandbox that has none) once per host boot. "Once" is keyed
on the boot id (Linux `/proc/sys/kernel/random/boot_id`, macOS
`kern.boottime`), recorded per config root and runtime in `state.toml`
(`autostart_boot`), claimed under the state lock before acting. The pass runs
at daemon start and after a user's `run`/`rebuild`/`start`, no other command.
An instance the user stops after autostart stays stopped until the next boot.
`autostart = "runtime"` instead carries a runtime `--restart unless-stopped`
policy where the backend has one.

- The boot is recorded before acting, so a start that keeps failing can't
  retrigger on every invocation; the next boot retries. It is not recorded
  when no sandbox has `autostart` (adding it later this boot must still take
  effect), when the runtime is unreachable (every inspect would read as "no
  such container", so acting would print misleading notes and burn the
  pass), or when the claim under the state lock fails (acting without the
  record would repeat on every invocation). Of two racing passes only one
  claims.
- The record is per runtime because a pinned one that is down must not hold
  back the sandboxes on the others.
- Restart policy: `autostart = "runtime"` uses `unless-stopped` so a container
  the user stopped stays stopped across a runtime restart. `autostart` isn't
  hashed for drift, so a flip is applied in place on start rather than
  requiring a rebuild.
- Why: automations must come back after a reboot without the user running
  anything, and the daemon (or their next command) brings them back with the
  full start path (helper install, `postStartCommand`, bridges).
- Rejected: runtime restart policies alone: Apple `container` has none,
  podman needs `podman-restart.service` devsandbox won't install, and a bare
  restart skips devsandbox's own start steps; a unit file or launch agent per
  sandbox: a sprawl of host state to install and clean up; a single
  `last_autostart_boot`: autostart is a config property, so the record is by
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

- `ensure` of an existing child only (re)starts it: a changed `branch` is
  ignored, a given `--env` replaces its saved env (not merged, so a
  dispatcher can drop a variable) before the op, and a done child is
  cleared. A new child is in its dispatcher's profile, never another:
  refused rather than defaulted. A child being materialized or failed is
  reported, never started. After a start `ensure` waits (bounded) for the
  ssh-agent bridge, so "ensured" means ssh works in the next `exec`; a relay
  that isn't ready is a `note`, not a failure. `done` is idempotent and keeps
  its original since.
- Subprocess hygiene: each op subprocess gets its own process group (a
  timeout kills docker and git grandchildren too), a null stdin (every
  prompt takes its non-TTY default and git can't ask on the daemon's
  terminal), `--in-process` (it never lazy-starts a daemon) and the daemon's
  own backend rather than a re-run of detection. Wall-clock limits apply
  because the host-wide control lock is held meanwhile. A container's helper
  picks the size and duration of its output, so execs and git calls are
  captured, never inherited, and bounded.
- A response body for the event ops stays under a cap with room for the
  response encoding, which escapes backslashes and newlines again; the rest
  stays pending for the next call.
- A waiting `events` takes the store's stamp and generation before reading,
  so a write in between only costs one more read and two writes inside one
  mtime tick still read. `branches` gives git full refs, so a branch name
  can't read as an option.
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
