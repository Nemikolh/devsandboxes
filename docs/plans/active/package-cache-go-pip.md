# Package cache: go and pip

The daemon's package cache ([package cache](../../architecture/daemon/package-cache.md),
[Daemon-written package store](../../architecture/daemon/decisions.md#daemon-written-package-store))
serves npm and crates.io. A `go` or `pip` cache still downloads cold for
every instance. This plan adds both registries on the same path: the
registry host is bound and intercepted, the daemon writes the store from
its own fetch upstream, only immutable artifacts are kept, and the
client's own checks are the second line (`go.sum` and the checksum
database for Go, the lockfile hashes or `--require-hashes` for pip).

## What the registries serve (checked against the live hosts)

- **Go, `proxy.golang.org`**:
  - `/<module>/@v/<version>.zip`, `.mod` and `.info` answer `200`
    directly, with no redirect. A module version's files never change.
  - `/@v/list` and `/@latest` change (`max-age=60`).
  - Module paths escape upper case as `!` + lower case
    (`github.com/!azure/…`). Versions include pseudo-versions
    (`v0.0.0-20230101120000-abcdef123456`) and `+incompatible`.
  - The checksum database `sum.golang.org` is a separate host.
- **pip, `files.pythonhosted.org`**:
  - `/packages/<2 hex>/<2 hex>/<60 hex>/<filename>` (wheels and sdists)
    and the same path plus `.metadata` (PEP 658), answered
    `cache-control: immutable`.
  - The index, `pypi.org/simple/<project>/` and `/pypi/<project>/json`, is
    metadata on another host.
  - Older `/packages/source/…` and `/packages/<pyver>/…` forms redirect;
    they aren't the hash-named path.

## Decisions

1. **Bind only the host that serves kept artifacts.**
   - `go` binds `proxy.golang.org`, not `sum.golang.org`.
   - `pip` binds `files.pythonhosted.org`, not `pypi.org`.
   - The metadata hosts keep going direct: binding them would cache
     nothing and add hosts to the member CA. (Mine; npm and crates.io bind
     their index hosts already, and this plan leaves them as they are.)
2. **Kept paths**, added to `broker::packages::tarball::is_tarball`:
   - Go: `/<module>/@v/<version>.zip|.mod|.info`, the module one or more
     segments that also allow `!`, never `@latest` or `@v/list`;
   - pip: only the hash-named `/packages/xx/yy/<60 hex>/<file>` and
     `<file>.metadata`.

   Anything else on these hosts passes through.
3. **pip-ecosystem TLS.** Intercepting `files.pythonhosted.org` affects
   every Python tool in the sandbox, not just pip, so each one has to
   trust the member CA:
   - pip: `REQUESTS_CA_BUNDLE` (already in `CA_VARS`), plus `PIP_CERT` at
     the system bundle;
   - Poetry: `REQUESTS_CA_BUNDLE`;
   - uv: `UV_NATIVE_TLS=1`, since uv ships its own roots otherwise.

   These go in `claims::side_env`, next to `CARGO_HTTP_CAINFO`, when pip's
   host is a cache host. Go needs nothing: it reads the system bundle.
   The e2e test checks each one: pip for real, uv if the image carries
   it.
4. **No new cache names.** `uv` and `poetry` cache dirs (`UV_CACHE_DIR`,
   `POETRY_CACHE_DIR`) aren't `caches` entries. Their downloads still
   reach the store whenever a `pip` cache binds the host. A `uv` cache
   name is parked. (Mine.)

## Step 1: go

- `src/config.rs` `cache_hosts`: `"go" => &["proxy.golang.org"]`; update
  the test `caches_bind_their_public_registry_hosts`.
- `src/broker/packages/tarball.rs` `is_tarball`: a `proxy.golang.org`
  arm. A module-path segment for Go also allows `!`; keep `segment`'s
  rules otherwise (no `%`, no `.`/`..`, no empty). Tests: a plain module,
  a `!`-escaped one, a pseudo-version, `+incompatible`, `.zip`/`.mod`/
  `.info` kept, `@v/list`/`@latest`/a query string passed.
- The serving side of peer fill (`serve::fleet::packages::serves`)
  re-checks `is_tarball`, so Go entries are served to peers with no other
  change. Check it.
- E2E, modeled on `package_cache_end_to_end_with_docker` /
  `package_cache_e2e_child` (`src/commands/run/mod.rs`): a `golang` image
  sandbox with `caches = ["go"]`, two instances each running
  `go mod download -json github.com/pkg/errors@v0.9.1` (a fresh
  `GOMODCACHE` per attempt, `GOFLAGS=-modcacherw`). The first is
  `stored`, the second a `hit` in `access.log` for the `.zip`, and
  `go`'s own `go.sum`/sumdb check passes. Needs the network to
  `proxy.golang.org` and `sum.golang.org`; follow the existing test's
  skip and `CI` rules.
- Docs: `docs/architecture/daemon/package-cache.md` (the Wiring table,
  *What's kept*), `skills/config-toml-spec/SKILL.md` (the `caches`
  sentence listing what goes through the store),
  `site/src/content/docs/services-and-caches.mdx` (the store bullet).
  `docs/status.md`: the limitation line "The package cache serves npm …
  only" no longer names `go`.

## Step 2: pip

- `src/config.rs` `cache_hosts`: `"pip" => &["files.pythonhosted.org"]`.
- `tarball.rs`: a `files.pythonhosted.org` arm for decision 2's paths
  (lowercase hex, exact lengths; the filename one `segment`). Tests: a
  wheel, an sdist, a `.metadata`, kept; `/packages/source/…`, a short
  hash, a query string, passed.
- `src/commands/run/claims.rs` `side_env`: when pip's host is a cache
  host, add `PIP_CERT` at the bundle and `UV_NATIVE_TLS=1`. Extend
  `caches_without_claims_route_their_registries_through_the_shared_port`.
- E2E as in step 1: a `python:3-slim` sandbox with `caches = ["pip"]`,
  two instances each running `pip download six==1.17.0 --no-deps
  --no-cache-dir -d "$(mktemp -d)"`. The wheel is `stored` then a `hit`,
  and pip's TLS works through the member CA. If the image has no uv,
  also `pip install uv` in the test and run `uv pip download` (or
  `uv pip install --target`) once to prove `UV_NATIVE_TLS` works. If
  that's flaky or heavy, report it and keep pip only.
- Docs: as step 1, plus `docs/architecture/credentials/ca.md` where it
  lists the CA variables a cache adds (`CARGO_HTTP_CAINFO`; now
  `PIP_CERT`, `UV_NATIVE_TLS`). `docs/status.md`: the limitation now
  names private registries only.

## Step 3: close

Decisions that outlive this plan go into
`docs/architecture/daemon/decisions.md` (decision 1, binding only
artifact hosts, is the candidate). `docs/status.md`: drop *In progress*,
park the `uv` cache name. Delete this plan.
