> Archived 2026-11-26. Historical, may be wrong; do not use as a reference.
> Current: [architecture/daemon/package-cache.md](../../architecture/daemon/package-cache.md),
> decision [Daemon-written package store](../../architecture/daemon/decisions.md#daemon-written-package-store)

# Package cache: the daemon keeps what it downloads

[Per-instance caches](../../architecture/instances/decisions.md#per-instance-caches)
gave every instance its own package cache, so every new instance
downloads cold. This plan brings back warm starts without one sandbox
writing anything another trusts. Only the daemon writes the shared
store, and only from bytes it downloaded itself from the real registry
over TLS. An instance's own cache dir is never a source: that instance
wrote it.

## Decisions

1. **Intercept, don't configure.** A sandbox's registry traffic reaches
   the store through the path intercept claims already use. The helper's
   proxy port takes `CONNECT host:443` for a bound host
   (`devsbd/src/proxy.rs` `handle`), the broker terminates TLS with the
   member CA (`broker::serve::Service::open_intercept`,
   `intercept::server_config`), and `HTTPS_PROXY` plus the CA variables
   point tools there (`credentials::instance::intercept_env`). No tool
   config changes and lockfiles are untouched.
2. **`caches` turns it on, with no other knob.** An instance whose
   `caches` lists a tool gets that tool's registry hosts bound, global
   caches included:
   - `pnpm`, `npm`: `registry.npmjs.org`;
   - `yarn`: `registry.npmjs.org` and `registry.yarnpkg.com`;
   - `cargo`: `index.crates.io` and `static.crates.io`.

   `go` and `pip` aren't part of this plan.
3. **Trust comes from the daemon's own fetch.** Only the daemon writes the
   store, from its own TLS fetch upstream, keyed by an immutable tarball
   URL. The clients' own checks are the second line: npm and pnpm check
   `integrity` against the lockfile, cargo checks the index checksum on
   download. The daemon parses no registry metadata. Each blob's sha256 is
   recorded for peer transfers.
4. **Only immutable tarballs are kept.**
   - Kept: a `GET` answered `200`, on a known tarball path (npm
     `/<pkg>/-/<file>.tgz`, scoped packages included; crates.io's download
     path, which the implementer checks against the index's `config.json`
     `dl`), with no `Authorization` or `Cookie` on the request.
   - Passed through uncached, streamed: everything else, including
     metadata (packuments, the sparse index) and authenticated (private)
     packages.
5. **A missing daemon doesn't break an install.**
   - A cache host with no route (no bridge, no daemon) gets a direct
     tunnel from the helper instead of the `503` a claim host gets. The
     download is then uncached.
   - When a claim also intercepts one of these hosts, the claim wins: its
     policy and phantoms apply, nothing is cached.
6. **The store lives in `<cache>/devsandbox/packages/`, one per machine.**
   - Layout: `blobs/<sha256>` plus an index from URL to sha256 and size.
   - Capped at 20 GiB by default (`[packages] max-gib` in
     `daemon.config.toml`), evicting the least recently used first.
   - One download per URL at a time: concurrent requests for a URL being
     fetched wait for it, then read the blob.
   - `key_guard` refuses any bind covering the store.
7. **Fleet.**
   - A placed instance uses its worker's store. The cache holds no
     credentials, so it doesn't wait on brokering claims for placed
     instances (`claims::brokered_here`).
   - On a miss, the worker asks the member that placed the instance over a
     new `TRANSFER` kind, before going upstream. `transfer::pull` checks
     size and sha256 against the peer's header. Peers are the user's own
     daemons, and the client's checks still apply.
8. **Private and scoped registries aren't intercepted**: they keep going
   direct. Only the public hosts above are bound.

## Step 1: the store and its serving core

A module that answers one intercepted HTTP/1.1 exchange for a cache host:
serve a kept tarball from the store, otherwise fetch upstream, streaming
to the client and, when keepable (decision 4), into a temp file that's
hashed and renamed into the store. Nothing is wired yet.

- Where: `src/broker/packages/` (or `packages.rs`), next to the broker's
  HTTP core. Reuse `broker::head::read_head` for the request,
  `broker::upstream::Upstream::send` (bodies stream through
  `Response.body`) and its response head parsing. No new HTTP crate;
  `sha2` is already a dependency.
- Store: decision 6. Write with a temp file and rename, so a reader never
  sees a partial blob. The index tolerates a crash mid-write. Eviction runs
  after a write when the store is over its cap. Single-flight per URL.
- Config: a `packages` table on `daemon_config::DaemonConfig`
  (`max-gib`), modeled on `ServeConfig`.
- `key_guard`: refuse a bind or build path covering the store dir (see
  how `daemon_config::credential_files` feeds it).
- Tests in `#[cfg(test)]`, with a fake upstream through whatever seam
  `Upstream` has, or one added the way the broker's own tests do:
  - a kept tarball is served the second time without upstream;
  - an `Authorization` request isn't kept;
  - metadata isn't kept;
  - a partial upstream body never lands in the store;
  - two concurrent misses fetch once;
  - eviction respects the cap.
- Docs: a new `docs/architecture/daemon/package-cache.md` (present tense,
  symbols), linked from `docs/architecture/overview.md`; the
  `daemon.config.toml` keys where `docs/architecture/config.md` or
  `docs/architecture/daemon/role.md` lists them.

## Step 2: wiring on the host

Bind the cache hosts for an instance whose `caches` lists the tool, and
dispatch them to step 1's core.

- `src/commands/run/claims.rs` `wire`: it returns early when the instance
  has no claims (`found.is_empty()`), and builds `Intercept` only
  `if let Some(shared) = planned.proxy`. Cache hosts must produce an
  intercept side with no claims too: a proxy port (from
  `credentials::instance::PORTS`, kept by `rebuild` like `prior_port`), the
  hosts merged into the shared port's `hosts` (a host a claim takes stays
  the claim's), `intercept_env`, `member_cert` over `bound_hosts`, the
  bundle probe. For a `cargo` cache, also `CARGO_HTTP_CAINFO` at the
  bundle.
- Record which bound hosts are cache hosts on
  `credentials::instance::Intercept` (a new field), so the broker can tell
  them apart. The record is in `state.toml`: no wire struct in
  `src/serve/` should change, but if one does, update
  `npm/devsandboxes/index.d.ts`.
- Host-to-tool mapping: next to `config::known_cache`, one place.
- `src/broker/serve.rs` `Service::serve` / `open_intercept`: for a host the
  instance records as a cache host, and that no claim takes
  (`policy::intercept_claim` is `None`), do the TLS handshake as for a
  claim and hand the stream to step 1's core, with an `access.log` line
  of its own (cache hit or miss). Keep policy and phantoms off this path.
- Trust install: `install_trust` / `refresh_trust` / `reinstall_running`
  key off `Instance.intercept`, so a claim-free instance with cache hosts
  must flow through them unchanged. Check `run/mod.rs` where
  `install_trust` is called.
- Tests:
  - unit tests for the host set and for `wire` with caches and no claims;
  - unit tests for claim precedence;
  - a `#[test_utils::docker_test(helper)]`: a sandbox with
    `caches = ["npm"]` runs `npm pack <tiny pkg>` (or similar) twice
    across two instances, and the second is served from the store
    (a store entry exists and the access log shows a hit). Use
    `test_support::runtime_cmd()`, never a literal `docker`.
- Docs: `package-cache.md` (wiring), `docs/architecture/credentials/broker.md`
  (*Intercept mode*: cache hosts), `docs/architecture/credentials/ca.md`
  (when the CA is installed), `docs/architecture/instances/mounts-and-state.md`
  (the `caches` bullet), `skills/config-toml-spec/SKILL.md` (`caches`:
  registry traffic goes through the daemon's store).

## Step 3: the helper falls back to a direct tunnel

`devsbd/src/proxy.rs` `handle`: for a cache host with no route
(`route()` is `None`), `open_tunnel` as for an unbound host instead of
`broker::refuse`. The helper learns which hosts these are from the broker
file it already reads for `ProxyPort.hosts` (find where that's written on
the host, `src/devsbd/` / `credentials::brokerfile`). Files shared with the
helper through `#[path]` count as helper code: rerun
`scripts/build-devsbd.sh` before the helper tests. Test next to
`a_bound_host_with_no_route_gets_a_503_and_bad_heads_a_400`. Docs:
`docs/architecture/helper/in-container.md` (the proxy port),
`docs/architecture/helper/bridges.md` if it states the `503`.

## Step 4: placed instances use their worker's cache

A placed instance's `run` happens on the worker. Check that step 2's
wiring applies there: the worker's bridges carry a broker
(`src/serve/host.rs`, `Service::from_host`), `brokered_here` only gates
claims, and the worker policy (`src/worker_policy.rs`) doesn't refuse
anything the cache adds. Fix what doesn't hold. Test at the level fleet
tests already run placed runs (`src/serve/fleet/code/`, `dialer.rs` tests).
Docs: `docs/architecture/daemon/fleet.md` (what a placed instance gets),
`package-cache.md`.

## Step 5: a worker fills its store from the placing member

On a miss for a placed instance, before going upstream, the worker pulls
the blob from the member that placed it, with a new `TRANSFER` kind
(`src/serve/fleet/transfer.rs`: `pull`, `Receivers::serves`, modeled on
`mesh::serves` for `BUNDLE_KIND`). Name = hex sha256 of the URL, so the
peer looks it up in its index. A peer that lacks it, or a link that's
down, falls through to upstream within a short bound, so a miss never
stalls an install for long. Served blobs go into the worker's store like
upstream ones. Docs: `fleet.md` (the kind), `package-cache.md`.

## Step 6: close the plan

ADR for decisions that hold. `docs/status.md`: drop *In progress*, add
limitations: `go`/`pip` not cached, no daemon means uncached, instances
without the helper (`cargo install` builds), off unix. Archive this plan.
