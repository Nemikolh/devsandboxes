# Package cache: the daemon keeps what it downloads

Status: explored, nothing decided. Follows
[ADR 0061](../../decisions/0061-package-caches-are-per-instance-unless-shared-explicitly.md),
which gives each instance its own cache and makes every new instance
download cold.

The goal is to get warm starts back without one sandbox writing anything
another one trusts. A cache is only safe to share if the daemon itself
downloaded the bytes from the real registry. Bytes copied from an
instance's cache dir are not safe: that instance wrote them, so any
sandbox can poison them. That's today's hole, one hop removed.

## Shape

- **Observe, don't harvest.** A sandbox's registry traffic goes through a
  host proxy that downloads from upstream over TLS. Much of the path
  exists already: the helper's `HTTP_PROXY` bridge
  ([bridges](../../architecture/helper/bridges.md)) and the broker's
  intercept mode, which terminates TLS with the per-member CA sandboxes
  trust ([broker](../../architecture/credentials/broker.md),
  [ca](../../architecture/credentials/ca.md)).
- **Serve, don't seed.** A new instance's `pnpm install` / `cargo fetch`
  gets tarballs from the proxy at loopback speed, and the tool fills the
  instance's own cache itself. Copying into a cache dir would mean writing
  each tool's on-disk format. Cargo's `registry/cache/*.crate` is easy;
  pnpm's content-addressed store and its index files, and npm's cacache,
  are tied to tool versions. Disk use is the same as copying: each tarball
  once on the host, plus each instance's cache.
- **Only immutable artifacts are kept.** Tarball URLs never change content:
  npm `<name>/-/<name>-<version>.tgz`, crates `<name>/<version>/download`
  on `static.crates.io`, go `@v/<version>.zip`, PyPI `files.pythonhosted.org`.
  Each is also checked against its upstream hash before it's kept: npm
  `integrity` from the packument, the crate checksum from the index,
  `go.sum` / sumdb, the PyPI digest. Metadata (packuments, the cargo sparse
  index, go `@v/list`) changes over time, so it goes straight through or
  is cached for a short TTL.
- **Concurrent starts share one download:** single-flight per URL, so N
  instances starting together fetch once.
- **Fleet.** Keyed by URL and hash, so a machine that misses asks a peer
  over the links before the registry, and rejects a body whose hash doesn't
  match. This is how the cache follows a sandbox onto another machine.

## Open questions

- **CA trust.** Today a container trusts the member CA only when one of its
  claims intercepts a host. A package cache needs it in every sandbox that
  uses it, and some tools need their own variable on top
  (`NODE_EXTRA_CA_CERTS`, `CARGO_HTTP_CAINFO`, `PIP_CERT`, `SSL_CERT_FILE`).
  The alternative is explicit registry URLs per tool (`npm_config_registry`,
  a cargo `replace-with` in the instance's `CARGO_HOME/config.toml`,
  `GOPROXY`, `PIP_INDEX_URL`) over plain HTTP to the helper, with no TLS
  interception at all.
- **Private registries.** Their credentials belong in the broker, never in a
  sandbox. Does a cached private tarball stay limited to the sandboxes whose
  claims could fetch it?
- **Git and `file:` dependencies.** Leave them out of the cache: they have no
  immutable URL and hash to check against.
- **Eviction.** A size cap per machine, least recently used first.
- **Where it runs.** In the daemon next to the broker, or a separate
  listener. Is it opt-in per cache (`caches = [{ name = "pnpm", via =
  "daemon" }]`) or on by default?
- **pnpm hardlinks.** Linking needs the store and `node_modules` on one
  mount, which is a separate parked item. Without it pnpm copies, today
  and with this cache.
