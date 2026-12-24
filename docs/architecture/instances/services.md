# Services

Containers a sandbox depends on (databases, caches) declared under
`[services.*]` and listed in a sandbox's `services`. Read before touching
service creation, networks, `gc` or `service ls`. Field reference:
[config-toml-spec](../../../skills/config-toml-spec/SKILL.md).

Code: `src/commands/services.rs` (`project_id`, `network_name`,
`instance_network`, `service_container`, `isolated_service_container`,
`ensure_services`, `ensure_service`, `service_image`, `build_args`,
`service_run_args`, `prefer_same_host_ports`, `check_port_conflicts`,
`ensure_network`, `service_refs`, `gc`, `rebuild`, `ls`),
`src/commands/subnet.rs` (`host_nets`, `conflict`, `free_subnets`),
`src/commands/stop.rs`
(`service_containers`), `src/commands/rm.rs` (`remove_container`),
`src/snapshot.rs` (`service_rows`).

## Scope and naming

All names carry `project_id` (8 hex chars of the config root's hash), so two
roots don't collide; a collision (32 bits: about 1 in 4 billion per pair)
is accepted. Isolated names use the instance's persistent
`instance_id`, so a renamed instance still owns its services.

| scope | container | network |
|---|---|---|
| `isolated` (default) | `devsandbox-svc-<project>-<instance_id>-<name>`, one per instance | `devsandbox-net-<project>-<instance_id>` |
| `global` | `devsandbox-svc-<project>-<name>`, one per config root | `devsandbox-net-<project>` |

Isolated services run on their instance's runtime, global ones on the
default runtime; an instance on another runtime can't use a global one
([runtimes](../runtimes.md#backend)). `gc` and `ls` read the default
runtime only.

Labels: `devsandbox.service`, `devsandbox.project`, `devsandbox.scope`,
`devsandbox.instance` (isolated only), `devsandbox.config_hash`,
`devsandbox.build_hash`. Every lookup (stop, rm, gc, rebuild, ls) goes by
labels, never by stored refcounts ([why](decisions.md#service-scope)).

Services have no `extends`; a sandbox inherits `services` entries from
templates because arrays concatenate under `extends` (see
[config](../config.md#extends-and-deep_merge)).

## ensure_services

Called by `materialize` (before the instance container is created), by
`start`, and by `service rebuild`. For each listed service:

1. `resolve_service` (exactly one of `image` / `build`).
2. Create the scope's network if missing (`ensure_network`, see
   [networks](#networks)).
3. `ensure_service`: under a fleet worker's policy (`Policy::for_dir`),
   the service is checked first (`Policy::check_service`). Exists → warn
   on drift, `start` if stopped; absent → create. Creating first decides
   the service's [GPU](#gpus) flags; under a policy, `ports` without a
   host address publish on loopback only (`worker_policy::loopback_publish`).
   It prefers the same host port for bare `-p` specs when it's free
   (`prefer_same_host_ports`: nobody wants `5432` on a random port when
   `5432` was available), fails early if another running container
   publishes a requested host port (`check_port_conflicts`), builds a
   `build` service into `devsandbox-img-svc-<project>-<name>`
   (`service_image_tag`; `build_args`, shared with sandbox builds), then
   `run -d` on its network with `env`, `ports`, the GPU flags, `command`,
   its argv checked by `key_guard::check_argv` and the policy's
   `check_run`.

The free-port probe is best effort: std's `TcpListener` sets
`SO_REUSEADDR`, which on macOS lets a wildcard bind coexist with a
loopback listener, so it also tries to connect; the runtime has the final
say.

It returns the networks the instance joins and the `ServiceEndpoint`s
(`alias` = service name) it must resolve.

## GPUs

A service takes the sandbox's `hostRequirements.gpu` (a devsandbox
extension; its other `hostRequirements` keys are ignored, unwarned).
`ensure_service` runs the sandbox's decision, `commands::run::gpu_decision`
with the service's name (see [lifecycle](lifecycle.md#gpus)), before the
image is built or pulled, the worker policy the one for the config dir
(`Policy::for_dir`). A required GPU the runtime or the policy can't give
fails the whole `run` (or `start`, `rebuild`, `service rebuild`) naming
the service; an optional one is a warning and the service runs without.
`service_run_args` puts the flags right before the image, for `global`
and `isolated` services alike; a recreated service decides again. On a
fleet worker, `Policy::config_refusals` refuses a listed service's
required GPU without `[allow] gpus = true`, so it is a
[tie](../daemon/fleet.md) as the sandbox's own is. A changed
`hostRequirements` is drift like any changed service definition
(`config_hash`): warned, applied by `service rebuild`.

## Networks

`ensure_network` creates a missing network with the runtime's own subnet
pick, then checks that pick against what the host reaches (`host_nets`):
every up non-default route and every gateway in `/proc/net/route` (Linux),
and the non-loopback nameservers of `/run/systemd/resolve/resolv.conf` and
`/etc/resolv.conf`. A rootless runtime can't see the host's routes, so it
can hand out a range that covers the LAN (`192.168.0.0/20` on a
`192.168.1.0/24` LAN). The empty bridge's route then takes the host's
gateway and DNS away from every container. The network's own bridge route,
which rootful runtimes add to the host, equals its subnet exactly and
doesn't count (`conflict`).

On overlap, the network is removed and recreated with `--subnet` set to the
first `/24` of `10.200.0.0/16` (`subnet::FALLBACK`) that is clear of the
host and of every existing network's subnet (`free_subnets`). It tries up
to 3 candidates (a concurrent create may take one first), warns with the
conflicting route, gateway or nameserver, and fails, pointing at the
runtime's `default-address-pools`, when none works. Subnets come from `Backend::network_subnets`; Apple `container`
reports none, so the check is skipped there.

## Reaching a service

A sandbox reaches a service as `<name>:<port>`.

- docker/podman: the service runs with `--network-alias <name>`
  (`service_alias_args`); the sandbox joins its first network at `run` and
  the rest via `network connect`.
- Apple `container`: all networks at `run`; `wire_service_dns` writes each
  service's IPv4 into the sandbox's `/etc/hosts`, after `run`, on every
  `start` and on `service rebuild`.
- docker, sandbox under gVisor: all networks at `run`, and
  `wire_service_dns` writes `/etc/hosts` and `/etc/resolv.conf`
  ([below](#under-gvisor)).

See [runtimes](../runtimes.md).

### Under gVisor

A sandbox with `isolation = "gvisor"` can't reach docker's DNS on its
services' networks ([why](../runtimes.md#gvisor)).
`Dockerlike::wire_service_dns` is called where it is for every runtime
(after `run`, on every `start`, on `service rebuild`) and reads from the
container itself whether to act: `inspect`'s `HostConfig.Runtime` is
`runsc`. Then:

1. Each service's IPv4, from `inspect`, on a network the sandbox is on
   too. A service that shares no network with it was added to the config
   after the sandbox was created: a warning naming `rebuild`, and the
   others are still wired. One that has no address (it isn't running) is
   an error.
2. The nameservers. A throwaway container from the sandbox's own image, under
   runsc and on docker's default network, prints its `/etc/resolv.conf`,
   where docker puts servers a container can reach. This host's own file
   isn't read: the engine may be on another one.
   `names::resolv_conf` keeps `nameserver` lines holding an IP address
   and plain `search`, `domain` and `options` lines, and drops the rest. A
   loopback nameserver is dropped too; none left is an error.
3. One root exec rewrites `/etc/hosts` (`names::hosts_script`, one line per
   alias, replaced when it is there) and `/etc/resolv.conf` (over stdin),
   in place: both are mounts docker makes.

An error fails the `run`, `start` or `service rebuild`. docker writes both
files again at each container start, which is why `start` rewires.

The services themselves run on the engine's ordinary runtime, outside
gVisor.

## Lifecycle with the instance

- `stop`: stops the instance container, then its isolated service
  containers (found by `devsandbox.project` + `devsandbox.instance`).
  Global services keep running.
- `start`: starts the container, then `ensure_services` (recreating any
  missing service) and `wire_service_dns`. When the config no longer
  resolves, it bare-starts the container and its labelled isolated services.
- `rm` (`remove_container`): removes the container, its isolated services
  and its instance network. Global services are left to `gc`.

## gc

`devsandbox gc [--force]`, per config root. References are derived from state
plus the runtime (`service_refs`): instances whose sandbox exists in this
config and whose container is running, or that are mid-`run` (in flight).

- Removes this project's service containers not referenced: a global one no
  live instance lists, an isolated one whose instance isn't live or no longer
  lists it.
- Network sweep: lists network names (`Backend::network_names`), dropping
  `devsandbox-net-<project>` when no live instance uses a global service
  and each `devsandbox-net-<project>-<id>` whose instance isn't live, either
  only once no container, stopped ones included, is attached
  (`Backend::network_in_use`; docker would otherwise remove a network from
  under a stopped container). A failed `network rm` is a warning.
- Also reaps orphaned shell-history dirs under
  `shared-volumes/history/` and per-instance cache dirs under
  `shared-volumes/caches/` (`gc_caches`; both confirmed per entry unless
  `--force`, ids matched on the persistent id across every config root, and
  neither following a symlink, as a container that can write `shared-volumes/`
  could otherwise point one at any host dir and have its contents deleted)
  and per-instance bind dirs from the host's bind-dir record
  (`gc_bind_dirs`, [mounts and state](mounts-and-state.md#what-run-mounts)).
  An entry is orphaned when no instance in `state.toml` has its path in
  `bind_dirs`, its state key, or its `instance_id` (`bind_dirs::orphaned`:
  an instance re-created under that id mounts the leftover dir without
  recording it). An orphan of this config root is deleted with `rm`'s
  checks (`commands::rm::inspect_bind_dir`: inside the config dir,
  resolving to the recorded path, not a symlink; a refusal is a warning),
  confirmed per entry unless `--force`, and checked against a freshly
  read `state.toml` right before the delete. Its entry goes once the dir
  is gone; the record keeps an entry whose path exists again by then (a
  `run` re-created it). An orphan whose dir is missing is dropped
  silently, whatever its root, if its root still resolves; under a root
  that no longer resolves (moved, unmounted) the entry is kept and its
  dirs aren't reaped. An entry refused because its path is a symlink or no
  longer resolves to itself is dropped after the warning (nothing behind
  it can be reaped safely, `Refusal::permanent`); one refused otherwise,
  or whose delete failed, is kept with a warning. Also reaps
  dangling `<data-dir>/devsandbox/agent/<id>.sock` links (left by an `rm`
  that crashed midway; no prompt, as a dangling symlink carries no data),
  and drops the entries of `replaced.json` whose instance id isn't in
  `state.toml`, read again right before the write (`gc_replaced`,
  [broker](../credentials/broker.md#replaced-tokens); no prompt, a
  failure or a replaced unparseable file a warning).
  `rm` keeps history so it survives rebuilds; this is the explicit reaping
  path.

"Live" means running: a stopped instance's isolated service containers are
collected too; its next `start` recreates them from scratch via `ensure_services`.

## service ls

`devsandbox service ls [--json]`: `NAME SCOPE SOURCE PORTS USED BY STATUS`
for every service in the config, built from `snapshot::service_rows`, the
same rows the dashboard's Services view uses. A runtime that's down is data:
the error goes to stderr and statuses read `missing`.

## service rebuild

See [rebuild and drift](rebuild-and-drift.md#service-rebuild).

Limitations: [status.md](../../status.md#instances)
