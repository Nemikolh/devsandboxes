# Package cache

The daemon keeps the registry tarballs it downloads, so a new instance
installs warm without any sandbox writing something another trusts. Only
the daemon writes the store, only from its own TLS fetch upstream, keyed
by an immutable tarball URL. The clients' own checks still apply: npm and
pnpm check `integrity` against the lockfile, cargo checks the index
checksum. The daemon parses no registry metadata.

Code: `src/broker/packages/mod.rs` (`Cache`, `Fetch`, `Peer`, `Peers`,
`PEER_WAIT`, `Exchange`, `Served`, `pass_through`, `keepable`,
`fillable`, `Fill`, `Flights`), `src/broker/upstream/pool.rs` (`Pool`,
`Returning`, `MAX_IDLE`, `IDLE_FOR`), `src/broker/upstream/mod.rs`
(`Request::passthrough`),
`src/broker/packages/tarball.rs` (`is_tarball`),
`src/broker/packages/store.rs` (`Store`, `Entry`, `url_key`, `find`,
`LOW_WATER`), `src/serve/fleet/packages.rs` (`serves`, `placer`,
`peers`, `Link`, `BLOB_KIND`), `src/daemon_config.rs` (`PackagesConfig`,
`package_store_from`), `src/key_guard.rs` (`Guard::with_package_store`),
`src/config.rs` (`cache_hosts`, `SandboxProperties::cache_hosts`),
`src/credentials/instance.rs` (`plan`, `Intercept::caches`),
`src/commands/run/claims.rs` (`wire`, `side_env`), `src/broker/policy.rs`
(`admit_connect`), `src/broker/serve.rs` (`Service::serve_packages`,
`Service::packages`, `Dial`).

## Wiring

An instance's `caches` entries bind their tool's public registry hosts,
whatever the entry's scope (`config::cache_hosts`):

| `caches` | Hosts |
| --- | --- |
| `npm`, `pnpm` | `registry.npmjs.org` |
| `yarn` | `registry.npmjs.org`, `registry.yarnpkg.com` |
| `cargo` | `index.crates.io`, `static.crates.io` |
| `go`, `pip` | none |

Private and scoped registries aren't bound: they keep going direct.

