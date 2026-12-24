# Rebuild and drift

How devsandbox notices that a container no longer matches the config, and
how `rebuild` and `service rebuild` bring it back in line. Read before
touching the hashes, the drift rule or either rebuild.

Code: `src/commands/mod.rs` (`container_drift`, `drift_decision`),
`src/commands/rebuild.rs` (`rebuild`, `needs_rebuild`, `recreate`,
`resolve`, `resumable`), `src/commands/services.rs` (`rebuild`,
`ensure_service`), `src/commands/run/mod.rs` (`run_container`,
`warn_on_drift`, `materialize`), `src/snapshot.rs` (`listed_drift`,
`Drift`), `src/config.rs` (`sandbox_hash`, `build_hash`,
`sandbox_build_inputs`, `BuildInputs`).

## Labels

Every instance and service container is created with
`devsandbox.config_hash`, `devsandbox.build_hash` and
`devsandbox.build_parts` labels. `build_parts` holds the build inputs' hashes
one by one, `<part>=<hash>` joined with `;` (`config::encode_build_parts`;
`%`, `;` and `,` in a part name are percent-escaped, as docker's `ps`
listing joins labels with `,`). How each hash is computed (merged table
minus the keys that apply without recreating the container; dockerfile
contents, local-feature contents and cached OCI feature digests) is in
[config.md](../config.md#hashing). The build context is not hashed;
`rebuild --force` covers changes there and devsandbox-side changes the
hashes can't see (rc wiring, mount layout).

## The drift rule

`drift_decision(config_label, expected_config, build_label, parts_label,
expected_build)` is the one rule every site shares. It answers a
`snapshot::Drift` or none:

- config drift: the label is present and differs;
- build drift: the label is present, the expected build hash is non-empty,
  and they differ;
- `kind` is `config`, `build` or `both`; on a build drift, `parts` lists the
  parts whose hash differs between the `build_parts` label and the current
  inputs (moved, added or removed), empty without the label.

A missing label (older container, image-based sandbox) or an empty expected
build hash is never drift ([why](decisions.md#drift-by-hash-labels)).
`container_drift` reads the labels through the runtime; the snapshot
(`listed_drift`) applies the same rule to labels already in the `ps`
listing, so the dashboard and `service ls` pay no per-container inspect.
A service row merges its containers' drifts (`Drift::merge`). `Drift`'s
`Display` (`build changed (dockerfile, ghcr.io/…/gh:1)`) is the reason every
site prints.

Sites:

- `start` → `warn_on_drift`: warns with the reason and suggests
  `devsandbox rebuild <name>`, then starts anyway.
- `ensure_service` (an existing service container on `run`/`start`): warns
  with the reason; the container is not recreated.
- `rebuild` → `needs_rebuild`, which prints the reason before recreating.
- the snapshot: `drift` (a `Drift`, `null` when none) on instance and
  service rows, which `ps --json` prints and the dashboard shows in the
  detail panel; the instance picker hints it.
  In the dashboard, `s` on an exited, drifted instance runs a detached
  `rebuild` instead of a start; so does `s` on an instance whose container is
  missing.

`run` never reuses a container: an existing instance name is refused (see
[lifecycle](lifecycle.md)).

## rebuild

`devsandbox rebuild <name>` (alias `recreate`; `--all`, `--force`,
`--reprobe`) recreates an instance's container from the current config while keeping its
identity and working tree:

1. Refuse an instance still in flight. A `failed` one is always rebuilt
   (that's its retry), unless its `run` was interrupted before the worktree
   existed (`resumable`).
2. `resolve`: the instance's `project` must match this config root's
   `project_id` and its sandbox must still resolve, else bail (unlike
   `start`, which falls back to a bare container start).
3. `needs_rebuild`: refreshes the sandbox's OCI features first
   (`features::refresh_oci`, warning on a failure), so a tag moved
   upstream is drift; then the shared rule, plus one rebuild-only case: no
   `config_hash` label (container gone or removed by hand) means rebuild.
   It's the only worktree-preserving way back. No drift and no `--force`:
   no-op with a message. `--reprobe` (probe the runtime's identity mode
   afresh, [identity](identity.md)) is not drift: without drift it needs
   `--force` to recreate anything.
4. `checkout_switch`: the sandbox's `checkout` against the one the
   instance's `folder` was created with (`run::clone::switch`); a
   worktree instance, or a new base another instance binds directly, is
   refused here, the container left ([worktrees](worktrees.md#clones)).
5. `recreate`: check the [isolation](lifecycle.md#isolation) and
   that its runtime answers; a refusal leaves the container. `remove_force` it, apply the switch to the
   record (`run::clone::apply`), then `run::materialize` with the recorded
   folder, base folder, checkout, worktree, branch and `branch_created`,
   under a `Tracker` in phase `building`, output into the instance's build
   log.

Kept: instance name and `instance_id`, its
[runtime](../runtimes.md#backend) whatever the default is now, worktree and branch (the folder
too, unless `checkout` switched it between the checkout and its clone), recorded
`volumes` (per-instance volumes are only deleted by `rm`), shell history,
`${instance}`-anchored host paths, the recorded dispatcher and `extra_env`.
Refreshed from config: workspace, `remoteEnv`, the identity plan (exec
user and `HOME`, [identity](identity.md)), the `.code-workspace` file,
mounts, services, lifecycle commands.

A failure is never rolled back: the instance stays `failed` with its
worktree for another `rebuild` or an `rm`. Ctrl-C marks it failed
("cancelled"). `--all` skips in-flight/failed instances, ones that don't
resolve here and refused `checkout` switches, with a note, instead of
aborting the batch.

## service rebuild

`devsandbox service rebuild <name>` recreates a service's containers and
rewires running sandboxes in place, with no sandbox restart on any runtime:

1. List the containers of the default runtime and of the others this
   project's instances are recorded on (`services::project_runtimes`), then
   plan each runtime from it (`rebuild_plan`): the containers labelled with
   this `devsandbox.project` and `devsandbox.service`, and the instances
   there that reference the service and aren't known to be stopped (as `gc`
   decides it, see [services](services.md#gc)). When several runtimes would
   each get a container publishing the same fixed host port, and don't all
   publish it already, it is an error and nothing is removed
   (`port_wanted_twice`).
2. One runtime at a time, remove those containers. For each of its
   instances: `ensure_services` recreates the container (rebuilding a
   `build` service's image, fresh labels), then `wire_service_dns` re-points
   the live sandbox. On docker/podman that's a no-op: the network alias
   follows the new container. On Apple `container` it rewrites the
   sandbox's `/etc/hosts` in place. An instance whose own container isn't
   made yet gets its service back and is wired by its own `run`.
3. A `global` service nobody running references there is recreated on that
   runtime too. With no container anywhere, one is made on each runtime an
   instance using it is on, else on the default; not when a runtime
   couldn't be listed, as it may have one.

With a single runtime, the first error ends the command. With several, a
failure is a warning, the other instances and runtimes are still done, and
the command exits with an error (`services::Sweep`).

Isolated services of stopped instances are just removed; their next `start`
recreates and rewires them. A rewire failure is an error naming the
instance. Recreating rather than restarting is what applies a dockerfile
edit. See [services](services.md).

Limitations: [status.md](../../status.md#instances)
