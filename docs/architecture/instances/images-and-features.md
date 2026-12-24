# Images and features

How a sandbox's image is produced: the base image or build, the derived
feature image with its generated Dockerfile and entrypoint chain, and what
features ask of the container. Read before touching image builds or
devcontainer `features` support.

Code: `src/commands/run/image.rs` (`image_for`, `base_image_for`,
`sandbox_image`, `features_image`,
`build_features_image`, `generate_dockerfile`, `install_wrapper`,
`feature_env_file`, `builtin_env`, `entrypoint_wrapper`,
`entrypoint_dockerfile`, `features_build`, `feature_container_opts`,
`privileged_decision`),
`src/features.rs` (`FeatureSource`, `resolve`, `fetch_into`,
`install_order`, `feature_issues`, `local_features_fingerprint`,
`build_context_dir`, `build_context_name`, `FeatureMetadata`),
`src/commands/services.rs` (`build_args`, `project_id`), `src/commands/run/mod.rs` (`container_command`),
`src/build_log.rs`, `src/commands/run/claims.rs` (`wire`,
`warn_foreign_files`), `src/credentials/instance.rs`.

## Base image

`base_image_for`: `image` as-is, or `build` (requires `build.dockerfile`)
built with `services::build_args` (the same argv builder services use:
`-f`, `--build-arg`, `--target`, `--cache-from` where the runtime supports
it, `build.options` verbatim, context default `.` relative to the config
dir) and tagged
`devsandbox-img-<project>-<sandbox>` (`sandbox_image`). The build runs on
every `run`/`rebuild`; the runtime's layer cache makes it cheap.

