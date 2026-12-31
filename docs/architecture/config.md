# Config internals

How a config root's `devsandboxes.toml` is found, merged, validated and
hashed. Read before changing the schema, `extends`, `${…}` variables or drift
hashing. The user-facing field reference is
[config-toml-spec](../../skills/config-toml-spec/SKILL.md); update it with any
field, merge rule or variable change. This doc does not repeat it.

Code: `src/config.rs` (`find`, `migrate_legacy`, `Config::load`,
`Config::resolve_sandbox`, `resolve_extends`, `deep_merge`,
`SandboxProperties`, `SandboxProperties::ignored`, `HostRequirements`,
`GpuRequirement`, `Profile`,
`Config::validate`, `Config::allowed_profiles`, `Service`,
`resolve_service`, `substitute`, `MountContext`, `ContainerEnv`,
`ContainerEnv::resolve`, `sandbox_hash`, `config_hash`, `build_hash`,
`sandbox_build_inputs`, `BuildInputs`, `short_hash`), `src/config_identity.rs`,
`src/config_identity/ops.rs`, `src/commands/run/facts.rs`,
`src/commands/services.rs` (`project_id`), `src/daemon_config.rs`.

## Config root

The config root is the `-C <dir>` directory (global flag, default `.`). It
holds the config file and, next to it, `dockerfiles/`, `shared-volumes/` and
`.worktrees/` (see [mounts and state](instances/mounts-and-state.md)).

`config::find` accepts exactly one of `devsandboxes.toml`,
`devsandboxes.yaml`, `devsandboxes.yml`; several is an error, not a
precedence pick. A legacy `config.toml` is read only when none exist and it
has a `sandbox`/`template`/`services` table; `main` renames it to
`devsandboxes.toml` at startup (`migrate_legacy`, not in `Config::load`,
which also runs on TUI threads). `run` with no sandboxes offers to write an
example config.

YAML parses (`serde_saphyr`) into the same `toml::Table`s, so merging,
validation and hashes are identical across formats. An empty or
comment-only YAML document is an empty config.

`project_id(dir)`: first 8 hex chars of `short_hash` (FNV-1a) of the
canonical config root. It namespaces networks and global services (see
[services](instances/services.md)) and keys `State.autostart_boot`.
Instance state itself is global, not per root (`state.toml`; each instance
records its `config_dir`).

## Three tables

`Config` keeps `[template.*]`, `[sandbox.*]` and `[services.*]` as raw
`toml::Table`s so `extends` can merge them untyped; typing happens after.
A fourth table, `[profiles.*]`, is typed at parse.