`run`'s `claims::wire` binds them on unix and only when the build embeds
the helper (`devsbd::embedded`: without it nothing would listen on the
proxy port), with or without
credential claims, and whether or not `brokered_here` lets claims through
(the cache holds no credential). They go on the instance's shared proxy
port through the same intercept path claims use
([broker](../credentials/broker.md#intercept-mode)):
`credentials::instance::plan` opens the port for them alone when no claim
does (from `PORTS`, kept across `rebuild`) and merges them into its
`hosts`, recording them as `Intercept::caches`. A host an intercept claim
takes (on either port) stays the claim's: its policy and phantoms apply,
nothing is cached. The helper's broker file lists the port and its hosts
(`instance::broker_spec`, written for an intercept side even without
claims), the cache hosts again as the port's `proxy-fallback`, so the
helper answers their `CONNECT`s and hands them to the daemon. With no
route to it (no bridge, no daemon), or when the host refuses the stream
(after retrying a busy one for up to 5 s) or doesn't answer it, the helper
tunnels a cache host's `CONNECT` directly instead of answering `503`: the
install works, uncached ([proxy ports](../helper/in-container.md#proxy-ports)).

The container gets `HTTPS_PROXY`, `NO_PROXY` and the CA variables as for
an intercept claim (`instance::intercept_env`), plus `CARGO_HTTP_CAINFO`
at the same system bundle when cargo's hosts are cache hosts
(`claims::side_env`). The member CA covers the cache hosts and is
installed at create and reinstalled at `start` like a claim's
([ca](../credentials/ca.md#trust-in-containers)).

The broker admits a `CONNECT` to port 443 of a cache host the caller's
record lists (`policy::admit_connect`), terminates its TLS with the
member CA's leaf, and hands the plaintext to `Cache::serve`
([broker](../credentials/broker.md#cache-hosts)). Each request leaves an
`access.log` line of kind `packages` whose verdict is `Served::marker`:
`hit`, `stored`, `peer` (pulled from the placing member,
[Fleet](#fleet)), `missed` or `passed`. A store that can't be opened
leaves the connection served uncached (`pass_through`), the reason on
each line.

A running instance with cache hosts is a holder (`serve::host`
`expects_host`), so the daemon doesn't idle out from under its installs
([host poll](host-poll.md)).

## Fleet

A placed instance uses its worker's cache. Its `run` is a verb on the
worker, against a config under a fleet root, so `claims::wire` binds its
cache hosts there, beside the claims the placing member checks over
`CRED` ([fleet](fleet.md#cred)), and the worker
policy (`worker_policy::Policy::check_run`, `check_config`) passes the
`caches` entries and their env. The worker's member CA covers the hosts
and goes into the container. The worker daemon's bridge to the instance
carries its broker like any of its bridges, the caller its own state key,
so the worker's store serves it
([fleet](fleet.md#the-placed-instance)). Its claims are wired too, but
only a call carrying a `granted` claim's phantom, or a login, goes to the
placing member over `CRED`
([broker](../credentials/broker.md#placed-instances)), and the placer's
answer to it is never cached on either side. Every call it makes without
a credential stays the worker's: to a cache host, its cache's, filled as
below.

### Filled from the placing member

A tarball miss for a placed instance asks the member that placed it
before going upstream. The daemon gives its broker a `packages::Peers`
(`fleet::packages::peers`, through `serve::host::Host::start` and
`broker::serve::Service::with_peers`): from the caller's instance record it names that
member (`fleet::packages::placer`: the one whose fleet root,
`<data>/fleet/<member>`, holds the record's `config_dir`, else its
`folder`) and pulls over its link or a route (`fleet::packages::Link`,
`route::connect`, a `TRANSFER` pull of kind `package-blob`, each read
and write bounded by `PULL_WAIT`). An instance of the worker's own asks
no one.

`Cache::peer_fill` runs under the URL's lead (`Flights`), so concurrent
misses pull once and the others read the blob. The pull, named by the
URL key (`store::url_key`) and at most the store's cap, lands in a temp
file, its size and sha256 checked against the member's header by
`transfer::pull`; the cache hashes it again for its name and commits it
with `Store::commit` as an upstream blob, then answers the request from
the store (`Served::Peer`). A pull carries no `Content-Type`, so the
entry records `application/octet-stream` (`PEER_CONTENT_TYPE`), what the
registries answer tarballs with.

The member answering no blob, a link that's down, any failed check, or
no answer within `PEER_WAIT` (3 s, counted from the pull's start) leaves
the miss to upstream as if no peer were asked. The pull runs on a thread
of its own; one given up on removes what it pulled when it ends, so a
late blob never lands.

The member serves those pulls from its own store (`fleet::packages::serves`,
from `Shared::serve_channel` for every link peer's `TRANSFER` stream):
only a 64-hex URL key whose entry's URL hashes to it and is a cache
host's tarball (`tarball::is_tarball`), its blob a regular file of the
entry's size (`store::find`, which reads the files without opening a
`Store`, and touches the entry's last use). The client's own checks
still apply to what it's answered.

## The serving core

`Cache::serve` answers the requests of one intercepted connection to a
registry host, in plaintext inside the TLS the broker terminates, until
either side closes (keep-alive as the broker's own loop,
`RequestHead::keep_alive`). `Cache::request` answers one, given its head,
and returns an `Exchange` (status, `Served`, reason) for the caller's log.
Upstream calls go through `Fetch`, which the broker's `Upstream`
implements; the answer goes back through `broker::serve::Respond::plain`,
hop-by-hop fields dropped as for any brokered call.

## What's kept

`keepable` decides, from the request alone:

- kept: a `GET` with no body, no `Authorization` and no `Cookie`, on a
  path `tarball::is_tarball` names for the host:
  - `registry.npmjs.org`, `registry.yarnpkg.com`: `/<name>/-/<file>.tgz`,
    `<name>` a package, `@scope/pkg` or `@scope%2fpkg`;
  - `static.crates.io`: `/crates/<name>/<version>/download` (what cargo
    fetches: the index's `config.json` `dl` is
    `https://static.crates.io/crates` with no markers, so cargo appends
    `/{crate}/{version}/download`) and
    `/crates/<name>/<name>-<version>.crate`;
- passed through, streamed both ways, never kept: everything else, so
  packuments, cargo's sparse index on `index.crates.io`, search, audit,
  any other method, and authenticated (private) packages.

## Upstream

A kept request is fetched as every brokered call is: `Accept-Encoding:
identity`, one connection per request, so the store holds the
registry's bytes as served. A passed-through one is sent with
`Request::passthrough`, the client's own `Accept-Encoding` (its
`Accept-Encoding` fields joined, `identity` when it sent none), and its
answer streams back as encoded, `Content-Encoding` kept: packuments
are large JSON documents and pnpm fetches one per dependency, so an
identity answer multiplies what crosses the link and the bridge several
times over. A bodiless `GET` or `HEAD` one also reuses connections
(`upstream::pool`): its connection goes back to the `Upstream`'s pool
once its answer's body has ended where its framing says (an HTTP/1.1
answer without `Connection: close`, nothing buffered past it), up to
`pool::MAX_IDLE` per authority for `pool::IDLE_FOR`; one taken from the
pool that fails before an answer is tried again on a new connection.
Each request leaves `ms` and `bytes` on its `access.log` line
(`Exchange::ms`, `Exchange::bytes`).

A kept request's answer is stored only when it's a `200` whose end its
framing proves (`fillable`): a `Content-Length` within the cap, or
chunked, and not decoded on the way. A body delimited by the
connection's end can't tell a drop from its end, so it's answered and not
kept. The key is the URL as requested: `https://<host><path>`.

## Store

`<cache>/devsandbox/packages/` (`$XDG_CACHE_HOME`, else `~/.cache`;
`daemon_config::package_store_from`), one per machine:

- `blobs/<sha256>`: each tarball once, named by its sha256;
- `index/<sha256 of the URL>` (`store::url_key`): an `Entry`, TOML with
  `url`, `sha256`, `size` and the upstream's `content-type`;
- `tmp/`: files being written, cleared at `Store::open`.

On a miss the body streams to the client and through `Fill` into a temp
file, hashed as it goes. Once the upstream body ends where its framing
says (and matches its `Content-Length`), the file is synced and
`Store::commit` renames it into `blobs/`, then writes the entry the same
way. A blob or an entry appears only by rename, so a reader sees a whole
file or none. A body cut short, a dropped connection or a non-`200`
never lands: its temp file is removed. A client that goes away mid-body
doesn't stop the fill: `Fill::drain` reads the rest into the file.

`Store::lookup` checks the entry's URL and the blob's size, so a
mis-sized or missing blob is a miss, never served. A hit answers `200`
with the blob, its `Content-Length` and the stored `Content-Type`, with no
upstream call.

## One fetch per URL

`Flights` holds the URLs being fetched to be kept. The first miss leads
(`Lead`, which wakes the waiters when dropped, a panic included); a miss
for the same URL meanwhile waits, then reads the blob. When the lead kept
nothing (failed, not a `200`, too large), each waiter fetches for itself
and keeps nothing (`Served::Missed`). The lead looks the URL up once more
after joining, so a fetch that ended between its lookup and its join
isn't repeated.

## Eviction

The cap is `[packages] max-gib` in `daemon.config.toml` (20 by default;
`PackagesConfig::max_bytes`). A tarball larger than the cap is answered
and not kept. `Store` counts the blobs' bytes at open and on every
commit; when a commit puts the store over its cap, `Store::evict` scans
it and removes the least recently used blobs, their entries first, until
under `LOW_WATER` (90%) of the cap. A blob's last use is its newest
entry's mtime, set at write and touched on every hit. Blobs no entry
names (a crash between the two renames) go first, and unreadable entries
are removed. Commits and evictions hold one lock, so an eviction never
takes a blob whose entry is being written.

## Guarded from containers

A container that could write the store would poison every instance's
installs, so `key_guard` refuses a bind or build path covering the store
dir or inside it (`Guard::with_package_store`, on in `Guard::from_env`),
like the member key and the credential broker's files.
