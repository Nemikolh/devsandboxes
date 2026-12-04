# Agent feature gaps

Status: agreed, not started. What building the `claude-code` feature
(outside this repo: `CLAUDE_CODE_OAUTH_TOKEN` wiring of the built-in
`anthropic` claim, `CLAUDE_CONFIG_DIR` on a per-instance bind
`${sharedVolumes}/claude/${instance}`, a `claude` command endpoint)
showed devsandbox missing. Each step is one commit; every step updates
the docs it makes untrue, the `decisions.md` entries whose rule it
changes, and `docs/status.md`.

Decided by the user: a brokered login may replace a stored `setup-token`
once the confirmation says what it replaces; feature lifecycle commands
are implemented; orphaned per-instance bind dirs are reaped by `gc`
through a host-side record; a bind source's file-or-dir is decided from
the mount template and can be set explicitly.

## Step 1: docs that don't match

- `docs/architecture/credentials/providers.md` *Other: deny*: the run
  behind "a turn in `-p` and the TUI" had file credentials
  (`tests/fixtures/agents/claude-code-calls.json` `seen`); a pasted
  token covers `-p` and a config dir that finished onboarding, a fresh
  config dir's TUI needs a brokered `/login` or a feature seeding its
  onboarding state (`hasCompletedOnboarding` in `.claude.json`, from its
  `entrypoint` or lifecycle command, step 3). `other: deny` was exercised:
  `/api/eval/*`, `/api/event_logging/v2/batch`, `/api/directory/*`
  answered `403` `permission_error` and a turn completed in `-p` and the
  TUI. The fixture's `source` names that second run (`want` unchanged).
- `docs/architecture/credentials/decisions.md` *Auth hosts fail closed*,
  Rejected (pre-seeding onboarding state): one clause, devsandbox doesn't
  seed a client's state; an agent feature owning its client may.
- `docs/architecture/credentials/broker.md` *Brokered login*: the front
  channel goes through the host only when the client calls the helper's
  opener; Claude Code does through `BROWSER`
  (`commands::run::tool_env`), which a sandbox setting its own
  `BROWSER` replaces.
- Command endpoints run as `devsandbox exec` does, the identity plan's
  exec user (`state::Instance::remote_user` holds `Plan::exec_user`;
  root on rootless docker, the host user there), not the config's
  `remoteUser`: `docs/architecture/instances/images-and-features.md`
  (endpoints), `docs/architecture/helper/in-container.md` (command
  endpoints), `docs/reference/api.md` if it repeats the wording.
