> Archived 2026-11-25. Historical, may be wrong; do not use as a reference.
> Current: [architecture/instances/mounts-and-state.md](../../architecture/instances/mounts-and-state.md),
> decision [0061](../../decisions/0061-package-caches-are-per-instance-unless-shared-explicitly.md)

# Per-instance caches

`caches` mounts one read-write dir of `shared-volumes/` into every sandbox
of the config root that lists the cache. Any of them can plant code the
others run: a tampered `.crate` in `registry/cache` (cargo doesn't re-check
cached crates against `Cargo.lock`), a pnpm store file with its mtime reset
(pnpm's integrity check keys on mtime), or simply a `config.toml` in the
shared `CARGO_HOME` with a `rustc-wrapper`. Sharing only cargo's data
subdirs doesn't close it: both the crate cache and the index cache are
poisonable.

Short-term fix: a cache is per instance by default. Sharing stays available
as an explicit, warned opt-in. The cost is a cold download per new instance,
until a verified cache the daemon owns replaces sharing (not this plan).

## Decisions

1. `caches` entries are a name (`"cargo"`, per instance) or a table
   `{ name = "cargo", scope = "global" }` (shared across the config root,
   today's behavior). `scope` is `instance` (default) or `global`; no
   `sandbox` scope: instances of one sandbox entry already share the base
   repo's `.git` read-write, so it would read as isolation it isn't.
2. Under `extends`, arrays concatenate base first; for caches the last entry
   per name wins, so a sandbox can turn a template's cache global (or back).
3. A per-instance cache lives at
   `<config dir>/shared-volumes/caches/<instance_id>/<dir>` (`<dir>` as
   `known_cache` names it today), mounted at the same target with the same
   env vars. Keyed by the persistent `instance_id`, like shell history, so
   it survives `rebuild` and rename. Recorded on `Instance.bind_dirs` when
   created, so `rm` deletes it and other instances' fences refuse it.
4. A global cache keeps `<config dir>/shared-volumes/<dir>`. `run` warns,
   one line per global cache, every time (not only with credential
   claims): the cache is shared with every sandbox of the root that lists
   it globally, which can plant code that runs here. With claims the line
   says so; no second line from `Fence::shared_writable` for the same dir.
5. No migration: existing `shared-volumes/<dir>` dirs stay until the user
   deletes them or a config opts back in with `scope = "global"`.

## Step 1: per-instance caches, global opt-in

Landmarks:
- `src/config.rs`: `SandboxProperties::caches` (`Option<Vec<String>>`),
  `SUPPORTED_CACHES`, `known_cache`; model the scope enum on
  `ServiceScope`. Untagged string-or-table entry; unknown names and unknown
  table keys stay hard errors. Config tests near `caches_expand_to_known_specs`.
- `src/commands/run/mounts.rs`: `resolve_caches` (takes the config dir and
  policy; now also the instance id, and returns created dirs for
  `bind_dirs` plus the global warnings). Keep `guard_create` on every
  source, the per-instance dir included. Test
  `caches_mount_outside_home_and_point_env_at_target`,
  `creates_under_a_policy_stay_in_the_fleet_root`.
- `src/commands/run/mod.rs`: the `resolve_caches` call next to
  `provision_shell_history`; created dirs go into `created_dirs` before
  `merge_volumes`; warnings through `notes::warn`.
- `src/commands/run/binds.rs`: `Fence::new` pushes every
  `shared-volumes/<dir>` cache path onto `shared`; keep that (it's what a
  global cache is) but don't double-warn with decision 4. Per-instance dirs
  are already fenced through `bind_dirs`.
- `src/commands/services.rs`: `gc` reaps orphaned
  `shared-volumes/caches/<id>/` the way `gc_shell_history` reaps history
  (no symlink followed, confirm unless `--force`): `rm` covers the normal
  path, this covers a crashed one.
- Other places that read `props.caches` as strings: grep `caches` in
  `src/` (`config_identity.rs`, `worker_policy.rs`, `serve/fleet/code/`).

Docs in the same commit: `docs/architecture/instances/mounts-and-state.md`
(the `caches` bullet, host paths table), `docs/architecture/config.md` if
it describes the field, `docs/architecture/daemon/fleet.md` only if its
`caches` wording goes wrong, `skills/config-toml-spec/SKILL.md` (the
`caches` field, the merge rule of decision 2), `skills/devsandbox-cli/SKILL.md`
where it says caches are shared, `docs/status.md` (the `CARGO_HOME`
limitation now says the instance's cache `bin/`).

## Step 2: site

`site/src/content/examples/caches.mdx` (now: caches persist an instance's
downloads across rebuilds; `scope = "global"` shares them, with the risk
stated plainly; `rm` deletes a per-instance cache), the `caches` prompt in
`site/src/lib/agent-prompts.ts`, and any snippet in
`site/src/content/examples/parallel-agents.mdx` /
`site/src/content/docs/quick-start.mdx` whose comment claims sharing.
Check: `cd site && pnpm check && pnpm build`.

## Step 3: explore plan for the daemon's package cache

`docs/plans/explore/package-cache.md`: the daemon records the registry
tarballs it fetches for sandboxes and serves them to the next instance
(see that file). Docs only.

## Out of scope

- Real pnpm hardlinks (store on the same mount as `node_modules`): parked.
- A daemon-owned package cache that follows sandboxes onto fleet
  machines: the next step, an idea in
  [package-cache](../explore/package-cache.md).
- The `.git` companion as a cross-instance write path.
