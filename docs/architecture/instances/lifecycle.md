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
  `<sandbox>-<n>` (n ≥ 2). `run` (clap's `--name` parser, then the
  default name, before anything is recorded), a placed `run` on the placer
  (`serve::daemon::placed_run`, before any code moves) and `rename` take
  only what `commands::check_instance_name` passes:
  `[A-Za-z0-9][A-Za-z0-9_.-]*`, at most `MAX_INSTANCE_NAME` (200) bytes,
  no `..`, not ending in `.` or `.lock`
  ([why](decisions.md#instance-names)). A default name from a sandbox
  key that fails it is refused, naming `--name`.
- **`instance_id`**: the name at creation, kept forever (`rename` moves only
  the key). If a rename left the id taken, the new one gets `<name>-<i>`
  (`unique_instance_id`). The container (`devsandbox-<instance_id>`),
  `${instance}`, the worktree dir, isolated services and networks, shell
  history, per-instance caches and the build log all key off the id, so a
  rename moves nothing.
- `resolve_instance`: an instance name, its `instance_id` (they diverge
  after a rename, and the id is what container and mount names show), a
  sandbox name or a base-folder basename. An exact instance name or id
  wins outright: with instances `web` and `web-2` of sandbox `web`,
  `web` means the instance, not an ambiguity that fails off a TTY and
  prompts on one (a programmatic caller's pty is a TTY). The exact tier
  can still hold two entries (a renamed instance's id equal to another's
  name), which stays ambiguous. Only without an exact match are the
  sandbox and folder matches collected. No match, or several off a TTY,
  fails; several on a TTY prompt. `resolve_instance_noninteractive` never
  prompts: the daemon's forward registry owns no console, so a prompt
  would block a `forwards.add` forever, and `devsandbox inbox` falls back
  to a thread's last-known name. `resolve_container` falls back to an
  exact devsandbox container name, with or without the `devsandbox-`
  prefix, so service containers are reachable. `rename` takes the exact
  key only.

## state.toml

`<data-dir>/devsandbox/state.toml` (`$XDG_DATA_HOME`, else
`~/.local/share`), one file for every config root. The runtime is the truth
for liveness; the file maps names to what devsandbox made. `State::load`
reads unlocked (writes are atomic); every change goes through
`State::update`, a locked (`state.lock`) read-modify-write that applies only
the caller's change, so a long `run` never drops what another command
recorded meanwhile.

`Instance` holds: `sandbox`, `instance_id`, `project` (config-root id),
`config_dir`, `container` (its name, or `false` [on the host](#on-the-host)),
`runtime` (the one it was created on:
[runtimes](../runtimes.md#backend)), `folder` (mounted tree) / `base_folder` /
`worktree` / `branch` / `branch_created`, `folders` (extra roots as
mounted), `workspace`, `workspace_file`, `remote_env`, `remote_user` and
`home` (the exec user and its `HOME`, from the identity plan:
[identity](identity.md)), `extra_env` (`run --env`, kept across rebuild), `volumes` (per-instance
volumes `rm` deletes), `bind_dirs` (per-instance bind sources `run`
created, which `rm` deletes), `shell_history`, `ssh_auth_sock`, `devsbd_arch`,
`dispatcher` (owning dispatcher's id), `profile`
([profiles](profiles.md#per-instance)), `forwarded_ports`, `ports`
([on the host](#ports)), `incarnation`
and `claims` (credential claims with their phantoms, broker listeners and
phantom files: [images and features](images-and-features.md#credential-claims)),
`github_repos` (the GitHub repo fence's snapshot:
[fence](../credentials/fence.md)), `build_notes` (below), `done`,
`progress`, `created_unix`.
`State` also holds `autostart_boot`, `global_forwarded_ports` and
`last_profile` per project id, and `folder_remotes` per folder, kept past
`rm` ([fence](../credentials/fence.md)).

`instance_id` is the instance's name at creation and never changes: `rename`
only moves the state key, and the container name, `${instance}`, isolated
services and networks, and managed shell history all key off the id, so a
rename moves no per-instance state. `branch`, `folders`, `volumes` and
`bind_dirs` record what `run` made, so `rm` deletes exactly that even if the
config changed since; `branch_created` is false for a reused branch, which
`rm` never offers to delete. `exec_env` layers `tool_env`, `home` as `HOME`,
`remote_env`, `extra_env`, `ports` and `git_env`, later winning: the saved `extra_env`
may be newer than the container's own env (an `ensure` replaced it), and
`git_env` already holds what the others set of git's command-scope env. An
in-flight `progress` whose pid is dead, or recorded in an earlier boot, reads
as interrupted without anyone rewriting it; a phase a newer binary added loads
as an in-flight step of that name rather than failing the whole file.

## run

`run` always creates a new instance; an existing name is refused (`start`
restarts, `rm` frees it). Steps:

1. Load config (no sandboxes → offer an example config, on the verb client and never in
   the daemon: it writes into the user's dir), pick the sandbox
   (prompt on a TTY), `resolve_sandbox`, refuse a pinned
   [runtime](../runtimes.md#pinning) that can't be used here (`pin::check`),
   warn on `ignored()` properties. Everything below is on that runtime, or
   the default without a pin.
2. Name and id. A container with that name but no state entry is refused,
   except a dispatcher's orphaned child with no worktree left
   (`orphan_check`), which is removed. The profile is chosen first
   (`choose_profile`; [profiles](profiles.md#per-instance)): a `--profile`
   the sandbox doesn't allow fails here. A dispatcher's `--profile` is its
   parent's, passed through, and isn't remembered as `last_profile`.
   The orphan exception exists because a dispatcher child's name is
   deterministic: left in place, an orphaned container would block its
   key's `ensure` for good, and the dispatcher can't reach the host to
   clear it. It needs the dispatcher's label on the container and no
   worktree left, so nothing `rm`'s dirty-worktree check protects is lost;
   the work lives in the worktree, not the container.
3. Worktree decision: a worktree when the base folder is already mounted
   directly by another instance, or always for a dispatcher's child (see
   [worktrees](worktrees.md)).
4. **Record first**: a provisional `Instance` with `progress` (phase
   `preparing`) is inserted under the lock (`claim_name` re-checks the name
   and id), with the chosen `profile`; a user's `--profile` sets
   `last_profile` in the same write. From here a failure leaves a record
   `rm` can find, Ctrl-C / SIGTERM cancel (`run::cancel`), and everything
   printed, children's output and a rollback's included, also goes to the
   instance's build log. The `state` snapshot `materialize` and the
   worktree decisions read stays *without* the record: its absence is how
   `materialize` knows this is not a rebuild (no prior entry to keep
   folders, ports or env from), and those decisions must see only the other
   instances. A cancel takes priority over the failing step's own error: a
   child killed by the same Ctrl-C reports some failure of its own.
5. `prepare_worktree`, then `materialize`.

## materialize

Shared by `run` and `rebuild`; replaces the record. Fields a previous record
had (dispatcher, `profile`, `config_dir`, `extra_env`, `forwarded_ports`, `done`,
`folders` worktrees, `volumes`, `bind_dirs`, `incarnation`, the claims'
phantoms and listener ports) carry over: a rebuild keeps volumes and bind
dirs on disk even when the config no longer mounts them, and `rm` must
still find them; it keeps `done` since recreating the container doesn't
mean the user is back on it (only `undone` / `ensure` clear it), and a
kept profile isn't re-checked against the config. The `${instance}`
context is rebuilt from `instance_id`, so per-instance mounts and history
resolve to the same host paths across rebuilds and renames. `run --env`
values win over `containerEnv` on a duplicate key and are recorded
(`effective_extra_env`), so a rebuild, which passes none, keeps them; they
passed the `run` boundary's checks when first given and aren't re-checked.

1. The [isolation](#isolation) and [GPU](#gpus) decisions, then `initializeCommand` on the host (in the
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
   (`run -d`, labels, `--privileged`, the isolation and GPU flags, the plan's
   `--user`/`--userns` and relabeled binds,
   `--mount`s, env, first network (runtimes differ in how many networks a
   container can start on; the backend attaches the rest after creation;
   under gVisor every network is passed here);
   the final argv passes the key guard and the worker policy's bind check; command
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
6. Save the record (still in flight: only a lifecycle chain that ran
   through clears `progress`, so after an error the `Tracker` says where
   it stopped), before the lifecycle chain so a crash mid-lifecycle leaves
   the container tracked; when this run reissued the member
   CA, install it in the other running instances that intercept
   (`claims::reinstall_running`); write the VS Code name config (with
   the broker ports' `portsAttributes`), sync the helper's boot file (rewritten on `run`/`start`/`rebuild` only, so a
   saved env an `ensure` changed reaches the hook from the start after the
   next one; the host still runs the `postStartCommand` itself below, since
   the hook can't have run before the helper was installed).
7. Lifecycle (phase = step name): `shell-rc` wiring if any, then
   `onCreateCommand`, `updateContentCommand`, `postCreateCommand`,
   `postStartCommand`, `postAttachCommand`. Per hook, as in the
   devcontainer spec, each feature's command of that hook runs first, in
   install order, then the sandbox's (`lifecycle::hook_steps` over the
   features `feature_container_opts` resolved and ordered); a feature's
   step is named `<hook> (<feature id>)`, in the phase and in a failure's
   `<step> failed`, the sandbox's just `<hook>`. Each runs via `exec` with
   the workspace as workdir, the recorded exec user (`remote_user`),
   `exec_env` (the tool env and the plan's `HOME`, `remoteEnv`, `extra_env`), the
   ssh-agent socket and umask 022 ([exec umask](../runtimes.md#exec-umask)). Then `progress` is cleared.

## Isolation

`isolation::isolation_on` turns the sandbox's `isolation` into `run`
flags. `run` asks it before it records or removes anything, so a host that
can't give the boundary leaves nothing behind, and offers
[what is missing](missing-deps.md#the-offer) when it can be installed. Unset: no
flags, and `Backend::gvisor_support` isn't called. `"gvisor"`: the flags of
`GvisorSupport::run_args` (`--runtime runsc` on docker, `--runtime
devsandbox-gvisor` on podman,
[runtimes](../runtimes.md#gvisor)), or an error naming the key and the
probe's reason, a failed probe included, and `runtime = "docker"` when the
sandbox landed on a runtime that never has gVisor while docker is installed
(`isolation::docker_hint`). It never runs with less
([why](../decisions.md#isolation-is-a-requirement)). `"none"`
is an instance [on the host](#on-the-host); `"vm"` parses, and
`resolve_sandbox` refuses it as not supported yet.

`privileged` can't go with it. `resolve_sandbox` refuses the sandbox's own;
a feature's is only known once the features are resolved, so
`isolation::refuse_privileged` refuses it, by name, before the container is
created (its image is built by then).

A `rebuild` checks both before it removes the old container
(`isolation::check_rebuild`), so a refusal leaves that one as it was.
`start` restarts the container with its create flags. It probes again
first, for a gVisor taken away since, and refuses a container created without the isolation its config
asks for, naming `rebuild` (`isolation::check_start`): the drift warning
other keys get would let it run with less.

## On the host

`isolation = "none"`: the instance is a folder on this host, with no
container of its own ([why](decisions.md#no-container)); only the
[`services`](#services-on-the-host) it lists run in some. Its record says
`container = false` (`state::Container::OnHost`), so `Instance::runtime` and
`Instance::container_ref` are `None`, and `Instance::contained` is the error
of a verb that needs a container: `` `x` runs on this host, without a
container: … ``. All devsandbox starts for it runs in
[the OS's own sandbox](os-sandbox.md), unless `os-sandbox = false`.

**Config.** `resolve_sandbox` wants the key on the `[sandbox.*]` itself and
refuses, by name, what needs a container
(`SandboxProperties::needing_a_container`). What stays: the folder, worktree
and `checkout` keys, `services`, with them `runtime`, `profiles`, `placement`, `containerEnv`, `remoteEnv`,
`access` for `github` and `anthropic`, and the lifecycle commands.
`os-sandbox`, `os-sandbox-write` and `port-env` only go with it, and `os-sandbox = false`
has to be on the `[sandbox.*]` itself too.

**`run`** takes the same steps as for a container up to the working tree,
but asks no runtime, unless it has services, so it works where none is
installed.
`run::host::check_asked_here` first refuses a run that this host's user
didn't type here (`--dispatcher`, `--placement`, `--no-host`, `--place`) and
any on Windows, and `run::host::settle_sandbox` one whose sandbox can't
work here, before anything is made. Then `run::host::materialize`: `initializeCommand` in the
config dir, the shared files and worktree includes, the worktree's lock, the
services, the env, then `onCreateCommand`, `updateContentCommand`, `postCreateCommand` and
`postStartCommand` in the instance's folder, as the user, with no stdin. A
failure keeps or rolls back the instance as [below](#phases-and-failure);
`rm` and a new `run` retry it, as there is nothing to rebuild.
`postAttachCommand` never runs.

**Env.** `containerEnv` and `remoteEnv` are resolved at `run` and recorded
in `remote_env` (`run::host::resolve_env`), set over the env the command
starts with. This host's env stands where the image's would:
`${containerEnv:X}` reads it at `run`. `${containerWorkspaceFolder}` is the
instance's folder. The [ports](#ports) are set over both, and
`${containerEnv:PORT}` reads the one given, in either table.

**`exec`** (`run::host::exec`) is a child process in that folder with the
caller's stdio and env, plus the recorded one and what gives git, `gh`,
Claude Code and Codex devsandbox's logins ([host.md](../credentials/host.md)); the sandbox
[changes some of it](os-sandbox.md#the-env). Without a command it is
`$SHELL -l`, else `/bin/sh -l`. The exit code is the program's, 128 plus the
signal that ended it, 127 when it isn't found and 126 when it can't run.
Ctrl-C goes to the program, not to `devsandbox`. With a terminal it is a
[session](#sessions-on-the-host) instead, by the rules a container's `exec`
has. `--service` is refused.

**Other verbs.** `rm` asks its questions about the worktree and branch; a folder that isn't a worktree stays, and what the
instance kept in the data dir ([its own dir](os-sandbox.md#its-own-dir)) goes. `rename`, `done`,
`profile` and `logs --build` work on the record. `code` opens the folder
in VS Code, with nothing attached. `stop` and `rm` end
[what still runs](#what-still-runs). `rebuild`, `logs`, `inspect` and
`port` without `--service` are refused, and so is `start` when it has no
services; `--all` passes over it without a word.

**Status**: `host`, or `missing` when its folder is gone, with how many
sessions and runs there are (`InstanceRow::activity`, absent when none): `ps`
prints `host (1 session, 2 runs)`. It has no drift.

**Who may**: this host's user, from its command line or dashboard, and for
terminals only, one machine or one paired device that user
[allowed by name](#terminals-from-elsewhere). The refusals, each on its own:

| from | refused in |
|---|---|
| a dispatcher | `commands::dispatch::handle_with`, `run::host::check_asked_here` |
| placed work, `run --place` | `worker_policy::Policy::config_refusals`, `run::host::check_asked_here` |
| a fleet member or linked machine: a `run` | `serve::daemon::own_command_line`, as `--no-host` |
| the same: any call naming the instance but `sessions.*` | `serve::fleet::lent::refuse_on_host` |
| the same, without the permission: `sessions.*`, a terminal, an `exec` | `serve::api::host_sessions`, `serve::fleet::pty::gate` |
| a client of the API: a `run`, a `start`, a `stop` | `serve::daemon::own_command_line`, as `--no-host` |
| the same: `sessions.*`, `instances.procs`, `instances.signal` | `serve::api::host_sessions`, `serve::api::on_host` (`HostCaller`) |
| the web page: start, stop, rebuild | `web_server::status::actions` |
| the same, on a device without the permission: a terminal, the sessions | `web_server::app`, `serve::api::host_sessions` |

### Ports

`port-env = { PORT = 3000 }` gives each instance a port of its own, in an
env var the config names, so that parallel instances of one dev server don't
meet on one ([why it is kept](decisions.md#a-host-instance-keeps-its-ports)).
Code: `run::ports`, `config::check_port_env`.

- **Chosen at `run`**, in the state update that adds the record, so two
  `run`s at once never get the same one: the port the config prefers, else
  the next free one of the 1000 from it up. None free fails the `run`, naming
  the entry, before anything is made.
- **Free** means that no instance of this host has it recorded, whatever its
  config root and stopped or not, that no forward's saved port and not the
  login proxy's (`forwarded_ports`, `global_forwarded_ports`, `login_port`)
  is it, and that nothing listens on it, on loopback or on every address, in
  IPv4 and IPv6 (`ports::free_here`). A port this user may not listen on
  isn't free.
- **Recorded** in `Instance::ports` and never chosen again: `rename` keeps
  it, and it is free once the record is gone, by `rm` or a rollback. A failed
  `run` that is kept keeps its ports. A changed `port-env` is for new
  instances only.
- **In the env** of `exec`, sessions and every lifecycle command,
  `initializeCommand` included (`Instance::port_env`), over the caller's own.
- **A service's port** is a string, `DB_PORT = "db:5432"`
  ([services](#services-on-the-host)).
- **Refused** when the config is resolved: a name that isn't one for an env
  var, one the system, the OS's sandbox or the logins set (`ports::check_name`),
  one also in `containerEnv` or `remoteEnv`, a port outside 1 to 65535. `run
  --env` of such a name is refused too.
- **Shown** by `run`, one line each on stderr, `run --json`, the instance's
  row, the dashboard's detail and the refusal of `devsandbox port`.

The daemon's forwards pass over these ports
([host ports](../daemon/forwards.md#host-ports)). Nothing holds one while the
instance's own server isn't running.

### Services on the host

A host instance's `services` run in containers, made, named, labelled and
networked as [any other's](services.md). It joins none of their networks and
gets no name for them: it reaches one through a loopback port in an env var
([why](decisions.md#a-host-instance-reaches-a-service-by-a-port)). Code:
`services::ensure_for_host`, `given_ports`, `with_given`, `fixed_port`,
`run::ports::Wanted`.

- **Which runtime**: the sandbox's `runtime`, else the default one
  (`run::host::services_on`), recorded in `Instance::services_on`. A field
  apart from `runtime`, which says where the instance's own container is:
  `Instance::runtime` stays `None`, and `Instance::services_runtime` is what
  code about services reads for either kind. When that runtime isn't
  installed or doesn't answer, `run` refuses before it makes anything,
  naming the services (`pin::check_services`).
- **An `isolated` service's port**, `"db:5432"`, is chosen as
  [the others](#ports), from the service's own number up, passing over the
  host ports that the sandbox's services publish themselves. The container is
  made with `-p 127.0.0.1:<port>:5432`, in place of a `ports` entry for that
  port that names no host port. Entries with a host port stay.
- **A `global` service's port** is the host port its own `ports` fixes for
  it, on `127.0.0.1` or on every address. Every instance gets that one, so
  it isn't chosen. Without such an entry the config is refused, saying what
  to write.
- A service with no entry in `port-env` is started all the same.
- **`stop`** ends the instance's processes, then stops its isolated services.
  **`start`** starts them again, and makes a missing one on the port
  recorded. It runs no lifecycle command, and is this host's user's only.
  **`exec`** doesn't look at them: after a reboot, `start` brings them back.
- **`rm`** and a rollback remove the isolated services and the network. As
  for a container, `rm` stops when the runtime doesn't answer, and `--force`
  forgets the instance, saying what stays. A failed `run` that is kept keeps
  its services until `rm`.
- **`gc`** counts such an instance as live, always: nothing says it is
  stopped. `service rebuild` remakes its copy on the same port.
- Published on 127.0.0.1 only, yet every program on this host can reach it.

### Terminals from elsewhere

`devsandbox machine set <name> --host-terminals on` and `devsandbox web set
<device> --host-terminals on` let one machine or one paired device open
terminals here. Off for everyone until then
([why](decisions.md#no-container)).

| | a machine | a paired device |
|---|---|---|
| kept in | `member.toml`'s `[[host-terminals]]`, by member key (`fleet::grants`, as [the agent's](../daemon/machines.md#agent)) | `host_terminals` in the device's record in `web-devices.json` |
| given by | `machines.set {host_terminals}` | `webDevices.set` |
| gives | sessions: open, attach, list, end; `exec` without a terminal | sessions: open, attach, list, end |
| checked at | each stream and `sessions.*` call, by the key its link proved | each terminal and `sessions.*` call, by the device's token |

- **One decision**, `host_terminals::check`: the instance is in the OS's
  sandbox, and the caller has the permission. An instance with `os-sandbox =
  false` is refused first, whatever the permission, saying so. Every other
  refusal names the command to run on this host.
- **Checked again where the program starts.** Who comes from elsewhere runs
  the hidden `exec --from-elsewhere containers|sandboxed`, naming the
  instance `@/<name>`, so never another machine's. `exec`, then the session's
  supervisor, read the instance's own record and refuse
  (`host_terminals::enter`): one on the host under `containers`, one without
  the OS's sandbox under both. The flag only narrows; without it `exec` is
  this user's own.
- **Only the command line gives it**: the API takes it from
  `HostCaller::CommandLine` and refuses every other caller, a `full` member
  and the dashboard included.
- **Withdrawing** it, revoking the device or the member, hangs up what is
  open: `pty::Allowed` looks at the grant while a machine's stream runs,
  `web_server::devices::Devices::follow` tells a device's terminals. The
  sessions go on, for this host's user.
- Each one opened leaves a line in `serve.log`: who and which instance,
  never the command.

### Sessions on the host

An `exec` with a terminal runs in a session, as in a container: same ids,
flags, exit codes, takeover and redraw. The code is the helper's, shared
(`src/devsbd/pty_session.rs`, `src/devsbd/records.rs`;
[Sessions](../helper/in-container.md#sessions-devsbd-session-newattachlsrmprune)).
What differs is its `records::Place`, `on_host::session::OnHost`: how a
record's dir is made, how a recorded pid is told from a later one, how a
socket is reached.

- **One supervisor per session**, this binary as `devsandbox __host-session
  <instance id> <session id>` (`run::host_session::supervise_if_asked`),
  started by `exec` in a session of its own with null stdio, so it outlives
  the client, the terminal and the daemon. It stands outside the OS's
  sandbox and starts the program inside it, on the pty, through
  `run::host::command`, as every `exec`.
- **Nothing secret is passed to it.** It has the client's env, `TERM`
  included, and works out the logins itself. Its command line holds two ids;
  the record holds the command, as a container's.
- **It leaves devsandbox's own service.** Started by the daemon's children, it
  would be in the unit's cgroup, which systemd ends whole at each stop or
  restart. There (`run::host_session::in_own_service`) it is started through
  `systemd-run --user --scope`, which becomes it, so its pid and env stay. When that doesn't work it is started plainly, and
  `serve.log` says it ends with the service. launchd ends a process group,
  which it has left.
- **Without `SHELL`**, as under a service, the login shell is the account's
  (`run::host::shell_of_the_account`).
- What preparing the program says on stderr, which the supervisor doesn't
  have, is collected in a file with no name and shown to the client
  (`run::host_session::overheard`).
- `<data dir>/on-host/<instance id>/sessions/<session id>/` holds `argv`,
  `meta` and `sock`, in dirs of mode 0700. The sandbox
  [hides them](os-sandbox.md#its-own-dir).
- **A socket's path may be longer than the system allows** (104 bytes on
  macOS). It is then reached from its directory: by a relative name on a
  thread with a working dir of its own on macOS, through `/proc/self/fd` on
  Linux (`on_host::session::within_reach`).
- On Linux the kernel sends Ctrl-C and Ctrl-\ to `bwrap` too, which is
  started ignoring them
  ([why](os-sandbox.md#linux)). Ctrl-Z and a new size need nothing: the
  shell inside gives each job its own process group.
- When the program ends, what it left running becomes a run
  (`Kept::leave_behind`). So does what a supervisor that was killed leaves.

`Kept::create_session`, `join_session`, `sessions_listed` and `end_session`
take a stdin, an output and a size, not a terminal, so any caller can hold
one.

### What still runs

`on_host::Kept` answers it for one instance, from
`<data dir>/on-host/<instance id>/`: the live sessions, and `runs/`, one
record per `exec` without a terminal and per lifecycle command, for as long
as it or something it started runs. Its stdio, exit code and signals are
those of a plain child. A record that can't be written is a warning. No
process watches a run: whoever reads the records deletes those with nothing
left (`Kept::settle`).

A record has the pid of what was started and a stamp of it (`born`: when it
started, in which boot), as a pid is given again. **Which processes belong**
to it (`on_host::found`):

| | how | one that detached itself (`setsid`) |
|---|---|---|
| Linux | descendants of the pid namespace's first process, which `bwrap` reports (`--info-fd`) | found |
| macOS | those in the run's own Seatbelt sandbox: its profile allows one lookup no other run's does, and the kernel says who may do it (`on_host::process::in_sandbox_of`) | found |
| `os-sandbox = false` | those in its terminal session that descend from it, by the parent each one keeps on macOS, or by `DEVSANDBOX_RUN` in their env on Linux | lost |

Only what is found this way is signalled, each pid checked again just
before, and never pid 0 or 1 or a group (`on_host::process::signal`).

- **`stop <name>`** (`Kept::end_all`): SIGHUP to what is in a session,
  SIGTERM to the rest, each with SIGCONT, then SIGKILL after 2 s (to the
  namespace's first process on Linux, which takes all with it). It prints
  how many ended; nothing running is a success that says so.
- **`exec --end <id>`** (`Kept::end_session`) ends what is on the session's
  terminal and leaves what detached from it. On Linux that terminal is the
  program's own, inside: the first process there to lead a session
  (`Found::on_terminal_of`).
- **`stop --all`** means every instance with something running, so it takes
  these too.
- `stop` and `rm` typed in one of the instance's own processes, possible
  only without the OS's sandbox, are refused: they would end themselves.
- An instance still being created is refused by `stop`, as a container's is.
- The daemon passes `stop --no-host` for a caller that isn't this user's own
  command line or dashboard: `--all` then leaves host instances alone.
- A rolled back `run` ends what its lifecycle commands left. `rename` changes
  nothing: records go by instance id.

Rows read the records at each poll and the process table once, and only when
a record exists (`on_host::Table`, `snapshot::activities`).

## GPUs

`gpu::gpu_decision` turns `hostRequirements.gpu` (`HostRequirements::gpu_need`)
into `run` flags, right after the isolation, so a required GPU fails
before anything is built or pulled. Nothing asked: no flags, and
`Backend::gpu_support` isn't called. Else, when the worker policy lends
GPUs (no policy for the config dir, or `[allow] gpus = true`), the
runtime's `GpuSupport::run_args` (`--gpus all` or
`--device nvidia.com/gpu=all`; [runtimes](../runtimes.md#gpus)).
No usable GPU (`GpuSupport::None`'s reason, a failed detection, or the
policy): a required one fails the run naming why, with the hint to set
`hostRequirements.gpu = "optional"`; an optional one is one warning and
the container runs without. `run_container` puts the flags right after
`--privileged` and the isolation's. `start` restarts the container with its
create flags.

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
- The `kept_hint` (what a failure from the container on adds to its error) is
  added by the caller (`run`, `rebuild`), not inside `materialize`, so the
  error recorded on the instance is just what failed; readers add their own
  hint (`commands::not_ready`).
- `rollback` removes the container best effort (harmless when absent: it
  covers a container `docker run` created and failed to start, plus isolated
  services and the per-instance network); a worktree left on disk keeps its
  branch, which is checked out there; the build log goes with the record, as
  on `rm` (a `logs --build --follow` reading it still gets the rest: it holds
  the file open).
- Phase gates (`src/commands/mod.rs`): `not_ready` is for verbs needing
  a ready instance (`start`; `rebuild --all` and autostart skip with it):
  still materializing, or failed, an interrupted one included.
  `no_container_yet` is `exec`'s and the dashboard terminal's: it refuses
  only before the container exists (in flight or failed at `preparing`,
  `building` or `creating`); a failed or running lifecycle step passes,
  shelling in being how a failed `postCreateCommand` is debugged or a
  slow one watched. `in_flight` is for what must not touch an instance a
  live process is materializing (`rm` even forced, `rename`,
  `rebuild`); failed and interrupted ones pass.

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

One of them warns about a login the broker replaced
([broker](../credentials/broker.md#replaced-tokens)): for each kind
`replaced.json` records for the instance's incarnation that is wired on
it and whose credential still resolves for it (`home::resolve`, as the
credential check does), one line per kind: the sandbox's token stays
valid until revoked, where to revoke it (the built-in claim's `revoke`,
which names the provider, [claims](../credentials/claims.md#fields)),
and that deleting the agent's token file doesn't revoke it. `run` and
`rebuild` emit it from `claims::wire`, for the kinds the credential
check granted (`claims::granted_of`; a fresh instance has no record
yet); `start` from `claims::warn_replaced_on_start`, after the CA
refresh, when the config resolves, for the kinds wired in the
instance's record (`Instance::claims`, what the broker decides with:
one turned off by `access.<kind>.enabled = false` isn't there), never
for a placed instance. With no credential granted there is no line: the
agent's own login is then the one in use. A `replaced.json` that doesn't
parse is one warning, only when a wired kind with `bare` routes is
granted.

The dashboard's Detail panel shows them
([tabs and actions](../dashboard/tabs-and-actions.md)).

## start and stop

- `start <name>|--all`: refreshes the ssh-agent link, worktree locks (also for
  instances from before locking) and remote claims. If
  the config still resolves for this root: drift warning
  ([rebuild and drift](rebuild-and-drift.md)), which names both runtimes
  when the config now pins another (it starts where it is), `start` the container, apply
  the restart policy, ensure the helper (its broker file rewritten before
  its daemon starts), the exec cgroup check, reinstall the member CA when
  the one installed isn't current (`run::refresh_trust`), the
  replaced-login warning ([Build notes](#build-notes)),
  `ensure_services` +
  `wire_service_dns`, sync the boot file, then exec the `postStartCommand`
  steps itself (each feature's then the sandbox's, as in `run`; the
  config's enabled features resolved again from the feature cache only,
  `features::resolve_cached`: one that doesn't resolve is a warning and
  its command skipped, `start::post_start_features`) unless the in-container boot hook already runs them (`autostart = "runtime"`
  on a runtime with restart policies; a container predating the hook warns
  to `rebuild --force`). Otherwise it bare-starts the
  container and its labelled isolated services, then ensures the helper
  and refreshes the CA the same way. A missing container is an
  error (its message points at `devsandbox run`).
- `stop <name>|--all`: stops the container, then its isolated services; the
  container, its state entry and the networks stay, and global services keep
  running. Idempotent: an already-stopped or missing container is no error.
  An in-flight instance is refused (`--all` skips it): stopping its container
  would only fail the step in progress, and Ctrl-C on the `run`/`rebuild`
  cancels it properly. For an instance with no container:
  [What still runs](#what-still-runs).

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

1. Refuse an in-flight instance (even forced). Then, before anything is
   torn down (`preflight`): without `--force`, refuse if the base repo
   fails `check_repo` or a worktree is dirty; next, list the containers of
   its [runtime](../runtimes.md#backend). One that doesn't answer or isn't
   installed stops `rm`, as the record is what says where the container is.
   With `--force`, which also discards uncommitted changes, it is a
   warning, the rest goes on and the container, services, network and
   volumes stay there. It is a warning without `--force` too for an
   instance that failed at `preparing` (`never_had_a_container`): only a
   first `run` records that phase, and it ends before the container. Not at
   `building`, where a failed `rebuild` of an instance ends up as well.
2. Decide the branch before teardown, as the worktree's HEAD is the only
   record of the branch it ended on and goes with the worktree
   (`branch_plan`: the worktree's current branch, never
   the remote's default; plus the recorded one if it is an ancestor). With no
   flag: a pruning fetch of origin (`fetch_prune`, through
   `fetch_trusted_origin`: only the trusted URL, see
   [mounts and state](mounts-and-state.md#trusted-origin); offline or
   untrusted, the last-fetched refs decide, and a stale ref only ever makes
   `rm` ask more, never delete more), delete (`-D`: unmerged commits go too,
   the decision having been made) when in sync with or
   gone from the remote, else ask (off a TTY: keep; `--fail-on-ask` exits 3 for the
   daemon's confirm round).
3. Remove the container, isolated services and instance network
   (`remove_container`, by persistent id, as their names and labels carry the
   id rather than the possibly renamed key; global services are shared and
   left to `gc`); per-instance volumes (docker-in-docker's `/var/lib/docker`
   dies with the instance, `rebuild` never comes through here, and they go
   after the container as runtimes refuse to delete a volume in use); the recorded `bind_dirs`,
   per-instance caches included (`remove_bind_dirs`: only a path still
   resolving to itself, not a
   symlink, strictly inside the instance's `config_dir` and not
   `shared-volumes/` itself; anything else is kept with a warning; a shared
   container may still write under `shared-volumes/`, so nothing is followed:
   a symlink is refused, and `remove_dir_all` unlinks symlinks inside a dir
   rather than following them, std walking with `openat`/`unlinkat` and
   `O_NOFOLLOW`, CVE-2022-21658); the
   ssh-agent link (worthless without its instance, `run` recreates it, `gc`
   sweeps any that outlive a crashed `rm`); `folders` worktrees (detached,
   no branches to offer, then their `<id>.folders/` parent dirs once empty);
   the worktree; the branch if decided. A failure keeps the instance in
   state so `rm` can be retried, unless forced; a worktree a previous pass
   already removed, or deleted by hand, is pruned rather than removed
   (`remove_or_prune`), since a second `git worktree remove` fails. After
   a forced `rm` that left the worktree, its branch stays: `branch -D` fails
   on a checked-out branch anyway.
4. Drop the record by `instance_id` on the current file (a rename since the
   load moved the key, and saving the snapshot would drop what other
   commands recorded since), delete the build log, archive the
   instance's Inbox threads (read-only: it can never send again, and ids are
   never reused, so they stay as history until retention drops them), drop
   the permission answers `access.json`
   keeps for it (`answers::forget_instance`) and the kinds `replaced.json`
   records for it (`replaced::forget_instance`). A failure in any only warns:
   the instance is already removed.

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