- Claude Code's endpoint argv needs `--verbose` (`claude -p
  --input-format stream-json --output-format stream-json --verbose`;
  without it 2.1.336 exits 1): `docs/plans/active/background-agents.md`,
  `docs/architecture/helper/decisions.md` *Command endpoints*.

## Step 2: a bind source's file or dir

`commands::run::mounts::ensure_bind_source` makes a file when the
source's basename (leading dots trimmed) holds a `.`, so
`${sharedVolumes}/claude/${instance}` for an instance named `web.2`
becomes a file (names aren't validated: `main.rs` `--name`,
`run::default_instance_name`, quoted TOML sandbox keys).

- Decide from the template: the basename before `${…}` substitution,
  instance vars (`config::INSTANCE_VARS`) and other variables replaced by
  a dot-free token, so `${instance}` is a dir and `${devcontainerId}.json`
  a file. `Mount::resolve` (`src/config.rs`) carries the answer on
  `ResolvedMount`; `ensure_bind_source` and its callers
  (`run/mounts.rs`, `run/image.rs`, `run/update.rs`) take it.
- An explicit override for a literal dotted dir (`foo.d`) or an
  extensionless file: `sourceKind: "file" | "dir"` on a mount object and
  a `source-kind=file|dir` key in the shorthand, refused on non-bind
  mounts, stripped before the runtime's argv. Applies to sandbox and
  feature mounts alike.
- Tests: `web.2` stays a dir, `${devcontainerId}.json` a file, the
  overrides both ways, the key never reaching `to_arg`.
- Docs: `docs/architecture/instances/mounts-and-state.md` (the rule),
  `skills/config-toml-spec/SKILL.md` (the new key), the
  images-and-features mounts section if features' mounts are described.

## Step 3: feature lifecycle commands

`features::FeatureMetadata` drops `onCreateCommand`,
`updateContentCommand`, `postCreateCommand`, `postStartCommand`,
`postAttachCommand` (unknown fields are tolerated). As in the
devcontainer spec, each feature's command runs before the sandbox's own
of the same hook, features in install order.

- Parse them with the sandbox's `config::LifecycleCommand` (string,
  array, object of named commands).
- `run`'s lifecycle chain (`commands/run/mod.rs` ~:951) runs, per hook,
  every feature's then the sandbox's, each its own `Phase::Lifecycle`
  label naming the feature; a failure names the feature.
- `postStartCommand` everywhere the sandbox's runs: `start`
  (`commands/start.rs` ~:110-118, `post_start_runner`) and the boot
  hook's recorded command (`boot_spec`/`devsbd::sync_boot`,
  `docs/architecture/automations/autostart.md`): find every site and
  include features' in order.
- Drift: whatever already makes a feature metadata change a rebuild
  covers it; check and say so.
- Tests: ordering, the shapes, start and boot.
- Docs: `docs/architecture/instances/lifecycle.md`,
  `images-and-features.md`, `autostart.md`, `docs/status.md` (the
  "entrypoints race lifecycle commands" line stays true).

## Step 4: a brokered login without the opener

- `run` warns when the instance's wired claims include a brokered one
  (`credentials::instance::brokered`), the helper is installed and the
  sandbox's substituted `BROWSER` is anything but `devsbd::OPENER` (near `commands/run/mod.rs` ~:813-826,
  `notes::warn`): its login can't be brokered; unset it or point it at
  the opener.
- The exchange's no-flow refusal (`Service::redeem`,
  `src/broker/serve.rs` ~:786) raises the same coalesced desktop notice
  `invalid_grant` does (`notice_invalid_grant`), naming the opener /
  `BROWSER` cause, since Claude Code prints no `error_description`.
- Docs: broker.md *Brokered login*, `docs/architecture/instances/identity.md`
  (where `BROWSER` is set), the tool_env module header if it lists the
  warnings.

## Step 5: a command endpoint's failure is told

`devsbd/src/endpoint_server.rs` sends the command's stderr to null and
drops its exit status; the stream carries only stdio after `ok`, so the
client sees EOF.

- Drain stderr while the child runs (a full pipe blocks it), keep a
  bounded tail (~2 KiB), and on a nonzero exit or a signal end the
  stream with a reason `exited <code|signal>: <tail>` on the mux `Eof`
  (not `Close`: it drops unflushed data and races a half-close)
  (control characters escaped with the shared `escape`, ≤ 1 KiB); exit 0
  keeps an empty reason. `devsbd/src/daemon.rs` ~:492 hands `accept`
  what it needs to set the reason.
- The host logs the helper's `Eof` reason (`src/serve/helper.rs`
  `open_endpoint`), cut and escaped: one `serve.log` line naming the
  instance and endpoint; local ends aren't logged.
- Tests: an `sh` command writing to stderr and exiting 1 gives that
  reason; exit 0 none; a chatty stderr doesn't block.
- Docs: `docs/architecture/helper/in-container.md`, `protocol.md`
  (*Endpoints*: the `Eof` reason), helper `decisions.md` *Command
  endpoints* (rule; rejected: stderr into stdout, the helper's own
  stderr). Rerun `scripts/build-devsbd.sh` before tests.

## Step 6: what a login replaces

The login request says "replaces its token" only. It also says what it
replaces: a pasted token (and its `expires_at` when known), or a login
(renewable or not). `broker::asks::LoginAsk` and the wire
`AccessRequest.login` (`src/serve/api.rs`, `npm/devsandboxes/index.d.ts`)
carry it; `policy::exchange` reads it from the store record and the
entry; the CLI (`commands/access.rs`), the dashboard
(`tui/app/access.rs`) and the popup show it. Docs: broker.md *Login
requests*, credentials CLI and API references, dashboard doc.

## Step 7: per-instance bind warnings

- `identity = "image"` (or `updateRemoteUserUID = false`) on a rootless
  runtime with a per-instance bind: `run` warns that the image user may
  not write it (a volume or `identity = "host"` does). No chown: on the
  host the dir would become subuid-owned and `rm` fail.
- An id-named bind source that already exists and isn't recorded
  (`mounts::bind_fate`): `run` and `rebuild` warn that phantom files there are skipped
  and `rm` keeps it.
- Docs: `docs/architecture/instances/identity.md`,
  `mounts-and-state.md`; `instances/decisions.md` notes caches adopt an
  existing dir while binds don't, and why.

## Step 8: `gc` reaps orphaned per-instance bind dirs

Only `rm` and a failed run's rollback delete `Instance.bind_dirs`; an
instance removed another way leaves them forever.

- A host-side record under the data dir (not `shared-volumes/`, which
  containers may write): per config root, each canonical bind dir `run`
  recorded and its instance id. `run` adds; `rm` and the rollback drop an
  entry only after deleting the dir.
- `gc` (`commands/services.rs` ~:546) reaps entries whose id no instance
  in `state.toml` holds, with `bind_dir_refusal`'s checks, never through
  a symlink, asking per entry unless `--force`; a failed delete keeps the
  entry.
- Docs: `docs/architecture/instances/services.md` (*gc*),
  `mounts-and-state.md`, `docs/status.md` (dirs from before the record
  aren't known).
