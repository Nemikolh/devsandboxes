# 0062: Only the daemon writes the shared package store

Status: accepted (2026-11-26). Builds on
[0061](0061-package-caches-are-per-instance-unless-shared-explicitly.md).

## Context

0061 made package caches per instance, so every new instance downloaded
cold. Getting warm starts back by sharing any instance's cache, or by
copying from one, would bring back the hole 0061 closed: whatever an
instance writes, it can poison.

## Decision

- A sandbox's npm and crates.io traffic for a tool its `caches` lists
  goes through the daemon by intercepting the registry hosts
  (`config::cache_hosts`, `claims::wire`). No tool config is written and
  lockfiles aren't changed.
- Only the daemon writes the shared store (`broker::packages`), and only
  from its own TLS fetch upstream: a `GET` `200` on an immutable tarball
  URL, with no credentials on the request. Everything else passes through
  uncached. The daemon parses no registry metadata. The clients' own
  checks (npm `integrity`, cargo's index checksum) are the second line.
- With no route to the daemon, the helper tunnels a cache host directly
  (`proxy-fallback`): an install never fails because of the cache.
- A claim intercepting the same host wins.
- Fleet: a placed instance uses its worker's store, which fills a miss
  from the member that placed the instance (the `package-blob` `TRANSFER`
  kind, sha256-checked, bounded by `packages::PEER_WAIT`) before going
  upstream. Peers are the user's own daemons.

## Consequences

- Every sandbox with an npm or cargo cache trusts the member CA for those
  registry hosts, and a running one keeps the daemon up (`expects_host`).
- No helper (`cargo install` builds) or off unix means no package cache:
  downloads go direct.
- Adding a registry is one entry in `config::cache_hosts` plus that
  host's tarball path rule in `broker::packages::tarball`.
