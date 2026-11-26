# Instance lifecycle

How an instance comes to exist (`run` → `materialize`), what its record holds,
and what `start`, `stop`, `rename` and `rm` do to it. Read before touching any
instance verb or `state.toml`.

Code: `src/commands/run/mod.rs` (`run`, `claim_name`, `prepare_worktree`,
`materialize`, `run_container`, `container_command`, `default_instance_name`,
`unique_instance_id`, `orphan_check`, `RunExtras`, `RunRecord`),
`src/commands/run/lifecycle.rs`, `src/commands/run/gpu.rs` (`gpu_decision`),
`src/commands/run/progress.rs` (`Tracker`,
`on_failure`, `rollback`), `src/commands/run/cancel.rs`,
`src/commands/{start,stop,rm,rename,done}.rs`, `src/commands/mod.rs`
(`resolve_instance`, `not_ready`, `in_flight`), `src/state.rs` (`State`,
`Instance`, `Progress`, `Phase`).

## Names and ids

- **Instance name** (the `state.toml` key, what every `<name>` argument
  takes): `--name`, else the sandbox name if free, else the first free
  `<sandbox>-<n>` (n ≥ 2).
- **`instance_id`**: the name at creation, kept forever (`rename` moves only
  the key). If a rename left the id taken, the new one gets `<name>-<i>`
  (`unique_instance_id`). The container (`devsandbox-<instance_id>`),
  `${instance}`, the worktree dir, isolated services and networks, shell
  history, per-instance caches and the build log all key off the id, so a
  rename moves nothing.
- `resolve_instance`: an exact instance name or id wins; otherwise every
  instance whose sandbox name or base-folder basename matches. Several
  matches prompt on a TTY and fail off one. `rename` takes the exact key only.

## state.toml

`<data-dir>/devsandbox/state.toml` (`$XDG_DATA_HOME`, else
`~/.local/share`), one file for every config root. The runtime is the truth
for liveness; the file maps names to what devsandbox made. `State::load`
reads unlocked (writes are atomic); every change goes through
`State::update`, a locked (`state.lock`) read-modify-write that applies only
the caller's change, so a long `run` never drops what another command
recorded meanwhile.

