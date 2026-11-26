# 0061: Package caches are per instance unless shared explicitly

Status: accepted (2026-11-25).

## Context

`caches` mounted one read-write dir of `shared-volumes/` into every
sandbox of the config root. Package managers trust their own cache:
cargo doesn't re-check a cached `.crate` against `Cargo.lock`, pnpm's
store check keys on mtime, and a shared `CARGO_HOME` holds a
`config.toml` that can set `rustc-wrapper`. So one compromised sandbox
could run code in all the others. Sharing only cargo's data subdirs
doesn't help: the crate cache and the index cache can both be poisoned.
Scoping a cache to one `[sandbox.*]` entry doesn't isolate either, since
those instances already share the base repo's `.git` read-write.

## Decision

- A `caches` entry is per instance by default:
  `shared-volumes/caches/<instance_id>/<dir>`, recorded on
  `Instance.bind_dirs` (`commands::run::mounts::resolve_caches`).
- `{ name, scope = "global" }` is the only way to share one, and `run`
  warns about each global cache every time (`global_cache_warning`). There
  is no scope in between.
- Under `extends`, the last entry per name wins
  (`SandboxProperties::caches`).

## Consequences

- A new instance downloads its dependencies cold. Getting warm starts back
  needs a cache that only the daemon writes, from bytes it downloaded
  itself ([0062](0062-only-the-daemon-writes-the-shared-package-store.md)), never one
  seeded from an instance's own cache.
- `rm` deletes an instance's caches, and `gc` removes any left behind by an
  instance that no longer exists.