`<project>` is the config root's `services::project_id` (8 hex chars of
the canonical root path's hash, the same key that scopes networks and
service containers), so two roots with a same-named sandbox (two
checkouts of one config, a control plane's config next to a local one) build into
tags and build contexts of their own.

## Feature image

When the sandbox has enabled `features`, `image_for` builds a derived image
`devsandbox-feat-<project>-<sandbox>` (`features_image`) on top of the
base. Its own `feat-` head keeps it apart from every sandbox's
`img-<project>-` build tag and every service's `img-svc-` one
(a project id is 8 lowercase hex chars, `svc` isn't hex, and the
fixed-length, `-`-free id ends at a known offset, so the rest is the name
exactly), where a `-feat` suffix would give
sandbox `foo-feat`'s build and sandbox `foo`'s feature image one tag. Layout mirrors the
official devcontainers CLI.

1. Each entry: options from the config value (`true`, a version string, or a
   scalar table; `false` skips it), `FeatureSource::parse`, `resolve`.
2. `install_order`: topological sort on `installsAfter` (matched by ref
   without tag, else bare id, as loosely as the official CLI; an entry
   not in the requested set is a soft dependency, ignored; cycles
   error), alphabetical tie-break by full ref among ready features.
   Metadata is tolerant of unknown fields, and of an option only its
   `default` is acted on.
3. A fresh build context at
   `<cache>/devsandbox/features/build-<project>-<sandbox>/`
   (`build_context_name`): the builtin env
   (`_CONTAINER_USER`, `_REMOTE_USER`; `_*_HOME` appended in the image), and
   per feature `<idx>-<id>/` with its files, `devcontainer-features.env`
   (metadata defaults overridden by config values, names via `safe_id`) and
   `devcontainer-features-install.sh` (banner, sources both env files,
   runs `install.sh`).
4. `generate_dockerfile`: `FROM <base>`, `USER root`, per feature its
   `containerEnv` as `ENV`, `COPY` and `RUN` the wrapper; `USER
   <containerUser>` last if set. `_REMOTE_USER` is `remoteUser`, else
   `containerUser`, else `root` (no image-user introspection).
5. `features_build`: `build -t <tag> --label devsandbox.updates=<json> -f
   <Dockerfile> <context>`. The label (`updates::LABEL`, `updates::baked`,
   `updates::to_label`) lists every enabled feature's
   [updates](#running-an-update) as `{ "feature", "name", "mount",
   "source", "command", "every" }`, `source` the feature mount's source
   unresolved (`${sharedVolumes}/…`), `every` in hours, sorted by name,
   every `$` written `\u0024` (podman expands `$…` in a label value); it's
   set (to `[]` when none) on every features build, so a base image's own
   label never shows through. It's what the image's updaters are, whatever
   the feature declares since.

## Feature sources and cache

- **OCI** (`ghcr.io/…/node:1`): fetched with `curl` (anonymous bearer
  token, manifest, the `application/vnd.devcontainers.layer.v1+tar` layer),
  extracted via a temp dir renamed into
  `<cache>/devsandbox/features/<registry>/<path>/<tag>/`
  (`$XDG_CACHE_HOME`, else `~/.cache`), the layer's digest written beside
  it (`.devsandbox-digest`). Every fetch (`run`, `rebuild`'s drift check and
  `materialize`) asks the registry for the tag's layer digest and swaps in a
  fresh extraction when it moved (`features::refresh`), at most once per
  5 minutes per tag across processes (`.<tag>.checked`, the last check's
  time); an unreachable registry with a cached entry warns and uses it.
  A concurrent fetch that lost the rename race keeps the winner's entry.
  Small requests are capped by time (curl's `--max-time`); blob
  downloads use a stall guard instead (`features::download_blob`: curl's
  `--speed-limit 1 --speed-time 30`, under 1 B/s for 30 s), so large
  layers can finish.
  `start` reads the cache only (`features::resolve_cached`). A moved digest
  changes the build hash, so every instance built from the old one drifts.
- **Local** (ref starting `./`, `../` or `/`): a folder with the same
  layout, resolved against the config dir, read in place, no cache.

`feature_issues` reports bad refs and missing local folders without network
(for `ls` and the dashboard).

## Entrypoint chain

Feature `entrypoint`s are baked at build time. If any enabled feature has
one, a second metadata-only build on the same tag reads the image's own
`ENTRYPOINT` (`Backend::image_entrypoint`, since a Dockerfile can't reference
its parent's), copies `devsandbox-entrypoint.sh` to
`/usr/local/share/devsandbox-entrypoint.sh`, and sets `ENTRYPOINT
["/bin/sh", <wrapper>, <image entrypoint…>]` (through `/bin/sh` so the
wrapper needs no exec bit: `COPY` mode handling differs between builders). The wrapper runs each feature
entrypoint in install order (a failure prints a warning to the container log
and continues), then `exec "$@"`: the image's own entrypoint, then the
container command.

The container command is always
`sh -c '[ -x <devsbd> ] && <devsbd> boot & exec sleep infinity'`
(`container_command`): it keeps the container alive and, once the helper is
installed, runs its boot hook on every start. The `devsbd` helper is not
baked into any image; `materialize` installs it by `exec` after the
container is created ([helper](../helper/)). The image's entrypoint must
`exec "$@"` or `sleep infinity` never runs.

Differences from the devcontainers CLI, which builds the chain at run time
(`docker run --entrypoint /bin/sh -c '<script>'`): the image's own
`ENTRYPOINT` always runs after the feature entrypoints (the CLI drops it
unless `overrideCommand: false`; devsandbox ignores `overrideCommand`), and
a failing feature entrypoint logs a warning instead of continuing silently.
Order (install order) and the lack of arguments are the same.

## What features ask of the container

`feature_container_opts`, at `run`/`rebuild`:

- `mounts`: `${…}` substituted (`${devcontainerId}` = instance id, so a
  volume named with it is per-instance and `rm` deletes it). A sandbox mount
  on the same target wins, so the config can swap e.g.
  docker-outside-of-docker's hardcoded `/var/run/docker.sock` source for a
  rootless socket path. A missing bind source under `${sharedVolumes}` is
  created like a config mount's (`creatable_feature_source`: devsandbox's own
  state, e.g. a feature's per-instance dirs; no `..` hop out of it, so a
  feature can't make devsandbox create arbitrary host paths). Skipped with a warning: unknown
  variable, any other missing bind source (creating it would hand the
  container an empty stub instead of a clear signal), a file bind on a runtime without
  file binds. The target of one of the feature's own updates is mounted
  read-only, and so is each one `customizations.devsandbox.readonlyMounts`
  lists.
- `privileged`: OR-ed with the sandbox's `privileged` (`false` can't veto a
  feature). Skipped with a warning where the runtime has no `--privileged`;
  an error under `isolation = "gvisor"`
  ([lifecycle](lifecycle.md#isolation)).

- `customizations.devsandbox.credentials`: the feature's credential
  claims (`FeatureMetadata::credentials`), collected for `run`
  ([below](#credential-claims)).
- `customizations.devsandbox.updates`: the feature's updates
  (`FeatureMetadata::updates`, `updates::from_customizations`), a list of
  `{ "name", "mount", "command", "every" }`. `name` is
  `[a-z0-9][a-z0-9-]*`, at most 32 bytes, the key the config's `updates`
  table and the CLI use, so one namespace across a sandbox's features
  (an image whose label lists a name twice runs neither). `mount` is the target of one of the feature's
  own `mounts`, which must be a bind of a dir under `${sharedVolumes}/`
  (no `..`, no `${instance}` or `${devcontainerId}`, no
  `sourceKind = "file"`; created as a dir whatever its name): the one dir
  the update writes. Every sandbox mounts it
  read-only whatever the mount says (`feature_container_opts`): the
  feature schema's mounts have no `readonly`. `command` is an argv run in the feature's image,
  `command[0]` an absolute path. `every` is `<n>h`, `<n>d` or `<n>w`
  (`updates::parse_duration`), default `7d` (`updates::DEFAULT_EVERY`).
  Unknown fields, a bad entry or a name declared twice fail the feature's
  parse. [Running an update](#running-an-update) below.
- `customizations.devsandbox.readonlyMounts`: a list of targets of the
  feature's own `mounts` (as written, before `${…}` substitution) mounted
  read-only, as a config mount with `readonly = true`, unless a sandbox
  mount on the same target overrides it
  (`features::readonly_mounts` marks them in `FeatureMetadata::mounts` at
  parse, so `feature_container_opts` renders `readonly`): the feature
  schema's mounts have no `readonly`. A mount already read-only stays so;
  an unlisted one is unchanged. A target that isn't one of the feature's
  mounts, one listed twice, or a value that isn't a list of strings fails
  the feature's parse.
- `customizations.devsandbox.endpoints`: the feature's endpoints
  (`FeatureMetadata::endpoints`, `endpoints::from_customizations`), an
  object `{ "<name>": { "socket": "/abs/path" } }` or
  `{ "<name>": { "command": ["/abs/program", "arg", …] } }`: a name a
  client asks for and the in-container socket it reaches, or the command
  spawned for each stream (`endpoints::Via`), its stdin and stdout the
  stream. `name` is `[a-z0-9][a-z0-9-]*`, at most 63 bytes
  (`endpoints::check_name`); exactly one of `socket` and `command`;
  `socket` an absolute path without `..` or NUL; `command` 1 to 64
  strings of at most 4 KiB, 32 KiB in all, the program an absolute path,
  no NUL (`devsbd::endpoint::check_command`). A command runs as
  `devsandbox exec` runs one: in the instance's workspace as the identity
  plan's exec user (`state::Instance::remote_user`,
  [identity](identity.md#the-plan); under `identity = "host"`, root on
  rootless docker, where root is the host user), which may differ from
  the config's `remoteUser`; with none
  recorded, as the helper's own user (root when the container runs as
  root, as `_REMOTE_USER` falls back to `root`); with `devsandbox exec`'s env (remoteEnv, git's
  env, its home, the ssh agent socket) and `DEVSANDBOX_CALLER` the caller
  (`user`), and is killed when its stream ends
  ([helper](../helper/in-container.md#devsbd-daemon)). `caller`
  (`endpoints::CallerLine`, optional, socket endpoints only) is `line`
  (the default: devsandbox writes the caller line first) or `none` (no
  caller line: the client's bytes are the first the socket reads, for a
  server whose protocol owns them, e.g. a WebSocket upgrade). Unknown
  fields or a bad entry, a `caller` other than those two strings or on a
  command endpoint included, fail the feature's parse. `feature_container_opts` gathers every
  enabled feature's (`endpoints::collect`): one name declared by two
  features fails `run`, naming both. The result, in name order, is
  recorded as `state::Instance::endpoints` and replaced by each
  `rebuild`; the snapshot carries the names (`InstanceRow::endpoints`).
- `onCreateCommand`, `updateContentCommand`, `postCreateCommand`,
  `postStartCommand`, `postAttachCommand`: parsed as the sandbox's
  (`config::LifecycleCommand`: a string, an argv array, or an object of
  named commands). `feature_container_opts` hands `run` the enabled
  features in install order (`FeatureContainerOpts::ordered`); per hook,
  each feature's command runs before the sandbox's own, named after the
  feature ([lifecycle](lifecycle.md#materialize)). `postStartCommand`
  runs the same way on `start` and in the boot hook, `start` reading it
  from the features as they resolve then from the cache, with no network
  (`features::resolve_cached`), as it reads the sandbox's from the config.
  A new tag in the config or a changed local folder drifts
  ([rebuild and drift](rebuild-and-drift.md)); a mutable OCI tag
  re-pulled into a cleared cache doesn't, and `start` then runs the
  re-pulled feature's commands.

Other metadata (`capAdd`, `init`, `dependsOn`, …) is not applied.

## Running an update

`devsandbox update <name> [args…]` (`commands::update`,
[reference](../../reference/update-cli.md)) runs a declared update now.
The command runs in a container from a features image built with the
feature, never on the host ([why](decisions.md#feature-updates)): the
newest image among the config's sandboxes whose
`devsandbox.updates` label lists the update (`features_image`,
`Backend::image_labels`, `Backend::image_created`), with the `mount`,
`source` and `command` that label gives, re-checked like a feature's
(`updates::from_label`). A feature release that moves its updater thus
never reaches an image built before it. No image listing it is refused:
naming `devsandbox rebuild <sandbox>` when a sandbox's features declare
it now but its built image doesn't list it, `devsandbox run` when none is
built.

The container is thrown away (`--rm`), never pulled, on the default
network, under the sandbox's identity plan (`plan_for`, `create_args`),
with the update's dir, the label's `source` at `mount`
(created under `shared-volumes/` like a feature mount's), as its only
bind, read-write. Every sandbox mounts that dir read-only, so only the
update can change what they run. `command[0]` replaces the image's
entrypoint; `command[1..]` and the CLI's args follow the image. The argv
passes `run`'s guards (`key_guard::check_argv`, `binds::check_argv`,
`worker_policy::enforce_argv`). A successful run's time is
`State.updates[<project id>][<name>].ok`. The daemon runs each declared
update on schedule ([daemon/updates.md](../daemon/updates.md)).

## Credential claims

What a feature's claim (`credentials::claim`; the contract is
[claims](../credentials/claims.md))
turns into on the instance, in `materialize` once the identity plan is
known (`claims::wire`, the pure parts in `credentials::instance`):

- **Native claims** (`claims::with_native`): `run` adds each built-in
  `credentials::builtin::native` lists to the features' claims with no
  feature, under the reserved wiring label `instance::NATIVE_WIRING`
  (`devsandbox`, which no feature reference can be: every one holds a
  `/`), unless `native::skip` answers a condition, the first that holds
  of:
  - hard: not unix or no embedded helper; a placed instance (a
    placement id, or a config root under the fleet dir,
    `worker_policy::fleet_root_of`); a `credentials.toml` that exists
    but can't be read or parsed (`home::load`), or no data dir to find
    it in;
  - soft, checked only while no feature's `intercept` claim and no
    cache host already gives the instance the shared proxy port
    (`native::intercepted`): a proxy variable
    (`instance::PROXY_VARS`, `NODE_USE_ENV_PROXY`) or one of
    `instance::CA_VARS` set non-empty in the image `ENV`,
    `containerEnv` or `--env` (the wiring would replace it), or set to
    anything in `remoteEnv` (it goes around the wiring on every exec);
    or a proxy the runtime injects (`native::injected`): for docker,
    the client config's `proxies` (`$DOCKER_CONFIG/config.json`, else
    `~/.docker/config.json`), the entry of the daemon host, else
    `default`, with any of `httpProxy`, `httpsProxy`, `allProxy`,
    `noProxy` non-empty; the daemon host is `DOCKER_HOST`, else the
    active context's endpoint (`DOCKER_CONTEXT`, else the config's
    `currentContext`, read from `contexts/meta/`), else the default
    socket, as docker's CLI resolves it. For podman, any of
    `http_proxy`, `https_proxy`, `ftp_proxy`, `no_proxy` (either
    case) non-empty in devsandbox's own env, which podman passes in.

  A condition drops every native kind at once (they share the
  intercept); `access.<kind>.enabled` decides per kind (`native::wired`):
  `false` never adds it, `true` adds it past a soft condition with a
  warning naming it, and past a hard one never (a warning says why). A
  skip is noted once per run, naming the condition and
  `access.<kind>.enabled`, but for not unix or no helper, which is
  silent. A native claim added is wired whatever the home holds, and
  recorded `InstanceClaim::native`. A feature naming the kind joins its
  wiring as for any built-in, and keeps its claim when the native
  wiring is skipped. Messages word the label as "devsandbox's `<kind>`
  wiring" (`instance::wiring_label`). Why:
  [decisions](../credentials/decisions.md#native-claims).
- **Which apply** (`instance::select`, into `instance::Selected`): a
  second feature claiming a kind another feature claims is refused,
  naming both, and so is a second `intercept` claim of an upstream
  another intercept claim has (the broker picks a connection's claim by
  its host), naming both features. A built-in claim's kind
  ([providers](../credentials/providers.md)) is the exception: every
  feature naming it adds its wiring to the one claim (`Selected::wirings`,
  `InstanceClaim::features`, `InstanceClaim::builtin`), and two wirings
  setting one env var (`phantom.env` or `ca.env`) or writing one phantom
  file are refused, naming both features. Off unix every claim is
  skipped with a warning (no daemon). On an instance placed here by
  another member (its config root under the fleet dir,
  `worker_policy::fleet_root_of`) its base-URL claims are skipped with a
  warning, and so is every claim when the run carries no placement id
  (`Instance::placement`, `run --placement`). No native wiring is added
  there (`native::skip`); a feature wiring a native kind keeps its
  claim, handled as above.
- **A placed instance's claims** (`claims::wire_placed`): its home is the
  member that placed it, so the worker reads no home of its own. It plans
  phantoms and ports as below, then sends that member its claims over
  `CRED`'s `wire` ([fleet](../daemon/fleet.md#cred)). The placer's own
  copy of the config decides which claims apply; it checks the
  credentials and approvals below against its home for the placement's
  profile and answers each claim `granted` or `none` (with why, when it
  refused the claim), a granted one with its phantom files filled from
  the placer's login. The worker wires every claim as a local instance's
  either way (phantoms, proxy port, its own member CA) and keeps the
  answer on `InstanceClaim::state`; its broker never resolves a
  credential of its own for such a claim: a brokered login, and under a
  `granted` claim a call carrying its phantom, go to the placer, which
  serves them ([broker](../credentials/broker.md#placed-instances)), and
  under a `none` one such a call is refused. A
  version the placer hasn't approved refuses the run, naming `devsandbox
  access approve <credential>` on the placer; a placer that can't be
  asked wires each claim `none` with a warning, and the run goes on: the
  worker's daemon asks again once it is reachable and takes its answer,
  a granted claim's filled files included. The placer's daemon sends
  each claim's state again, with the sandbox's `access` table, when
  either moves ([fleet](../daemon/fleet.md#cred)). A `rebuild` asks
  again with the instance's phantoms.
- **The credential** (`home::resolve` over `credentials.toml`): the one
  `access.<kind>.credential` names, within its grant, else the one of
  that kind granted to the instance's profile; several granted is
  refused, naming them. None is a warning naming `devsandbox login`: the claim is wired anyway, so a
  later login needs no rebuild, but for a phantom file filled from the
  login (*Phantom files*), which the warning says the next rebuild writes
  while the tool can log in itself now (`claims::no_credential`). A
  native claim no feature wires warns nothing with no credential, and
  every other failure here (several granted, `credentials.toml`
  unwritable, `access.<kind>.as` refused) is a warning:
  it is wired with no credential and the run goes on, where a feature's
  claim fails the run. Its credential counts toward the claims clause of
  the global-cache and shared-bind warnings only when the home resolves
  one (`claims::has_claims`). A built-in claim's version is recorded
  approved for it on its own (`home::record_builtin`): never pending, never
  asked. One that hasn't approved a feature's claim's
  version gets it recorded pending (`home::record_pending`), then
  (`claims::Unapproved`) on a TTY `run` shows its review and asks
  (`access::ask_approve`): a yes approves it in place and the run goes on.
  Through the daemon, the subprocess fails for the CLI to ask and resend
  (docs/architecture/daemon/verbs.md, *The CLI side*). A no, or no
  terminal (`--json`, the dashboard, `rebuild`, a machine's run), refuses
  the run (`claims::Refused`), naming `devsandbox access approve
  <credential>`; the pending version also shows in the Inbox, to approve
  or drop ([inbox model](../inbox/model.md#threads)). Either stop rolls a fresh `run` back
  (`progress::on_failure`, `claims::unapproved_stop`): nothing is left
  but the pending version, so trying again is another `run`. A `rebuild`
  keeps its instance as `failed`, and its refusal (`claims::refusal`)
  names `devsandbox rebuild <instance>`. Which
  credential serves a claim isn't kept: the broker resolves it per call.
- **Approval before the build** (`claims::approve_before_build`):
  `materialize` settles every unapproved version as above before
  `initializeCommand`, the services and the image, reading the claims
  from the features' metadata (`claims::found_at`, which a placer reads
  too, so it refuses a native wiring a member sends like any claim no
  wiring there names), so a refusal or a question comes
  before the long wait. It skips the claims with no
  credential and the built-ins silently, and a placed instance
  entirely: the wiring later warns, records or asks the placer, and finds
  every version here already approved.
- **Phantoms and ports** (`instance::plan`): per claim a phantom, however
  many features wire it: a built-in's pinned prefix (`Pinned::prefix`),
  else the feature claim's `phantom.prefix`, else `dsbx_<kind>_`, and 24 random base62
  characters (`mint_phantom`), and container-loopback ports from
  `instance::PORTS` (29000-29999: below the ephemeral range and
  Kubernetes' NodePorts, above dev-server defaults; per container, so
  instances never contend), lowest free first: one per upstream of each
  `base-url` claim, and one shared proxy port (`instance::ProxyPort`,
  saved as the instance's `intercept`, `instance::Intercept`) whose hosts
  are every `intercept` claim's upstreams but the ones its `git` field
  names, which go on git's own proxy port (`Intercept::git`, one more
  `ProxyPort`; [git](../credentials/git.md)). With only git hosts
  intercepted, the shared port binds none. Intercept claims get no
  listener, but a claim pinning `lfs` gives the instance the LFS
  transfers' listener (`Intercept::lfs`, broker file `listen <port> lfs`;
  [git](../credentials/git.md#lfs)). A `rebuild` keeps each kind's phantom (while it has the
  claim's head), each upstream's port, both proxy ports and the LFS listener; a new one
  takes a free port. The helper's broker file gets each proxy port as
  `proxy-listen` and each git host's phantom as `credential`
  (`instance::broker_spec`). The instance's `incarnation`
  (`mint_incarnation`) is minted at create and kept by `rebuild`.
- **Env** (`instance::env`, `-e` on the container; phantom files by
  `instance::render_files`, a skipped one's warning naming its feature),
  over every wiring of a claim: each `phantom.env`
  variable is the phantom, `baseUrl`'s is
  `http://127.0.0.1:<the first upstream's port>`. With a shared proxy port
  (`instance::intercept_env`):

  | Variable | Value |
  | --- | --- |
  | `HTTPS_PROXY`, `https_proxy` | `http://127.0.0.1:<shared port>` |
  | `NO_PROXY`, `no_proxy` | `localhost,127.0.0.1,::1`, the instance's services' aliases, then the container's own `NO_PROXY` and `no_proxy` entries, minus every entry that would exempt a bound host (`instance::no_proxy`) |
  | `NODE_USE_ENV_PROXY` | `1` |
  | `NODE_EXTRA_CA_CERTS`, `DENO_CERT`, `REQUESTS_CA_BUNDLE`, `AWS_CA_BUNDLE` (`instance::CA_VARS`) | the image's system bundle |
  | each intercept claim's `ca.env` | the image's system bundle |
  | `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_VALUE_<n>` (with git hosts) | the image's, `containerEnv`'s and `--env`'s own entries, renumbered from 0, then git's settings for each git host ([git](../credentials/git.md#settings)) |
  | `CARGO_NET_GIT_FETCH_WITH_CLI` (with git hosts) | `true` (cargo's libgit2 fetcher skips URL-scoped proxies and would take the shared port, where git hosts are dialed directly) |

  No `HTTP_PROXY` (plain HTTP is never intercepted) and no
  `SSL_CERT_FILE` (OpenSSL, libcurl, Go and Bun read the system bundle).
  The system bundle is probed from the built image before create
  (`claims::probe_bundle`, `credentials::trust::PROBE_SCRIPT`, a
  throwaway container like `image_passwd`'s):
  `/etc/ssl/certs/ca-certificates.crt` (Debian, Ubuntu, Alpine),
  `/etc/pki/tls/certs/ca-bundle.crt` (Fedora, RHEL),
  `/etc/ssl/ca-bundle.pem` (openSUSE); none, or a probe that can't run,
  is the Debian path, where the install writes one. The proxy env the
  container would have had (`instance::original_proxy_env`: the image's
  `ENV`, then `containerEnv`, then `--env`, each variable's last value)
  is saved on the `intercept` and written to the broker file as its
  `proxy` lines, how devsbd dials the targets it doesn't hand the broker;
  never the `HTTPS_PROXY` set here, which would loop. A `remoteEnv` or
  `--env` setting `HTTPS_PROXY`, `https_proxy`, `NO_PROXY` or `no_proxy`
  is warned of (`instance::proxy_overrides`): set on every exec, it sends
  that exec around the shared port.
- **The member CA** (`claims::member_cert`): before create,
  `MemberCa::ensure_hosts` covers both proxy ports' hosts
  (`Intercept::bound_hosts`), reissuing the
  cert when they're new to it; once the container exists and before
  lifecycle commands, `claims::install_trust` installs it
  ([ca](../credentials/ca.md#trust-in-containers)) and records its
  fingerprint as the `intercept`'s `installed`. When this run reissued the
  cert, `claims::reinstall_running` puts it into every other running
  instance with an `intercept` that lacks it. Failures are warnings: the
  run goes on, TLS to the claimed hosts failing.
- **git** (with git hosts): the system gitconfig copy right after the CA
  install, and the boot check before and after the lifecycle commands
  ([git](../credentials/git.md)).
- **Phantom files** (`instance::render_files`): each template with
  `{phantom}` and `{baseUrl}` filled, at its path under the remote user's
  home (`facts::home`), owned by the exec user, mode `0600`. A template
  naming the login variables (`claim::JSON_VARS`: `{accessToken}`,
  `{idToken}`, `{refreshToken}`, `{accountId}`, `{now}`) is filled from
  the record of the credential the claim resolves to on this host
  (`claims::held`, the store read only for such a file): the access
  token's JWT phantom (`jwt::access_phantom`, the instance's phantom as
  its marker, the real token's remaining life), the id token's from the
  kept id claims (`jwt::id_phantom`, the id phantom as its marker), the
  refresh phantom, the id claim at the claim's `brokered.accountId`, and
  the render time in RFC 3339, each JSON-escaped into the JSON string
  the template holds it in. Before rendering, `run` mints the claim's
  `refresh_token` and `id_token` phantoms a file that will be written
  names (outside any shared mount, every variable fillable from the
  record) when the claim has none (`instance::mint_file_phantoms`,
  recorded with the instance), so a rebuild keeps them. With no
  credential the file is skipped silently (the run's warning already
  says so); with one that can't fill it (a pasted token, no secret, an
  access token that isn't a JWT, no id token, no refresh token, no
  account id) it is skipped with a note naming why; either way the
  tool's own login writes it. Such a file is recorded `from_login`: a
  brokered login in the sandbox drops it from the claim's record
  (`InstanceClaim::drop_login_files`, in the broker's `mint_login`, and
  in `instance::keep_minted` for a login during the run), as the tool
  wrote its own, so `start` never writes back the earlier login's
  account; the next rebuild renders it from the new record. One on or
  under a mount or volume target (`claims::mount_targets`: the workspace,
  the volumes, the `--mount`s, each an `instance::Mount`) goes by the
  innermost mount covering it, targets and paths compared normalized
  (`//` and `.` dropped): a per-instance one (a volume among the
  instance's own volumes, or a bind whose canonical source is one of its
  bind dirs: [per-instance mounts](mounts-and-state.md#what-run-mounts))
  takes the file; any other is skipped with a warning naming the feature,
  and so is one under what can't be placed (a target or path with `..`,
  a mount spec that doesn't parse: by the target it names, else as `/`):
  a mount shared beyond the instance would hand its phantom to other
  instances or overwrite a real login there. A rebuild writes the same
  file again over the volume's copy, the phantom being kept: devsbd
  replaces a file only while it holds the phantom. After the daemon starts, `claims::warn_foreign_files`
  warns of each one devsbd leaves alone because something else is at its
  path, checked as the file's owner (the daemon's own writes are atomic, so
  a check racing one never misfires).

The records (`credentials::instance::InstanceClaim`: kind, features,
`builtin`, `version`, the canonical pinned `claim`, `phantom`, `minted`
(the phantoms minted for the claim's other tokens, per token field: a
brokered login's `refresh_token` and `id_token`, or `run`'s for a
phantom file naming them, and a registration's phantom client,
`client_id`; kept with `phantom` at a rebuild of the same
claim and head), `agent_clients` (the client metadata document URLs
its brokered logins named, never phantoms; kept with `minted`),
`listeners`, `files`) go on `Instance::claims`; `instance::broker_spec` turns them
into the helper's broker file, written after the helper's install and
before its daemon starts (`devsbd::prepare`, then `devsbd::start_daemon`
after `devsbd identity apply`, so the files get the account's final ids;
at `start`, a bridge's heal and a forward's resolve through
`devsbd::ensure_recorded`, as `/run` may be a tmpfs:
[in-container](../helper/in-container.md#broker-listeners)). The VS Code
name config marks the listener and proxy ports `onAutoForward: ignore`,
and `forwards.*` refuses them (`instance::ports`, `forward_refusal`;
[forwards](../daemon/forwards.md)).

## Drift and logs

The `build_hash` label covers the build dockerfile's contents, enabled
local features' files and the cached digest of each enabled OCI feature;
the build context is not hashed ([rebuild and drift](rebuild-and-drift.md)).
The `build_parts` label keeps each of them apart, so a moved tag drifts as
`build changed (<feature reference>)`.

Build output, like everything `run`/`rebuild`/`start` prints, is teed into
`<data-dir>/devsandbox/logs/<instance_id>/build.log` (previous one rotated to
`build.1.log`), readable with `devsandbox logs --build`. The tee is only
enabled by `main` for those verbs (`build_log::enable`), which includes the
daemon's `--in-process` verb subprocesses; calls made inside the `serve`
process itself (its autostart pass) don't tee
([why](decisions.md#build-log-tee)). One log is open at a time: a
`--all` loop finishes one instance's before opening the next.

On a terminal the tee is a pty: when fds 1 and 2 are both terminals, or
when `build_log::TTY_ENV` (`DEVSANDBOX_TTY=<cols>x<rows>`, set by the
daemon for a verb request's `tty`) gives a size, fds 1 and 2 point at a
pty's slave sized like the terminal, so docker build and every other child
see a TTY and keep their colour and progress display. The log says so in
its header (`# tty <cols>x<rows>`), the size a reader replays it at;
`TtySize::MAX` caps a side so that stays cheap. Otherwise (a pipe, a
file) the tee is a pipe per fd and children see no terminal.

A pty log is replayed through `vt100` (`build_log::Replay`) so progress
that redraws in place comes out as its final state. vt100 can't drop
scrollback, so after each `build_log::REPLAY_CHUNK` the parser is swapped
for a fresh one fed the old screen's state, keeping memory bounded by a
chunk whatever the log's length; what that state lacks (a scroll region, a
saved cursor) is lost at the swap. `build_log::Strip` drops escapes from a
stream as it comes, for `logs --build --follow` off a terminal, where a
pty log can't be replayed before it ends. `build_log::TAIL_BYTES` bounds
how much of a big build's output the daemon reads for a tail.

The copiers retry EINTR (a Ctrl-C caught by the cancel guard) so the
rollback's output still comes through, and take the `EIO` a pty master
reads once its slave is closed everywhere as EOF. macOS's `poll(2)`
doesn't support devices (a pty master included), so `build_log`'s
`readable` uses `select(2)` there, and an fd past `FD_SETSIZE` gets a plain blocking
read.

Limitations: [status.md](../../status.md#instances)