`Instance` holds: `sandbox`, `instance_id`, `project` (config-root id),
`config_dir`, `container`, `folder` (mounted tree) / `base_folder` /
`worktree` / `branch` / `branch_created`, `folders` (extra roots as
mounted), `workspace`, `workspace_file`, `remote_env`, `remote_user` and
`home` (the exec user and its `HOME`, from the identity plan:
[identity](identity.md)), `extra_env` (`run --env`, kept across rebuild), `volumes` (per-instance
volumes `rm` deletes), `bind_dirs` (per-instance bind sources `run`
created, which `rm` deletes), `shell_history`, `ssh_auth_sock`, `devsbd_arch`,
`dispatcher` (owning dispatcher's id), `profile`
([profiles](profiles.md#per-instance)), `forwarded_ports`, `incarnation`
and `claims` (credential claims with their phantoms, broker listeners and
phantom files: [images and features](images-and-features.md#credential-claims)),
`github_repos` (the GitHub repo fence's snapshot:
[fence](../credentials/fence.md)), `build_notes` (below), `done`,
`progress`, `created_unix`.
`State` also holds `autostart_boot`, `global_forwarded_ports` and
`last_profile` per project id, and `folder_remotes` per folder, kept past
`rm` ([fence](../credentials/fence.md)).

## run

`run` always creates a new instance; an existing name is refused (`start`
restarts, `rm` frees it). Steps:

1. Load config (no sandboxes → offer an example config), pick the sandbox
   (prompt on a TTY), `resolve_sandbox`, warn on `ignored()` properties.
2. Name and id. A container with that name but no state entry is refused,
   except a dispatcher's orphaned child with no worktree left
   (`orphan_check`), which is removed. The profile is chosen first
   (`choose_profile`; [profiles](profiles.md#per-instance)): a `--profile`
   the sandbox doesn't allow fails here.
3. Worktree decision: a worktree when the base folder is already mounted
   directly by another instance, or always for a dispatcher's child (see
   [worktrees](worktrees.md)).
4. **Record first**: a provisional `Instance` with `progress` (phase
   `preparing`) is inserted under the lock (`claim_name` re-checks the name
   and id), with the chosen `profile`; a user's `--profile` sets
   `last_profile` in the same write. From here a failure leaves a record
   `rm` can find.
5. `prepare_worktree`, then `materialize`.

## materialize

Shared by `run` and `rebuild`; replaces the record. Fields a previous record
had (dispatcher, `profile`, `config_dir`, `extra_env`, `forwarded_ports`, `done`,
`folders` worktrees, `volumes`, `bind_dirs`, `incarnation`, the claims'
phantoms and listener ports) carry over.

1. The GPU decision (below), then `initializeCommand` on the host (in the
   config dir).
2. `worktree-link` store and links, `.worktreeinclude` copies, `folders`
   worktrees, worktree locks ([worktrees](worktrees.md)).
3. `ensure_services` ([services](services.md)).
4. Mounts, caches, shell history, `shell-rc`, feature options, privileged and
   restart decisions ([mounts and state](mounts-and-state.md),
   [images and features](images-and-features.md)).
5. Phase `building`: `image_for`, then the identity plan
   (`identity::plan_for`: probe, plan, its summary and warnings on
   stderr; [identity](identity.md)), then the credential claims
   (`claims::wire`: refusals, phantoms, ports, env, phantom files; with
   intercept claims the image's system bundle probed and the member CA
   covering their hosts;
   [images and features](images-and-features.md#credential-claims)).
   Phase `creating`: `run_container`
   (`run -d`, labels, `--privileged`, the GPU flags, the plan's
   `--user`/`--userns` and relabeled binds,
   `--mount`s, env, first network; command
   `sh -c '[ -x /run/devsandbox/bin/devsbd ] && /run/devsandbox/bin/devsbd boot & exec sleep infinity'`,
   `container_command`), then
   `connect_networks`, `wire_service_dns`, install the `devsbd` helper
   and write its broker file (`devsbd::prepare`), install the member CA
   into the system bundle as root when the instance intercepts
   (`claims::install_trust`; [ca](../credentials/ca.md#trust-in-containers)),
   `devsbd identity apply` as root (a failure fails the create), start the
   helper's daemon, `devsbd
   userns check` as the exec user (the tool env,
   [identity](identity.md#the-check-and-the-env)), the exec cgroup check
   (below), write the `.code-workspace` file.
6. Save the record (still in flight); when this run reissued the member
   CA, install it in the other running instances that intercept
   (`claims::reinstall_running`); write the VS Code name config (with
   the broker ports' `portsAttributes`), sync the helper's boot file.
7. Lifecycle (phase = step name): `shell-rc` wiring if any, then
   `onCreateCommand`, `updateContentCommand`, `postCreateCommand`,
   `postStartCommand`, `postAttachCommand`, each via `exec` with the
   workspace as workdir, the recorded exec user (`remote_user`),
   `exec_env` (the tool env and the plan's `HOME`, `remoteEnv`, `extra_env`) and the
   ssh-agent socket. Then `progress` is cleared.

## GPUs

`gpu::gpu_decision` turns `hostRequirements.gpu` (`HostRequirements::gpu_need`)
into `run` flags, first thing in `materialize`, so a required GPU fails
before anything is built or pulled. Nothing asked: no flags, and
`Backend::gpu_support` isn't called. Else, when the worker policy lends
GPUs (no policy for the config dir, or `[allow] gpus = true`), the
runtime's `GpuSupport::run_args` (`--gpus all` or
`--device nvidia.com/gpu=all`; [runtimes](../runtimes.md#gpus)).
No usable GPU (`GpuSupport::None`'s reason, a failed detection, or the
policy): a required one fails the run naming why, with the hint to set
`hostRequirements.gpu = "optional"`; an optional one is one warning and
the container runs without. `run_container` puts the flags right after
`--privileged`. `start` restarts the container with its create flags.

## Phases and failure

`Progress { phase, pid, boot, error }`; phases `preparing`, `building`,
`creating`, a lifecycle step, `failed`. A reader derives "interrupted" when
the pid is dead or the boot id changed, so nobody rewrites records.

- Any failure keeps the instance as `failed` with its build log
  (`devsandbox rebuild` retries, `rm` removes).
- Only a cancelled `run` (SIGINT/SIGTERM, `run::cancel`) or one stopped
  for an unapproved claim version (`claims::unapproved_stop`;
  [images and features](images-and-features.md), *Credential claims*)
  rolls back: `rollback` removes what the record says was made, and the
  branch only if this run created it and it has no new commits. A
  cancelled or refused `rebuild` is recorded `failed`. A second signal
  kills as usual.
- `not_ready` / `in_flight` gate other verbs on an in-flight or failed
  instance; `exec` only waits for the container to exist.

## Build notes

The lines of a `run`, `rebuild` or `start` worth seeing after its build
log scrolled by are kept on the instance as `build_notes`: the identity
summary and its warnings, the browser sandbox line (`tool_env::summary`),
the GitHub fence a folder's first run records, and the `warning:` /
`note:` lines of the materialization and the start. Each site prints
through `src/commands/run/notes.rs` (`warn`, `note`, `line`, `noted!`),
which writes stderr as before and collects the line while a `Capture` is
open on the current thread (thread-local: `devsandbox serve` runs
autostart's commands in-process; a line printed from another thread isn't
collected).

Each verb replaces the previous notes with its own, a failed one's
included:

- `run` opens the capture at its start (before the record exists);
  `materialize`'s record save takes the notes so far, and
  `Tracker::finish` / `Tracker::fail` write the full list in the same
  state write as the final `progress`. A rolled-back run leaves no record.
- `rebuild` opens one per instance (`rebuild_instance`), recorded the same
  way.
- `start` opens one around each instance's start (`start::start_one`) and
  writes the list after it, whatever the outcome.

The dashboard's Detail panel shows them
([tabs and actions](../dashboard/tabs-and-actions.md)).

## start and stop

- `start <name>|--all`: refreshes the ssh-agent link and worktree locks. If
  the config still resolves for this root: drift warning
  ([rebuild and drift](rebuild-and-drift.md)), `start` the container, apply
  the restart policy, ensure the helper (its broker file rewritten before
  its daemon starts), the exec cgroup check, reinstall the member CA when
  the one installed isn't current (`run::refresh_trust`),
  `ensure_services` +
  `wire_service_dns`, sync the boot file, then exec `postStartCommand` itself
  unless the in-container boot hook already runs it (`autostart = "runtime"`
  on a runtime with restart policies; a container predating the hook warns
  to `rebuild --force`). Otherwise it bare-starts the
  container and its labelled isolated services, then ensures the helper
  and refreshes the CA the same way. A missing container is an
  error (its message points at `devsandbox run`).
- `stop <name>|--all`: stops the container, then its isolated services.
  Global services keep running.

## The exec cgroup check

With the helper installed, `run` (after create), `start` and `inspect`
exec `devsbd cgroup check` (`run::cgroup::warn_if_outside`; contract in
[in-container](../helper/in-container.md#devsbd-cgroup-check)) and warn
when the exec landed outside the container's cgroup: a container runtime
started from a shell or hook there (docker-in-docker's dockerd) can't
start containers. The warning names the cause (runc before 1.4.1 on a
rootless engine) and the workaround (restart the container so its
entrypoint starts the daemon). The answer isn't recorded: the OCI runtime
runs afresh for every exec, so upgrading it fixes existing containers.

## rm

`rm <name> [--delete-branch|--keep-branch] [--force]`:

1. Refuse an in-flight instance (even forced). Without `--force`, refuse
   up front if the base repo fails `check_repo` or a worktree is dirty, so
   nothing is half torn down.
2. Decide the branch (`branch_plan`: the worktree's current branch, never
   the remote's default; plus the recorded one if it is an ancestor). With no
   flag: a pruning fetch of origin (`fetch_prune`, through
   `fetch_trusted_origin`: only the trusted URL, see
   [mounts and state](mounts-and-state.md#trusted-origin); offline or
   untrusted, the last-fetched refs decide), delete when in sync with or
   gone from the remote, else ask (off a TTY: keep; `--fail-on-ask` exits 3 for the
   daemon's confirm round).
3. Remove the container, isolated services and instance network
   (`remove_container`); per-instance volumes; the recorded `bind_dirs`,
   per-instance caches included (`remove_bind_dirs`: only a path still
   resolving to itself, not a
   symlink, strictly inside the instance's `config_dir` and not
   `shared-volumes/` itself; anything else is kept with a warning); the
   ssh-agent link; `folders` worktrees; the worktree; the branch if
   decided.
4. Drop the record by `instance_id`, delete the build log, archive the
   instance's Inbox threads, drop the permission answers `access.json`
   keeps for it (`answers::forget_instance`; a failure only warns).

Kept: the shell-history dir (a later instance with the same id inherits it;
`gc` reaps orphans) and the shared `worktree-link` store. Dropping the
record drops its `incarnation` and its claims' phantoms, so the broker
knows them no more; claim versions it recorded pending in
`credentials.toml` stay for `access approve`.

## rename and done

`rename` moves the state key only (exact key, no fuzzy resolution).
`done` marks an instance finished (`done` timestamp, kept by `rebuild` and
`start`); only display and dispatcher policy read it.

Verbs may run inside the host daemon as `--in-process` subprocesses; see
[daemon](../daemon/).

Limitations: [status.md](../../status.md#instances)