- **Sandboxes**: `resolve_sandbox` merges, drops `extends`, hashes, then
  deserializes into `SandboxProperties` (`deny_unknown_fields`: unknown keys
  are hard errors). `SandboxProperties` is the devcontainer.json schema plus
  devsandbox extras. Valid devcontainer properties devsandbox doesn't act on
  still parse; `ignored()` lists them and `run` warns before creating the
  container. `hostRequirements` is typed (`HostRequirements`, with
  `GpuRequirement`'s own `Deserialize` for `gpu`'s bool | `"optional"` |
  table forms; `HostRequirements::gpu_need` reads it as a `GpuNeed`, which
  `run` acts on: [lifecycle](instances/lifecycle.md#gpus)), and `ignored()`
  names each of its other set keys (`gpu.cores`, `gpu.memory`, `cpus`,
  `memory`, `storage`). `Service` takes the same
  `hostRequirements`. `SandboxProperties::identity` folds devcontainer's
  `updateRemoteUserUID` into the `identity` field (`false` means `image`
  when `identity` is unset). `forwardPorts` entries are deduplicated after merge and each
  named service must be in the sandbox's `services`. `profiles` entries are
  deduplicated too and each must name a `[profiles.*]` table
  ([profiles](instances/profiles.md)). `access` is keyed by claim kind
  (`credentials::claim::check_kind`) into `Access`; its lists are
  deduplicated after merge and `credential` must be a credential name
  (`credentials::check_name`;
  [credentials CLI](../reference/credentials-cli.md)); `enabled` is
  refused on a kind `credentials::builtin::native` doesn't list, naming
  the native kinds, or as not supported yet while it lists none
  (`NOT_SUPPORTED_YET`). With `isolation = "none"` the kinds are
  `credentials::ON_HOST_KINDS` alone, each taking `enabled`
  ([host](credentials/host.md)), and `os-sandbox` and `os-sandbox-write`
  are allowed, which every other sandbox refuses
  ([os-sandbox](instances/os-sandbox.md)), as is `port-env`
  (`check_port_env`, `Config::check_service_ports`;
  [ports](instances/lifecycle.md#ports)). `runtime` goes with it only when
  the sandbox has `services`.
- **Profiles**: `[profiles.*]` deserialize into `Profile` (no fields yet,
  `deny_unknown_fields`); `Config::validate`, run by both parsers, checks
  their names.
- **Templates** are never validated on their own, only through the
  sandboxes that extend them.
- **Services** have no `extends`. `resolve_service` hashes the raw table,
  deserializes into `Service` (`deny_unknown_fields`), and requires exactly
  one of `image` / `build`.
- Cross-sandbox check: `validate_dispatcher` (every `dispatcher.spawn` entry
  names a sandbox of this root, or `"*"`); run by `resolve_all`
  (`devsandbox ls`).

A lifecycle command (`LifecycleCommand`, the sandbox's and a feature's
alike) is a shell string (run as `sh -c`), an argv array, or a map of
either. The map's entries run one after another in key order
(`LifecycleCommand::commands` over a `BTreeMap`), a failing entry
failing the step and skipping the rest, though the variant is named `Parallel` and the
devcontainer spec documents the map form as parallel.

## extends and deep_merge

`resolve_extends`: `extends` is a template name or an array of names
(anything else errors). Listed templates resolve recursively, merge
left-to-right, then the table's own body merges on top. A resolution stack
detects cycles (`cyclic \`extends\`: a -> b -> a`); unknown names error.

`deep_merge(base, over)`:

- tables recurse;
- **arrays concatenate**, base first. A sandbox adds to a template's
  `mounts`, `services`, `caches`, `shell-rc`, extensions without restating
  them; this is how services declared in a shared template (e.g.
  `template.base`) reach every sandbox that extends it. Nothing removes an
  inherited entry; a diamond duplicates entries. `caches` then keeps the
  last entry per name (`SandboxProperties::caches`), so a sandbox can
  change an inherited cache's scope.
- scalars (and type mismatches): `over` wins.

Overriding an inherited mount happens later, at `run`: mounts collapse to the
last entry per target (`run::mounts::last_wins_by_target`).

## Variables

`substitute` expands devcontainer-style `${…}` from a `MountContext`:
`configDir`, `localWorkspaceFolder`, `localWorkspaceFolderBasename`,
`sharedVolumes` (`<configDir>/shared-volumes`), `instance` and its alias
`devcontainerId` (the instance id: the name at creation, stable across
rebuild and `rename`), `localEnv:VAR` (unset → empty), and
`containerEnv:NAME` through `MountContext::container_env` (unset → empty).
Both take devcontainer's `:default` (`env_name_and_default`: the name ends
at the first `:`, the default is the rest): an unset variable reads as it,
a set one, even empty, as its value. The fleet gate
(`worker_policy::local_env_allowed`) sees the name only, and a name it
refuses leaves the expression verbatim: `run` refuses such a config
earlier (`worker_policy::Policy::check_config`), so the gate covers what
no check saw.
Unknown expressions are left verbatim (feature mounts using one are skipped
with a warning), and so is `containerEnv:` when the context has no
`ContainerEnv` (`snapshot::validate_sandbox`, `ls`: no image, not an issue).

Expanded at `run`, not at load, in: `mounts` source/target, `folders` keys
and paths, `shell-rc` paths, `workspaceFolder`, the `worktree-branch`
pattern (a dispatcher's `--branch` is taken literally, never expanded, so it
can't read host env), and `containerEnv` / `remoteEnv` values. Other fields
are not substituted.

`ContainerEnv` exists once the image is built: `materialize` builds the
image (`image_for`), reads its facts (`run::facts::image_facts`), then
resolves `ContainerEnv::resolve` before the mounts, so `mounts`,
`shell-rc`, feature mounts, `containerEnv` and `remoteEnv` see it;
`workspaceFolder` and `folders` resolve earlier and leave it verbatim. A
name resolves to the sandbox's `containerEnv` (substituted), else the
image's `ENV`, else for `HOME` the home of the account the container runs
as (`run::facts::home`, `identity::container_home`;
[identity](instances/identity.md#containerenvhome)). Inside `containerEnv`
values it reads only the image's `ENV` and that home
(`ContainerEnv::resolve`), as devcontainer's does: `PATH =
"${containerEnv:PATH}:…"` extends the image's `PATH`, and no order between
keys matters. `Instance::remote_env`
holds the substituted `remoteEnv`.

A volume mount whose source uses `${instance}` / `${devcontainerId}` is
`per_instance`: recorded in state and deleted by `rm`.

## Hashing

Drift compares labels written at container creation against the current
config ([rebuild and drift](instances/rebuild-and-drift.md)):

- `sandbox_hash`: `short_hash` of the merged sandbox table's TOML (a
  `BTreeMap`, so key-sorted and stable) minus `autostart`, `dispatcher`,
  `inbox`, `placement`, `forwardPorts`, `profiles`, `access`, `ssh-keys`
  and `git-guard`, and minus each `folders` entry's `git-guard` (they apply
  without recreating the container). Of `access`, each kind's `enabled`
  stays (`config::access_enabled`): it decides whether `run` wires a
  native claim, which the container's env and trust carry. A `checkout`
  that restates what it inherits (`bind` on the sandbox, the sandbox's on
  a `folders` entry) is dropped, and `folders` entries that only restate the default
  (`{ path = "x" }`, `worktree = "auto"`) are normalized to `"x"`, so
  spelling either way isn't drift.
- Service `config_hash`: the raw `[services.<name>]` table.
- `build_hash`: the build dockerfile's contents (not its path, which the
  config hash covers; not the build context). `sandbox_build_inputs` folds in
  the contents of enabled local-folder features
  (`features::local_features_fingerprint`) and the cached layer digest of
  each enabled OCI feature (`features::oci_features_fingerprint`, read from
  the feature cache only, so a feature not pulled yet adds nothing). With
  neither, it is the plain dockerfile hash, so a sandbox without features
  hashes as it did before features counted.
- Build parts (`BuildInputs::parts`): the same inputs hashed one by one,
  keyed `dockerfile` and by each feature's reference as written in the
  config (`features::feature_fingerprints`). They only name what moved;
  the aggregate `build_hash` decides drift.

`sandbox_text` / `resolved_table` give the dashboard's config view and the
daemon's `sandboxes.get` the original table, the merged one and its hash.

## Identity findings

`config_identity::identity_findings` lists what in a config breaks under
`identity = "host"`: `/root` mount targets (`RootTarget`), env values
(`RootEnv`) and workspace paths (`RootPath`), and a winning
`remoteUser`/`containerUser = "root"` (`RootUser`). Each `Finding` names
the template or sandbox table that defines it and the sandboxes it
reaches.

The kinds, each scanned in a table's own body:

- `RootTarget`: a `mounts` target equal to or under `/root`, shorthand
  (`target=`, `dst=`, `destination=`) or object (`target`);
- `RootEnv`: a `containerEnv` or `remoteEnv` value equal to or under
  `/root`;
- `RootPath`: `workspaceFolder`, or a `folders` key (its container
  path), under `/root`: no automatic edit, fixed by hand;
- `RootUser`: `remoteUser` or `containerUser = "root"`, for the
  sandboxes where this table's value wins the merge (the last table of
  `Config::extends_chain` plus the sandbox to set the key, as
  `Config::resolved_table` merges it). Its edit removes the key.

"Under `/root`" is `/root` itself or `/root/…` (`under_root`; not
`/rootfs`). Not findings: caches (`/var/cache/devsandbox/`), shell
history (`/commandhistory`), features' mounts (not in the user's tables)
and `updateRemoteUserUID`.

A finding's `sandboxes` are those whose `extends` chain reaches its table
and whose effective identity (the merged `identity` /
`updateRemoteUserUID`, as `SandboxProperties::identity`) is `host`; one
reaching sandboxes, none of them counting, is dropped. A template no
sandbox reaches keeps its findings with an empty `sandboxes`, unless its
own chain makes it `image` (so writing `identity = "image"` next to a
root user, the "continue as is", clears it for good). A sandbox whose
`extends` doesn't resolve counts as reaching only its own table.

A finding's id is `short_hash` of `<table>|<key>|<value>`
(`sandbox.web|mounts|source=/x,target=/root/.x`): no array index, so it
survives reordering, and an edited value is a new finding.

`config_identity::warning` is `run`'s one-line warning for a sandbox: its
findings not acked, counted, pointing at the prompt `run`, `start` and
`rebuild` offer on a terminal
([verbs](daemon/verbs.md#the-identity-prompt)).

`config_identity::rewrite` / `keep_root` edit the file's text on a
`toml_edit` document (comments and layout kept): `/root` becomes
`${containerEnv:HOME}`, a root user is removed, or kept with
`identity = "image"`. Each finding is located by its table, key and
current value (shorthand mount strings and env values replaced in place,
an object mount's `target` replaced by key, in an inline table or a
`[[….mounts]]` entry), and the output is reparsed to check the findings
are gone. `migrate_file` applies them to the config file: a `.bak` copy,
the new text to a tmp file in the same dir with the old mode, renamed
over the file (a symlink's target: the link stays), then reread and
checked; the `.bak` is removed once the check passes and left, named in
the error, when something fails. It refuses YAML, with the edits as text
(`edit_line`), and a file changed since its `file_hash` (`short_hash` of
its text) as a conflict; `MigrateError` maps to the API's error codes
(`conflict`, `unsupported`, `invalid`; `Io` is an internal error).

The rewrite changes the sandboxes' `sandbox_hash`, so their instances
drift; `config_identity::ops::drifted` names them from the hash before
and after, without the runtime. A sandbox that doesn't merge on both
sides isn't counted; a container with no hash label (created before labels
existed) is, though `commands::drift_decision` would let it be.
`config_identity::ops::migrate` refuses a root that is, or sits inside, a
signed config's copy (`serve::fleet::mesh::copy_of` under the state file's
directory): an edit there would refuse every build until the authority signs
again, so the daemon's API and the CLI's no-daemon fallback alike answer
`denied`.

"Continue as is" is an ack: `State::identity_acks`, project id
(`services::project_id`) to finding ids, kept out of the config so it
doesn't change the hash. `config_identity::ops::ack` prunes ids no longer
among the root's findings on every write. The ops (`findings`, `migrate`,
`ack`) are the API's `config.*` methods ([api.md](../reference/api.md),
*Config*), and what the CLI calls with no daemon.

## daemon.config.toml

`<data-dir>/devsandbox/daemon.config.toml` is per user, not per root: settings
for `devsandbox serve` (`[serve] keep-alive`; being a
[fleet control plane](daemon/fleet.md#control-plane-mode), which implies keep-alive, is
`member.toml`'s `control_plane` instead) and `[packages] max-gib`, the
[package cache](daemon/package-cache.md)'s cap (20 by default), and `[web]`,
the web dashboard's server the daemon runs: `enabled` (false; read when
the daemon starts), `port`
(7690), `reach` (a list of the reaches that are on, any combination of
`local`, `network` and `tailscale`, like `reach = ["local", "tailscale"]`:
a bare string is refused, duplicates collapse and order doesn't count,
`daemon_config::WebReaches`; empty is refused with `enabled = true`;
unset until a start writes the set it used: `tailscale` once the build
has the Tailscale sidecar and its node has logged in before, else
`local`; a saved `tailscale` never falls back), which `devsandbox web start|stop` rewrite
with `toml_edit`, the rest of the file and its comments kept
(`daemon_config::set_web`; [server](web/server.md#supervision)), and
`tailscale-auth-key` (unset; read at each start: the auth key a
`tailscale` node not logged in yet joins with, passed as `TS_AUTHKEY`
over one the daemon inherited; empty is unset), which they never touch.
That key makes the file a secret: no container may reach it
(`key_guard`). Unknown keys are ignored so a
newer binary's file still loads. See [daemon](daemon/).

Limitations: [status.md](../status.md#config)
