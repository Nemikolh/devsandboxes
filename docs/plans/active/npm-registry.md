# npm registry

Status: planned, nothing built (*Rollout*). The official registry
(`registry.npmjs.org`) first, as devsandbox's first **native claim**.
Needs the [broker](../../architecture/credentials/broker.md) (intercept mode,
presence asks; `CRED` over the fleet for placed instances, built:
[Placed instances](../../architecture/credentials/broker.md#placed-instances),
[CRED](../../architecture/daemon/fleet.md#cred)) and builds
on [package-cache](../../architecture/daemon/package-cache.md) and the
claim contract
([claims](../../architecture/credentials/claims.md)).
Design row: [Credentials and access](../../../site/src/content/architecture/secrets.mdx)
("npm, PyPI, cargo registries", to be rewritten with this plan).

## Goal

- `npm install` in a sandbox installs the user's private packages from
  `registry.npmjs.org` with no npm token in the sandbox: only a phantom.
- `npm publish` from a sandbox reaches only the packages its config
  names for writes (`access.npm.publish`), is asked every time, and
  works with npm's 2FA.
- While an `npm` credential is granted to the sandbox, nothing in it
  can mint, list or widen an npm credential with the brokered one, and
  an in-sandbox `npm login` through the broker doesn't hand it a real
  session token. A call that carries the user's own key (a token in
  their `.npmrc`, not the phantom) goes uninjected as today, and what
  that key can do is the user's.
  Without one (*granted*, *Native claims*: read from the home, so a
  broken config doesn't change it; an unreadable `credentials.toml`
  isn't wired at `run`, and one that breaks after refuses the login
  until fixed), npm in the sandbox works as today: a login there gets
  the registry's own session token, and the token commands then go
  with it, uninjected (*Minting and login*). One that goes around the proxy (`env -u
  HTTPS_PROXY`, an `https-proxy` setting) reaches the registry
  directly: network isolation is a non-goal
  ([Credentials, not the network](../../architecture/credentials/decisions.md#credentials-not-the-network)), the same limit as
  [Auth hosts fail closed](../../architecture/credentials/decisions.md#auth-hosts-fail-closed).
- No devcontainer feature: devsandbox wires every sandbox whose image
  has JS tooling, with or without a login, and the user opts in to the
  credential with `devsandbox login npm` at any time, with no rebuild or
  restart for sandboxes created by this release or later (an older one
  gets the claim at its next `devsandbox rebuild`: pre-1.0, no
  migration), except after a devsandbox upgrade that changed the `npm`
  claim since the sandbox's `run`, where the broker names `devsandbox
  rebuild <instance>`, and in a sandbox where `npm login` was run
  before the host login (its session token stays the user's key:
  `npm config delete //registry.npmjs.org/:_authToken` there (`npm logout` fails once the session token has expired: it awaits `DELETE /-/user/token/…` before clearing the line, `lib/commands/logout.js`), then `devsandbox start <instance>` brings the phantom line back; *Wiring*). Lifecycle commands
  (`npm ci` in `postCreateCommand`) get the credential when the user
  logged in before `run`; a login after `run` reaches them at the next
  rebuild, every exec after it at once.
- Wiring never makes a sandbox that doesn't use the credential worse
  than today, for everything `run` can see: where devsandbox can't wire
  npm without changing the sandbox's own proxy, CA, npm config, token
  or mounts, it doesn't wire it; with nothing to inject, every call
  goes as it does today, without a token. What `run` can't see is a
  named limit, `access.npm.enabled = false` the opt-out (*When `run`
  wires it*).
- Tarballs fetched without the credential keep the
  [package cache](../../architecture/daemon/package-cache.md)'s warm
  copies: every unscoped package, and scoped ones outside the read
  fence. Scoped packages the fence injects aren't cached (*The package
  cache*).

Not in the first rollout: other registries' credentials (later steps,
*Alternative registries*). Out of scope:
git dependencies' credentials (*Git dependencies*), trusted publishing
(OIDC) from a sandbox.

## Native claims

Three ways a claim reaches an instance, after this plan:

| | where the pinned part comes from | who wires it (env, files, `ca`) | what selects it at `run` | approval |
|---|---|---|---|---|
| feature claim (`github`, `sentry`) | the feature's `customizations.devsandbox.credentials.<kind>` (`claim::from_customizations`) | the feature | the feature in the config (`commands::run::image`, `feature.metadata.credentials` into `Found`) | the user approves each version |
| built-in claim (`anthropic`, `chatgpt`) | devsandbox (`credentials::builtin::SOURCES`) | an agent feature naming the kind (`claim::wire_builtin`, `BUILTIN_WIRING`) | a feature naming it; none, nothing is wired | none (`home::record_builtin`) |
| **native claim** (`npm`) | devsandbox, as a built-in | devsandbox (its own wiring), plus any feature naming the kind | `run` itself, no feature, credential or not: when the image has JS tooling and wiring would change nothing else for the sandbox, else `access.npm.enabled = true` (*When `run` wires it*) | none, as a built-in |

A native claim is a built-in that also ships its wiring, so `run` can
add it to the instance's `instance::Found` with no feature. Native
support comes in two kinds:

The two kinds differ in whether the credential needs a user action;
the wiring itself is automatic in both:

- **Automatic credential**: works in every sandbox with nothing to do,
  the user's own key from the host. The ssh-agent relay is today's case
  (`relay_first = cfg!(unix) && devsbd::embedded()`,
  [ssh-agent](../../architecture/helper/ssh-agent.md#mode-is-decided-at-run)).
  It isn't a claim, and no claim is of this kind in this plan.
- **Opt-in credential**: the wiring is on in every sandbox it applies
  to (*When `run` wires it*), with or without a credential, and does
  nothing with the credential until the user logs in on the host. For `npm` that's
  `devsandbox login npm`. Until then every registry call goes upstream
  without a credential, as today, through the broker (*Installs*; the
  costs of that path, and where it isn't taken, in *When `run` wires
  it*).

A native claim keeps the contract every claim has (`claims.rs` module
header): "a claim with no credential here is wired anyway, so a later
`login` works without a rebuild". A `devsandbox login npm` after the
sandbox exists needs no rebuild and no `start`, because nothing in the
container depends on the credential:

- the phantom is minted at `run` whatever the home holds
  (`instance::plan`, `mint_phantom`), and the phantom line holds only
  `{phantom}`, not a login variable, so devsbd writes it at `run` and
  every `start` (`devsbd::broker`'s `write_phantom`, *Wiring* for
  when) from the
  broker file (`instance::broker_spec`), which holds no credential
  either;
- the broker resolves the credential per call: for a call carrying the
  phantom it reads `credentials.toml`, the file store and the
  instance's config each time (broker.md *Per connection*, "Nothing is
  cached"; *Policy* step 5, `home::resolve`), so the next npm request
  after the login is injected;
- the claim's version needs no approval: `devsandbox login npm` stores
  the login with `home::Approve::Builtin` (`home::store_login`, which
  records `shipped_version`), `run` records it too
  (`home::record_builtin`), and policy
  step 6 takes the recorded copy or the built-in this devsandbox ships.
  The one case that wants a rebuild is today's for every built-in: a
  devsandbox upgrade that changed the `npm` claim between the sandbox's
  `run` and the login leaves the instance pinned to a version the home
  never recorded, which step 6 refuses naming `devsandbox rebuild
  <instance>`. For a native claim that's one more case of *can't
  inject*, below, so the upgrade never breaks public installs.

What resolves at `run` and per call:

| state | at `run` | per call |
|---|---|---|
| one credential | wired; its version recorded approved (`record_builtin`) | reads in the fence injected, writes fenced and asked, an in-sandbox `npm login` refused (*Minting and login*) |
| **no credential**: `credentials.toml` reads (a missing one is empty) and grants no `npm` credential to the instance, whatever else fails | wired; no warning (every sandbox without an npm account would get one), except for a config error the user should see: a bad `access.npm.as` (`TokenKind::parse`, or `tokens::pick` refusing it for the claim's tokens) warns and the run goes on | can't inject, relayed as is |
| `credentials.toml` unreadable or invalid at `run` (`home::load`) | not wired, with a warning: a skip, since its auth routes would be refused (fail closed) where today `npm login` works | |
| **broken**: a credential is granted, or the home becomes unreadable after `run`, and: a `resolve` error while the home holds an `npm` entry (several granted, `access.npm.credential` naming another kind's; with no `npm` entry it's *no credential*), a `credentials.toml` write failing (`home::update` recording the version), `tokens::pick` or `TokenKind::parse` of `access.npm.as` failing | wired, with a warning quoting the reason; the run goes on | can't inject, reworded |
| **broken**, per call only, with a credential granted: the config failing to load or resolve (`serve::Files::access`: a typo saved in `devsandbox.toml`, the sandbox renamed) or another `sources.access` error (today `policy::read_sources`' `503`), the per-request `State::load_at` in `Service::request` failing (today a `503` before `policy::decide` runs), the instance pinned to a version the home never recorded (today a refusal naming `devsandbox rebuild <instance>`) | | can't inject, reworded |

*Granted* is decided from the home alone where it must be: an `npm`
entry `home::resolve` would return, or a `resolve` error while the home
holds an `npm` entry (several granted, `access.npm.credential` naming
one that isn't `npm`'s), with the config's
`access.npm.credential` when the config reads, else by the profile
grant alone (`Entry::profiles`, the instance's profile from its
`state.toml` record; any `npm` entry counts when `state.toml` can't be
read either). So a typo in `devsandbox.toml` on a host with no `npm`
credential is still *no credential*.

**Can't inject means strip everything.** With no credential put in, a
call can gain nothing a client without a token doesn't get from the
registry today, so the broker forwards every call on the native
claim's host, read or write, the audit `POST` and a publish included,
with the phantom's header removed (`policy::strip`). No scope, fence,
presence or `never` decision runs; the connection's claim (known since
`Service::open_intercept`) and the phantom's pinned prefix
(`dsbx_npm_`) are all it needs. The answer depends on why:

- **no credential: relayed as is**, as a client with no token gets it
  today: public reads and the audit `200`, private reads and writes
  `401`, an anonymous `npm login`'s OTP challenge included (npm prompts
  only on `EOTP` or a `401` whose body holds `one-time pass`,
  `lib/utils/auth.js`, so a reworded `403` would hide it). A stripped
  read writes no `access.log` line (*Performance*);
- **broken: reworded.** An upstream `401` becomes the broker's `403`
  naming the reason (`devsandbox rebuild <instance>`, the config error,
  `access.npm.credential`, the file's error), as today's refusal does,
  through `Service::stripped_401`; other answers are relayed. Nothing
  is lost: the auth routes are refused in every broken state (a
  credential is granted or the home unreadable: *Minting and login*,
  fail closed), so no OTP challenge is reworded. The first
  such call on a connection writes its `access.log` line with the
  reason; the rest of that connection's stripped reads don't (one
  reason per connection; writes and refusals keep their lines).

Before the strip run, in this order, the checks every claim gets plus
the auth routes. In `Service::request`: `guard::check_host` (the `Host`
matches the `CONNECT` target), `guard::refuse_browser` (no `Origin` or
`Sec-Fetch-Site`), the WebSocket refusal. Then in `policy::steps`, at
step 2 where auth hosts are refused: the auth routes, refused while the
home grants an `npm` credential to the instance (*granted*), any
version, or `credentials.toml` can't be read, so in every broken state
and never with no credential. Then `route::check_path` (no
dot-segment, encoded dot or empty segment) and the phantom-slot checks
(a phantom in a slot the claim doesn't inject, or twice, is a leak).
npm's own requests pass all the shape checks: one `Host`, no browser
headers, no upgrade, normalized paths, the token once in
`Authorization`. A browser's request doesn't (*When `run` wires it*,
limits).

The pinned `fallback` (step 6) covers what devsbd's `broker::open`
sees as a failure before `Accept`: no route to the daemon, a busy
refusal (`proto::REFUSED_BUSY`), no answer. A failure after `Accept`,
in `Service::open_intercept` (`state.toml` unreadable, `admit_connect`
refusing, the leaf or TLS failing), closes a stream the client already
got `200 Connection Established` for: npm sees the connection drop.
That's a limit, the same in every claim and `caches` sandbox today
(*When `run` wires it*).

A feature's claim keeps failing the run on a `resolve` error, as today
(`claims::check_credentials_at`): a native one mustn't, since the run
may have nothing to do with npm.

### When `run` wires it

The rule: **wiring `npm` must never make a sandbox that doesn't use the
npm credential worse than today, for everything `run` can see.** Each
cost wiring adds is removed or justified in the table below; each
condition under which wiring would change what such a sandbox's tools
get makes `run` not wire `npm`, with one note naming the condition and
`access.npm.enabled`. What `run` can't see is a named limit, with
`access.npm.enabled = false` (and a rebuild) as the opt-out. Per call,
*can't inject* keeps devsandbox-side failures from breaking a public
install.

`run` doesn't wire `npm` when any of these holds:

- not unix, or no helper embedded (`devsbd::embedded`: nothing would
  listen on the proxy port). `enabled = true` doesn't change these. A
  placed instance is decided by these same conditions on the worker,
  then checked by its placer (*Fleet and placement*);
- the image facts say no JS tooling, or are unknown (Apple `container`,
  whose `image_passwd` answers `None`; a facts read that failed, which
  isn't cached and is tried again at the next `run`);
- the container would get any proxy setting from anywhere: one of
  `HTTPS_PROXY`, `https_proxy`, `HTTP_PROXY`, `http_proxy`,
  `ALL_PROXY`, `all_proxy` or `NODE_USE_ENV_PROXY` in the image `ENV`,
  `containerEnv`, `--env` (the layers `instance::original_proxy_env`
  reads) or `remoteEnv` (every exec; it never reaches the broker file),
  `NO_PROXY` or `no_proxy` in `remoteEnv`, or any proxy the runtime
  would inject, which `run` reads where the runtime does: for docker,
  the client config's `proxies` (`$DOCKER_CONFIG/config.json`, else
  `~/.docker/config.json`; its `default` entry or the daemon host's,
  any of `httpProxy`, `httpsProxy`, `allProxy`, `noProxy`: docker's CLI
  sets the container's proxy variables from it, an explicit `-e`
  winning, so the wiring's `HTTPS_PROXY` or `NO_PROXY` would silently
  replace it); for podman, any of those variables in devsandbox's own
  env (podman passes its process's proxy env by default,
  `--http-proxy`). Why each matters: wiring sets `HTTPS_PROXY`,
  `https_proxy`, `NO_PROXY`, `no_proxy` and `NODE_USE_ENV_PROXY=1`
  (`instance::intercept_env`), the last making Node read `HTTP_PROXY`,
  `HTTPS_PROXY` and `NO_PROXY` (Node's docs), so a layer's `HTTP_PROXY`
  that Node ignores today would start carrying Node's plain HTTP;
  devsbd's own upstream proxy comes from the broker file
  (`original_proxy_env`), so an injected or `remoteEnv` proxy would be
  dialed past, a non-`http://` one gets a `502` on every dial
  (`Upstreams::via`), and `registry.npmjs.org` would leave from the
  host, not through the proxy. A layer's own `NO_PROXY` alone isn't a
  skip: `instance::no_proxy` merges it into the wiring's. The four
  `instance::proxy_overrides` checks still warn as today when something
  slips past;
- any layer or `remoteEnv` sets a variable the wiring would set: the
  proxy ones above, and the two CA variables a native-only wiring sets,
  `NODE_EXTRA_CA_CERTS` and `DENO_CERT` (*the CA rule*, below). Other
  CA variables (`SSL_CERT_FILE`, `SSL_CERT_DIR`, `CURL_CA_BUNDLE`,
  `REQUESTS_CA_BUNDLE`, `AWS_CA_BUNDLE`, a tool's own) aren't a skip:
  the wiring leaves them as set, and their only effect is the limit
  every non-Node client has;
- any layer or `remoteEnv` sets an `npm_config_*` variable, matched as
  npm does (`@npmcli/config` `loadEnv`: `/^npm_config_/i`, `_` read as
  `-` outside nerf-darted keys), naming `userconfig` (npm would read
  another user config than the one the phantom line is in), `cafile`
  or `ca`;
- **any auth for the registry in a layer `run` can read.** npm takes a
  registry's auth by key, not by layer: `npm-registry-fetch`'s
  `getAuth` walks the request URL's nerf darts from the deepest path
  up (`//registry.npmjs.org/<path>/`, then `//registry.npmjs.org/`,
  then `//registry.npmjs.org`) and at each takes, in order,
  `:_authToken`, `:_auth`, `:username` with `:_password`, then
  `:certfile` with `:keyfile`, each key's value the highest layer's
  (`@npmcli/config` `get`). `getCredentialsByURI`, which `npm whoami`
  and `npm login` use, orders them differently (`certfile`/`keyfile`
  first without returning, then `_authToken`, `username`+`_password`,
  `_auth`), but both take `_authToken` before any other auth, which is
  what matters here.
  So the phantom at `//registry.npmjs.org/:_authToken` in the user
  config beats a higher layer's `_auth`, `username`/`_password` or
  cert for the same dart (a repro with npm 11.19.1 against a fake
  registry:
  a project `_auth`, a project `username`+`_password` and an env
  `npm_config_//registry.npmjs.org/:_auth` all went out as the
  phantom), and only a higher layer's `_authToken`, or any auth at a
  deeper dart, beats it. Rather than tell those apart, `run` skips on
  any of those six keys, at any `//registry.npmjs.org` dart, in: an
  `npm_config_*` variable in a layer or `remoteEnv`, matched
  case-insensitively as `loadEnv` does (`NPM_CONFIG_//registry.npmjs.org/:_auth`
  included), and the workspace's and `folders`' `.npmrc` (read on the
  host). Un-nerfed `_auth`, `_authToken`, `username` and `_password`
  don't count: `getAuth` reads only nerf-darted keys
  (`npm-registry-fetch` `lib/auth.js`, `hasAuth`), so they send nothing
  for the registry, today and wired alike (in a file they also fail
  `config.validate()`, which checks the global, user and project
  layers, not env: `npm_config__auth=… npm ping` sends no auth). In the user
  config, devsbd's line mode yields to the same six keys (*Wiring*);
- any layer or `remoteEnv` sets `NPM_TOKEN` or `NODE_AUTH_TOKEN`, the
  names `${…}` auth lines use (npm's docs, `actions/setup-node`): such a
  line may sit in the image's global npmrc, which `run` doesn't read;
- the `.npmrc` of the workspace folder or of any `folders` entry (the
  host dirs `folders::mount_folders` resolves and mounts), read by `run`
  on the host before create, sets `cafile` or `ca`: npm run in that
  folder reads it as its project config;
- the broker's upstream client couldn't be built, or the registry's
  name resolves where the broker won't dial (it never connects: a dead
  proxy or blocked port is a limit below): `run` builds the broker's
  upstream client in its own process
  (`broker::upstream::Upstream::from_host`: TLS roots, the host's
  `https_proxy`/`HTTPS_PROXY`/`all_proxy`/`ALL_PROXY`, which must be
  `http://`), and resolves the host against the check the broker
  dials through, proxy or not (`broker::upstream` resolves and runs
  `addr::checked` before it opens a tunnel, then tunnels to the checked
  address, never the name: `proxy.rs` header; `addr::allowed`, not
  `private`: `10/8`, `100.64/10`, `198.18/15` and the rest refused, so
  a fake-ip resolver (Clash, mihomo: `198.18.0.1/16`) or split-horizon
  DNS sending the registry to a private mirror is caught). Today the
  container dials the registry itself and those work; wired, every
  npm call would get the broker's `403` for a refused address
  (`UpstreamError::Refused`) or its `502` for a failed client. The
  lookup is a `getaddrinfo` call `run` makes itself (`libc`, a
  dependency already) to read its code: `EAI_NONAME` (the host's
  resolver says the name doesn't exist, where the broker would answer
  `UpstreamError::Unresolved`'s `502`) skips; `EAI_AGAIN`, `EAI_FAIL`
  and other failures (offline, a resolver timing out) don't, as they
  say nothing lasting about the resolver;
- `credentials.toml` can't be read (`home::load`, the load `run` does
  for the native credential): wired, the sandbox would be broken and
  its auth routes refused, failing an `npm login` that works today;
- the image's CA bundle holds certs its distro tool wouldn't keep: the
  facts probe, in its throwaway container, lists the bundle's certs
  (each by its first base64 line), runs the same rebuild
  `trust::INSTALL_SCRIPT` would (`update-ca-trust extract`, else
  `update-ca-certificates`; none, and the install only appends, so
  nothing to check), lists them again, and records whether any went
  missing (`bundle_rebuild_drops`, cached with the facts). Installing
  the member CA would drop those certs, so a hand-appended corporate
  root, or a corporate bundle copied over the system one, skips the
  wiring;
- the member CA can't cover the native claim's hosts: `native::skip`
  calls `MemberCa::load_or_create` and `ensure_hosts` for them first
  (what `claims::member_cert` does later for every bound host; the set
  only grows, so the later call finds nothing new for them, and
  `native::skip` returns the `grew` it saw, which `claims::wire` ORs
  into `MemberCert::grew` so `run`'s `reinstall_running` still fires on
  a reissue, as ca.md *Trust in containers* says), and a failure,
  which today is `member_cert`'s "TLS to them will fail in the sandbox"
  warning, skips the wiring;
- `~/.npmrc` is under a mount that isn't this instance's own
  (`instance::shared_cover`, the check `render_files` makes), where the
  line wouldn't be written, or would be written into a file other
  sandboxes share.

`enabled = true` wires past all but the first condition, with a
warning naming what breaks (a replaced proxy or CA variable, a user
key outranked, the
image's own token outranked), as a `caches = ["npm"]` sandbox has it
today.

Limits, which `run` can't see; the opt-out is `enabled = false`:

- clients other than Node's calling `registry.npmjs.org` themselves:
  `https_proxy` sends them through the broker, whose leaf for that host
  is member-CA-signed, and the member CA is in the image's system
  bundle only (`install_trust`, `Intercept::bundle`). A client that
  verifies against the system bundle works (curl and Go by default,
  Python's `ssl`); one that doesn't, or is pointed elsewhere, fails TLS
  for that host alone: Python `requests` (certifi, or
  `REQUESTS_CA_BUNDLE`/`CURL_CA_BUNDLE`), the AWS SDKs' bundle,
  `SSL_CERT_FILE`/`SSL_CERT_DIR` set to another bundle, tool config
  files (`.curlrc`, pip.conf `cert`, `~/.aws/config` `ca_bundle`),
  Java's `cacerts`, and browsers: Chromium on Linux verifies against
  its NSS db and Firefox its own store, so with `https_proxy` set (the
  devsbd browser wrapper, `browser.rs`, sets no proxy or cert flag;
  Playwright adds `--proxy-server` only when asked) a page fetching
  `registry.npmjs.org` gets `ERR_CERT_AUTHORITY_INVALID`. A browser,
  trusted, would still be refused: the browser guard refuses any request with
  `Origin` or `Sec-Fetch-Site` before policy, so before the strip. The
  guard stays: it is what keeps a page in the sandbox's browser from
  driving the broker (`broker::guard` header), and a native claim gets
  no exception. Pages on `www.npmjs.com` aren't affected (not bound);
  step 0 checks how often a non-Node client or a browser fetches the
  registry itself;
- proxy and CA variables the image's shell startup files export
  (`/etc/profile.d`, `~/.profile`): `devsandbox exec` runs a login shell
  (`commands::exec`'s `SHELL_FALLBACK_CMD`, `-lc`), which sources them
  after the container env, so a `profile.d` `NODE_EXTRA_CA_CERTS` makes
  npm through the broker miss the member CA and every install fail, and
  a `profile.d` `https_proxy` takes over from the wiring's. `run` reads
  the image `ENV`, not those files; probing a login shell in the facts
  container was weighed and not taken (*Ideas weighed*);
- `credentials.toml` becoming unreadable after `run` (an unreadable one
  at `run` skips the wiring): the sandbox is then broken, its auth
  routes refused (fail closed), so an in-sandbox `npm login` fails until
  the file is fixed;
- the host's egress past the checks `run` makes: `run` builds the
  upstream client and resolves the name but never connects, so a dead
  or authenticating host proxy (`https_proxy` set, `http://`, but
  answering `407` or not at all) or outbound `443` blocked on the host
  while the container gets out (its own route, another network) gets
  wired, and every npm call the broker's `502`;
- npm config `run` doesn't read: the image's global or user npmrc, a
  nested package's `.npmrc` below the workspace or a `folders` dir (npm
  reads the project config at its prefix, the nearest `package.json`
  up, so a subpackage's own `.npmrc` counts there), a dir not mounted
  from the host, and anything written in the container after the build
  (dotfiles, `postCreateCommand`, a script, `npm config set -g`). A `cafile` or `ca` there makes npm trust only that
  CA and fail TLS against the broker for `registry.npmjs.org`; a
  literal registry token in the global npmrc is outranked by the
  phantom line (*Open questions* 7). A token in the user's `~/.npmrc`
  isn't a limit: devsbd sees it and writes no line (one whose key
  holds `${` included); a `~/.npmrc` that's a symlink is, and `run`
  notes it;
- a member CA that fails to install (`claims::install_trust` notes
  "TLS to … fails there until it is") or a helper that isn't serving
  the proxy port (`devsbd::prepare` failing is noted; a failed
  broker-file write or daemon start is only a note today, and nothing
  at `start` acts on `ensure_recorded` failing): HTTPS through the
  proxy fails until it's fixed, as in every claim or `caches` sandbox
  today;
- a proxy set in containers.conf (`http_proxy`, or proxy env podman
  reads at its own start) that devsandbox's env doesn't show, or a
  docker daemon-level proxy for pulls (which reaches no container);
- a daemon whose env or resolver differs from `run`'s (started from
  another environment, a resolver changed since `run`): the egress
  check above reads `run`'s, and the daemon answers `502` (`Service::from_host`
  logs "brokered calls answer 502", or the name doesn't resolve) or
  `403` (a refused address);
- a failure after devsbd's stream is accepted (*Native claims*:
  `Service::open_intercept`): the connection drops, no fallback;
- the wait before the direct fallback: with no bridge, devsbd's
  `broker::open` waits for one (`route_held(HTTP_PROXY, HOLD,
  GAP_HOLD)`: 1 s, or 5 s while a host drains) before dialing
  `registry.npmjs.org` direct, where an unwired sandbox dials at once;
  `run` can't see the daemon going down later;
- a root added to the image's bundle after the build (a lifecycle
  command `cat`-ing it in): the bundle check reads the image only, and
  `trust::INSTALL_SCRIPT` rebuilds the bundle whenever it runs again
  (`claims::reinstall_running` in every running intercept instance
  when the member CA grows, `refresh_trust` at `start` on a new
  fingerprint), dropping that root.

Today a sandbox with no claim and no `caches` gets none of the proxy
side: `claims::wire` returns before planning when nothing is found and
no cache host is bound. What wiring costs a sandbox `run` does wire:

| cost | where | handled |
|---|---|---|
| `HTTPS_PROXY`, `https_proxy`, `NO_PROXY`, `no_proxy`, `NODE_USE_ENV_PROXY=1` and the CA variables on the container env, and the helper's shared proxy port | `instance::intercept_env`, `instance::plan` | justified: every HTTPS `CONNECT` goes through devsbd, which dials a host it doesn't bind from the container, as the tool would ([in-container](../../architecture/helper/in-container.md#proxy-ports)). devsandbox sets no `HTTP_PROXY`, and a sandbox with any proxy setting isn't wired, so plain HTTP stays direct; `NODE_USE_ENV_PROXY=1` makes Node's own `fetch` and `https` follow `HTTPS_PROXY`, where today Node ignores proxy env, so every Node HTTPS call goes through devsbd's tunnel. The price of no rebuild after login (the env is fixed at create). A `caches = ["npm"]` sandbox has it already |
| CA variables: **the CA rule** | `intercept_env`, `commands::run` | when the native claim is the only reason the sandbox has the proxy (no feature claim, no `caches`), the wiring sets `NODE_EXTRA_CA_CERTS` and `DENO_CERT` only, the variables of the clients the claim is for; otherwise all four `instance::CA_VARS`, as every claim and `caches` sandbox has them today. A sandbox setting either of the two isn't wired. Every other trust setting stays the user's: `REQUESTS_CA_BUNDLE`, `AWS_CA_BUNDLE` (which botocore reads before a profile's `ca_bundle`), `CURL_CA_BUNDLE`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, tool config files (`~/.aws/config` `ca_bundle`, `.curlrc`, pip.conf `cert`). Cost: a non-Node client calling `registry.npmjs.org` itself fails TLS unless it trusts the system bundle the member CA is installed in (a limit); every other host is a plain tunnel, untouched |
| the member CA in the image's bundle (`claims::install_trust`, at create and `start`), its name set growing by `registry.npmjs.org` once (`MemberCa::ensure_hosts`) | ca.md *Trust in containers* | justified: name-constrained to the bound hosts |
| the image's bundle rebuilt: `trust::INSTALL_SCRIPT` runs `update-ca-certificates` or `update-ca-trust extract`, which rebuild the bundle from the distro's anchors and drop a root appended to the file by hand (on `devcontainers/base:ubuntu`, a root `cat`'d into it: 1 before, 0 after) | `claims::install_trust` | removed: such an image isn't wired (the bundle condition) |
| a throwaway container per `run` probing the system bundle (`claims::probe_bundle`, uncached) | `claims::wire` | removed: the bundle path and whether JS tooling is on the `PATH` join the cached image facts, two shell checks in the container that reads `/etc/passwd`, once per image (step 1) |
| `registry.npmjs.org` dialed from the host, not the container: the host's proxy, TLS roots and resolver, and the broker's address check, where today the container's apply | `broker::upstream` | justified: the broker must see the call to inject. What `run` can check skips wiring (the egress condition); the rest is a limit |
| every `registry.npmjs.org` request through the broker: TLS, the per-call file reads, a fresh upstream connection, an `identity` answer | broker.md *Per connection*, *The call* | measured against a bar step 7 must meet (*Performance*): stripped and uninjected calls relay compression (step 7a), and keep-alive or memoized reads land before step 7 if step 0's numbers miss the bar |
| the helper's direct fallback lost for `registry.npmjs.org`, so with the daemon down npm gets `503` | in-container.md *Proxy ports*, `instance::broker_spec` | removed: the claim pins `fallback` (step 6); the direct path carries only the phantom, which the registry takes as no token. It isn't free: a limit, the wait before it |
| a broker-side failure (config, home, state) answering `503` to every npm call | `policy::read_sources`, `Service::request` | removed: can't inject strips; the answer is relayed with no credential and reworded naming the reason when broken |
| an in-sandbox `npm login` refused | step 5 | removed while the home grants the sandbox no `npm` credential, whatever the config or state (stripped and relayed, it works as today), an unreadable home at `run` being a skip and one after `run` a limit; with one, justified: a session token minted in the sandbox would go around the fence the login on the host set up |
| one line added to the user's `~/.npmrc` | *Wiring* | justified: every other line kept, none written when the user has their own key for the registry; nothing else in npm's config changes |
| an env phantom replacing the sandbox's own `NPM_TOKEN` | *Wiring* | removed: no `phantom.env` |
| with `caches = ["yarn"]`, yarn classic's scoped tarballs on `registry.yarnpkg.com` carrying the phantom, so no longer cached | `packages::keepable` | removed: a phantom-only `Authorization` is dropped on cache hosts before `keepable` (*The package cache*, step 6) |
| an `access.log` line per npm request (thousands per `npm ci`), rotating gh, sentry and agent history out of the 10 MiB file (`audit::MAX_BYTES`, one `.1`) | `broker::audit` | narrowed: a native claim's read sent upstream with no credential (no credential to inject, or an unscoped or `other` read) writes no line, a broken connection's reads one line with the reason; injected calls, writes, refusals and asks do, as every claim's. Cache lines (kind `packages`) stay as a `caches` sandbox has them today |
| `claims::warn_foreign_files` warning of an existing `~/.npmrc` | `commands::run::claims` | removed: it doesn't look at `line` files; a skipped write is noted from the writer's own exit (*Wiring*) |
| a missing `~/.npmrc` created before the lifecycle commands when a credential resolved at `run`, so a `stow` of it in `postCreateCommand` meets a plain file | *Wiring* | justified: the sandbox uses the credential, and without it `npm ci` there couldn't reach a private package; recovery named |
| `has_claims` counting `npm`, so every JS sandbox gets `binds::warnings`' and `global_cache_warning`'s claims clause | `commands::run` (`mod.rs`) | narrowed: counted only when the credential `run` resolves while deciding the claim (before `has_claims`) is there; a login after `run` adds the clause at the next rebuild (advice, not policy) |

Per sandbox, `[sandbox.<name>.access.npm] enabled` overrides the
detection: `false` never wires it (a sandbox that wants no proxy env,
or sets its own), `true` wires it past the conditions as above (a tool
installed after the image is built, by `postCreateCommand` or nvm at
runtime, which the probe can't see). `enabled` is a field of `config::Access`, read only for a
native kind; on any other kind `run` refuses it naming the native
kinds. It changes only what the sandbox is wired with: turning it on
grants no credential, which still needs the login and a profile grant,
so it widens nothing the config boundary guards
([Config is the security boundary](../../architecture/decisions.md#config-is-the-security-boundary)).
`config::sandbox_hash` drops `access` today (edits there apply per call,
no rebuild); it keeps `access.<kind>.enabled`, the one field that
changes the container, so a change to it is config drift like any
(`commands::drift_decision`), applied at the next rebuild.

A feature may still wire `credentials.npm` (a yarn feature setting its
own variable, say). Its wiring joins the native one as built-in
wirings join today (`instance::select`, `Selected::wirings`), and a
feature naming the kind selects the claim whether or not a credential
resolves, as for any built-in. A feature's own claim on
`registry.npmjs.org` is refused from then on, as for any built-in's
host (`claim::parse`: "is the built-in `npm` claim's"). No feature in the
features repo claims that host today.

Messages naming a wiring today all say "feature `<ref>`"; a native
wiring's say "devsandbox's `npm` wiring" instead (step 1 lists them).

## The `npm` claim

`src/credentials/builtin/npm.json`, intercept mode, in the claim
contract's fields:

| field | value | why |
|---|---|---|
| `upstreams` | `registry.npmjs.org`, `private: false`, `fallback: true` (new, step 6) | `private` marks a LAN upstream, whose uninjected calls get a bare `401` and are never dialed (broker.md *Policy* step 4); the public registry isn't one, and its stripped and anonymous reads must reach it. `fallback`: the helper dials it direct when the broker can't take it (*The package cache*) |
| `inject` | `Authorization: Bearer {token}` | what npm sends for `_authToken` (npm-registry-fetch `getHeaders`) |
| `phantom` | pinned prefix `dsbx_npm_`, + 24 base62 (`instance::mint_phantom`) | npm reads any string; not `npm_…`, which secret scanners match; pinned as every built-in's is, so all wirings share it |
| `tokens.accept` | `npm_` | npm's granular tokens; a pasted phantom is refused already (`instance::looks_like_phantom`) |
| `login` | `paste`, hint and `create` at `https://www.npmjs.com/settings/~/tokens`, and a `note`: sandboxes where `npm login` was run take this login after `npm config delete //registry.npmjs.org/:_authToken` there and `devsandbox start <instance>` | no OAuth app to broker; npm's own `npm login` mints a session token, which a sandbox's own `npm login` leaves in its `~/.npmrc` (*Wiring*) |
| `check`, `checkShows` | `GET /-/whoami`, `username` | the login's check; a 401 there marks the credential broken |
| `refusal` | `json`, field `error` | npm prints the registry's `error` |
| `other` | `strip` (new, step 3) | npm has many read routes; unlisted reads go anonymous, unlisted writes are refused |
| `never` | token and profile routes (*Minting and login*); unpublish, owner, access, team-grant and trusted-publishing routes (*Publish*) | they mint, list or widen a credential, or change who may publish |
| auth routes | `npm login`'s and OIDC's (step 5) | refused phantom or not, while the home grants an `npm` credential to the instance (*Native claims*: *granted*), any version, or `credentials.toml` can't be read |
| `challenges` | `otp` (new, step 4) | 2FA's `401` reaches npm |
| package fence | `{package}` (new, steps 2-3) | *Installs* and *Publish* |

Scopes, each route's `{package}` read by the grammar in *Route grammar*:

| scope | routes | presence |
|---|---|---|
| `install` | `GET /{package}`, `GET /{package}/{version}`, `GET /{package}/-/{file}` | no |
| `audit` | `POST /-/npm/v1/security/advisories/bulk` | no |
| `package.read` | `GET /-/package/{package}/dist-tags`, `GET /-/package/{package}/visibility`, `GET /-/package/{package}/collaborators` | no |
| `account.read` | `GET /-/whoami` | no |
| `publish` | `PUT /{package}` (publish and deprecate: same route, see *Publish*), `POST /-/stage/package/{package}` | `{package}` |
| `tags` | `PUT /-/package/{package}/dist-tags/{tag}`, `DELETE /-/package/{package}/dist-tags/{tag}` | `{package}` |

`install` and `package.read` are the package reads, fenced alike
(*Installs*). Every npm write command reads first, and its read lands
in one of them, so it gets the credential exactly when the package's
reads do (a scoped package `access.npm.publish` names is read with it
too; an unscoped one's reads go stripped and work, the package being
public: `GET /left-pad?write=true` and `/-/package/left-pad/dist-tags`
answer `200` anonymously):

| command | read before the write | write |
|---|---|---|
| `npm publish`, `npm stage publish` | `GET /{package}` (`#registryVersions`, `pacote.packument`) | `publish` |
| `npm deprecate` | `GET /{package}?write=true` (a route with no query constraint ignores the query) | `publish` (`PUT /{package}`) |
| `npm dist-tag add`, `rm` (and `ls`) | `GET /-/package/{package}/dist-tags` (`fetchTags`, which throws on a non-2xx or empty answer) | `tags` |
| `npm unpublish` | `GET /{package}?write=true` | `never` |
| `npm owner ls`, `add`, `rm` | `GET /{package}`; `add`/`rm` also `GET /-/user/org.couchdb.user:{name}` (`other`, stripped; anonymously the registry answers `401` `{"ok":false}`, so the broker's `403` stops `add`/`rm` there, before the write) | `never` (`PUT /{package}/-rev/{rev}`), never reached |
| `npm access get status`, `list collaborators`, `set` | `GET /-/package/{package}/visibility`, `/collaborators` | `never` (`POST /-/package/{package}/access`) |
| `npm access grant`, `revoke` | none | `never` (`PUT`, `DELETE /-/team/{scope}/{team}/package`) |
| `npm trust` (`github`, `gitlab`, `circleci`, `revoke`; `list`) | `GET /-/package/{package}/trust` (`list`, `other`, stripped) | `never` (`POST /-/package/{package}/trust`, `DELETE /-/package/{package}/trust/{id}`) |
| `npm access list packages` | `GET /-/org/{scope}/package`, `/-/user/{scope}/package`, `/-/team/{scope}/{team}/package` | none |
| `npm stage list`, `view`, `download` | `GET /-/stage`, `GET /-/stage/{id}`, `GET /-/stage/{id}/tarball` | `approve` (`POST /-/stage/{id}/approve`), `reject` (`DELETE /-/stage/{id}`): `other`, refused |

The last two rows name no package, so no fence can place them: they go
stripped under `other`, and a private org's list or a staged version
answers as to anyone without a token (a `401` becomes the broker's
`403`, step 3). Approving or rejecting a staged version is the
maintainer's, on npmjs.com or the host's npm, never the sandbox's:
that's the human step staged publishing exists for (the 2026-09-18
changelog: a maintainer "approves its release with two-factor
authentication"; npm/cli `lib/commands/stage/approve.js` sends it
through `otplease`). Under `other: strip` both writes are refused. The
visibility read in `libnpmpublish` (`ensureProvenanceGeneration`) runs
only for `--provenance`, which needs a CI's OIDC: out of scope.

The routes are npm's own, read from npm/cli's source:
`libnpmpublish/lib/publish.js` (`PUT` of `spec.escapedName`, or
`POST /-/stage/package/<name>` for `npm stage publish`),
`lib/commands/deprecate.js` (`PUT /<name>` with the edited packument),
`lib/commands/dist-tag.js`, `lib/commands/owner.js` and
`libnpmpublish/lib/unpublish.js` (`PUT` and `DELETE /<name>/-rev/<rev>`),
`libnpmaccess` (`POST /-/package/<name>/access`, `PUT` and `DELETE
/-/team/<scope>/<team>/package`), `lib/trust-cmd.js` and
`lib/commands/trust/` (`POST`, `GET /-/package/<name>/trust`, `DELETE
/-/package/<name>/trust/<id>`), arborist's
`audit-report.js` (`POST /-/npm/v1/security/advisories/bulk`, sent by
every install unless `audit=false`, and by `npm audit`; the current
source has no `/-/npm/v1/security/audits/quick` fallback), `npm-profile`
(`POST /-/v1/login`, `PUT /-/user/org.couchdb.user:<name>`,
`/-/npm/v1/tokens`, `POST /-/npm/v1/user`) and `lib/utils/oidc.js`
(`POST /-/npm/v1/oidc/token/exchange/package/<name>`).

Tokens, as npm has them now ([github.blog changelog, 2025-12-09](https://github.blog/changelog/2025-12-09-npm-classic-tokens-revoked-session-based-auth-and-cli-token-management-now-available/)):
classic tokens are revoked, `npm login` gives a two-hour session token,
and granular tokens are what's left to paste, write tokens lasting at
most 90 days and enforcing 2FA unless *Bypass 2FA* is set. Since
2026-07-31 a bypass-2FA token can't create or delete tokens or change
package access or maintainers, and npm targets January 2027 for such
tokens to lose direct publish
([changelog](https://github.blog/changelog/2026-07-31-restricting-npm-bypass-2fa-granular-access-tokens/)).
Since 2026-09-18 a token can be *Read and write (stage only)*: it can
`npm stage publish` (npm CLI 11.15.0+, Node 22.14.0+) for a maintainer
to approve with 2FA, and npm refuses its direct `npm publish`. It keeps
moving dist-tags and deprecating
([changelog](https://github.blog/changelog/2026-09-18-stage-only-npm-tokens-for-safer-automation/)).
So the login hint names a read-only token for installs and a stage-only
one for publishing. A token's kind can't be told from its string, so
the hint is all devsandbox can do about it. A token past its expiry
answers `401`, the check marks it broken, and the broker's `403` names
`devsandbox login <credential>`, the credential that served the call
(`serve::Service::unauthorized`'s `todo`, as for any claim): `npm` for
the default name. With no credential at all the claim can't inject,
and the registry's own answer reaches npm (*Native claims*).

`audit` is a scope, not a write under `other: strip`, which would
refuse it and leave a refusal in every install's log. It's injected, as
npm sends it with the registry's token anyway. The body names the
dependency tree, private names included, which npm sends without
devsandbox too. Not presence: it changes nothing.

## Wiring

The native wiring, parsed by the same rules as a feature's
`credentials.npm` (`claim::wire_builtin`):

- `phantom.files`: one line, `//registry.npmjs.org/:_authToken={phantom}`,
  in the remote user's `~/.npmrc`, the user config every npm reads by
  default (`@npmcli/config`: `userconfig` defaults to `~/.npmrc`), with
  a new write mode, `line` (native wirings only). devsbd writes
  phantom files today as whole files, as the owner (`write_phantom`,
  `switch_user`), replacing one only while it still holds the phantom
  (`write_file`, `replaceable`). In `line` mode it writes only a file
  the owner owns (or a missing one, created `0600`): it runs as the
  owner and replaces by temp file and rename, so a file another user
  owns (a root-owned `~/.npmrc` from the image) or can't be read is left
  alone, and `run` notes it (*leaves a symlink alone*, below). In a
  file it writes it keeps every other line byte for byte, and the
  mode, and:
  - with no other auth key for the registry in the file (`_authToken`, `_auth`, `username`, `_password`, `certfile` or `keyfile`, at any `//registry.npmjs.org` dart:
    the keys `getAuth` reads, *When `run` wires it*), puts its line in place of its earlier one (a value
    with the phantom's pinned prefix) or appends it;
  - with one (the user's own token, an `npm login` they ran in the
    sandbox, a `${NPM_TOKEN}` line), drops its own line and writes
    nothing else: the user's key passes, uninjected. npm expands env
    vars in keys too (`@npmcli/config`: `envReplace(key, this.env)`), so
    a key holding `${` (`//${REG_HOST}/:_authToken`) may name the
    registry; devsbd can't expand it as npm would (it doesn't see the
    exec's env), so any auth key holding `${` (one of the six suffixes
    after it) counts as the user's and devsbd yields;
  - leaves a symlink or a non-file alone, as `write_file` does. A
    `~/.npmrc` a dotfiles step links in (`stow`, `ln -sf`) gets no
    phantom line and a later `devsandbox login npm` doesn't reach that
    sandbox: a limit (step 7's status list). Whoever writes the line
    notes it: the writer exits `SKIPPED_EXIT` (`devsbd::broker`) with
    the reason ("a symlink", "owned by another user", "not readable"),
    and `run` and `devsandbox start` turn that into "`~/.npmrc` is a
    symlink: left alone, so the `npm` claim's tools there won't use the
    broker". `claims::warn_foreign_files` doesn't look at `line` files
    (an existing `~/.npmrc` is the normal case, and a link a dotfiles
    step makes comes after it runs).
  When it's written, so that lifecycle commands (`npm ci` in
  `postCreateCommand`) see it whenever the user uses the credential,
  and a sandbox that doesn't sees no new file before its dotfiles step:
  - **at create's daemon start** (before every lifecycle hook,
    `lifecycle::Hook::ALL`), into an existing `~/.npmrc` always (it's
    already a plain file, so a dotfiles step meets what it meets
    today), and into a missing one only when an `npm` credential
    resolved at `run`. The broker file carries this per line entry
    (`brokerfile::PhantomFile::create`, `false` when no credential
    resolved), and the daemon's writer creates a missing file only
    when it's set;
  - **after the lifecycle commands**, for a missing file left
    uncreated: `run` re-syncs the broker file with `create` set
    (`devsbd::sync_broker`) and makes one `devsbd phantom-write --line`
    exec as the owner, before it returns;
  - **at every later daemon start** (`create` set from then on), and at
    every `devsandbox start` through the same exec, after
    `ensure_recorded`, running or not (`commands::start::start_logged`,
    both branches): a daemon already running doesn't rewrite unless the
    broker file changed (a same-build daemon then takes it over).
  The cost of the early create: a sandbox whose user logged in before
  `run` and whose dotfiles step `stow`s `~/.npmrc` meets a plain file
  and Stow refuses, failing `postCreateCommand` (it uses the
  credential, so the rule allows it; named in step 7's status list).
  Recovery: `stow --adopt`, a dotfiles step that removes `~/.npmrc`
  first, or `access.npm.enabled = false`. A login after `run` reaches a
  `postCreateCommand` only at the next rebuild, the lifecycle commands
  having run already. chezmoi writes regular files, so a `chezmoi
  apply` replacing `~/.npmrc` drops the line until the next daemon
  start or `devsandbox start` (or, run in a lifecycle command, until
  `run`'s write right after). So `npm config set` (which rewrites
  `~/.npmrc` whole, phantom line included) and an `npm login` to
  another registry keep their changes, and a dropped line comes back
  at the next `devsandbox start` or daemon start.
  One case this costs: an `npm login` to `registry.npmjs.org` in the
  sandbox, run before the host login (it isn't refused then), replaces
  the phantom line with a two-hour session token (`lib/commands/login.js`:
  `setCredentialsByURI`, then `save('user')`), and devsbd then yields to
  it like any user key. A later `devsandbox login npm` doesn't reach
  that sandbox: npm sends the session token, uninjected, until it
  expires and the registry answers `401`. devsbd can't tell that token
  from one the user pasted (step 0 checks whether session and granular
  tokens differ in shape; if they do, replacing a session token at
  `start` once a credential resolves is a later change, not planned).
  The recovery is `npm config delete //registry.npmjs.org/:_authToken` there (`npm logout` fails once the session token has expired: it awaits `DELETE /-/user/token/…` before clearing the line, `lib/commands/logout.js`), then `devsandbox start <instance>`; `devsandbox login npm`'s note says so (the claim's
  `pinned.note`, shown at login), and once a credential resolves the
  auth routes keep it from happening again.
  Nothing else in npm's config changes: no global config is replaced,
  so the image's global npmrc, its `prefix`, and an nvm node's own
  `<version>/etc/npmrc` read as today, and every npm on the `PATH`
  reads the same line. Under a shared mount the line isn't written
  (*When `run` wires it*: a skip condition).
- No `phantom.env`. An env phantom would be one more `-e` written after
  the config's own (`run`'s `extra_env` follows `containerEnv` and
  `--env` on the `docker run` line, and the later one wins), so a
  sandbox whose image `ENV` or `containerEnv` sets `NPM_TOKEN` to a
  real token (`"NPM_TOKEN": "${localEnv:NPM_TOKEN}"`, common for a
  `.npmrc` line `//npm.pkg.github.com/:_authToken=${NPM_TOKEN}`) would
  get the phantom instead, and that other registry a worthless token.
  The user's `NPM_TOKEN` and their `${NPM_TOKEN}` lines stay theirs: a
  real token on `registry.npmjs.org` goes upstream uninjected (*the
  user's own key passes*). A feature wiring `credentials.npm` may still
  name an env var; that's its choice, as for any built-in.
- No `ca` variable: npm trusts `NODE_EXTRA_CA_CERTS`, which
  `instance::intercept_env` sets (*When `run` wires it* for a value the
  sandbox sets itself). npm's
  `https-proxy` defaults to `HTTPS_PROXY` through make-fetch-happen, and
  `noproxy` to `NO_PROXY` (npm/cli `definitions.js`).
  `package_cache_end_to_end_with_docker` (`commands::run::tests`)
  already runs `npm pack` through that path.

npm's config precedence (npm/cli `@npmcli/config`): command line, then
`npm_config_*` env, then the project's `.npmrc`, then the user's
(`~/.npmrc`, where the phantom line is), then the global one. What each
override does:

| the user's own setting | effect |
|---|---|
| any registry auth key (`_authToken`, `_auth`, `username`/`_password`, `certfile`/`keyfile`) in a project `.npmrc` of the workspace or a `folders` dir, or in an `npm_config_*` env | `run` doesn't wire `npm`: a higher layer's `_auth`, basic or cert loses to the phantom's `_authToken` (`getAuth` takes `_authToken` first for a dart, whatever its layer) |
| a registry auth key in a CLI flag (`--//registry.npmjs.org/:_auth=…`) or in a nested package's `.npmrc` | a limit: `_authToken` there wins, `_auth`, basic or cert there lose to the phantom |
| an auth key for the registry in `~/.npmrc` (their token, an in-sandbox `npm login`, a `${NPM_TOKEN}` line) | devsbd writes no phantom line: their key passes (with `NPM_TOKEN` unset, npm keeps `${NPM_TOKEN}` literally, `env-replace.js`, and private reads `401`, as today) |
| a registry token in the image's global npmrc | outranked by the phantom line: a limit (*When `run` wires it*), the common `${NPM_TOKEN}` and `${NODE_AUTH_TOKEN}` forms caught by the skip on those variables |
| `npm_config_userconfig` set | npm reads another user config, so `run` doesn't wire `npm` |
| `registry=` elsewhere, or a scope's `@x:registry=` | that registry goes direct; this claim isn't involved |
| `https-proxy` / `proxy` set in an npmrc | npm skips the broker and sends the phantom to the real registry, which treats it as no token: public reads, tarballs and the audit `POST` answer `200`, private packages and `/-/whoami` `401` |
| `ca` / `cafile` set | Node trusts only that CA, so the member CA fails TLS: a skip condition where `run` sees it, else a limit |

npm (since 7.10) sends a registry's token on every request under its URL
(`setCredentialsByURI`: "We just always send auth if we have it, only to
the URIs under the nerf dart"). So with the claim wired, every
`registry.npmjs.org` request carries the phantom. That's what *The
package cache* is about.

Other clients (step 0 spikes them, step 9 wires what passes):

- **pnpm** and **bun** read `~/.npmrc` for auth, so they should get
  the phantom line as npm does; step 0 checks it, and whether bun
  honors `HTTPS_PROXY` and `NODE_EXTRA_CA_CERTS` or only the system
  bundle (which carries the member CA anyway, `credentials::trust`).
- **yarn**, classic and berry, is out until step 9. Both default to
  `https://registry.yarnpkg.com`, not `registry.npmjs.org`. yarn classic
  reads `.npmrc` but, for its default registry, sends the
  `//registry.npmjs.org/` token to `registry.yarnpkg.com`
  (`src/registries/npm-registry.js`: "If sending a request to the Yarn
  registry, we must also send it the auth token for the npm registry"),
  and only for scoped packages unless `always-auth` is set. berry's
  `npmRegistryServer` defaults to the same host and it reads
  `npmAuthToken` (`YARN_NPM_AUTH_TOKEN`) from `.yarnrc.yml`. That host
  is no upstream of the `npm` claim, so the phantom goes there
  unswapped and private packages fail (it's a cache host with
  `caches = ["yarn"]`, which passes authenticated requests through).
  Public installs keep working. Wiring yarn means either adding
  `registry.yarnpkg.com` as a second upstream (if it accepts npm tokens
  for private packages, which step 0 checks: then it's fenced, cached
  and CA-covered like `registry.npmjs.org`), or pointing yarn at
  `registry.npmjs.org` through its own config. A user can do the
  second today with `registry=https://registry.npmjs.org/` in `.npmrc`
  (classic) or `npmRegistryServer` (berry).

## Installs

Private packages are always scoped, and unscoped ones always public
([About scopes](https://docs.npmjs.com/about-scopes/)). The broker uses
that:

- a read of an **unscoped** package goes **stripped** (the phantom's
  header removed, `policy::strip`, `Action::Outside`), whatever the
  config says;
- a read of a **scoped** package is injected when the read fence
  admits it (`access.npm.packages` or `access.npm.publish`, both new;
  `packages` unset: every scope, *Open questions* 2), else stripped;
- a stripped read of a private package gets npm's own anonymous answer
  (no package), like an outside-fence read on GitHub
  ([Fenced GitHub reads](../../architecture/credentials/decisions.md#fenced-github-reads)).
  An upstream `401` there becomes the broker's `403` naming
  `access.npm.packages`, as the repo fence's does (step 3,
  `Service::stripped_401`, on the cache path too: step 6).

Two fields fence the packages, each taking `@scope/*`, `@scope/name` or
`name`, read per call with the rest of `access.<kind>` (broker.md,
"Nothing is cached"):

- `access.npm.packages`: what's read with the credential. Unset: every
  scope.
- `access.npm.publish`: what may be written (*Publish*). Its scoped
  names are read with the credential too, since every write command
  reads first; its unscoped names only open writes, their reads going
  stripped like every unscoped read (public, so they answer). Unset: no
  writes. An unscoped name in `packages` does nothing.

So "install all of `@company/*`, publish only `@company/cli`" is
`packages` unset (or `["@company/*"]`) and `publish = ["@company/cli"]`.

A native claim that can't inject (no credential at call time, or a
devsandbox-side read failing before it: *Native claims*) strips every
call, so public installs and `npm audit` work in every wired sandbox as
they do today, and a login applies at the next call (step 3). For
every other claim a missing credential still refuses at policy step 5.

## The package cache

Today a host an intercept claim takes is the claim's, and nothing on it
is cached (`instance::plan` drops it from `Intercept::caches`;
[package-cache](../../architecture/daemon/package-cache.md#wiring)).
With `npm` wired, that would turn the cache off for npm in every
sandbox with `caches = ["npm"]`, since every request carries the
phantom. This plan
lets a claim and the cache share a host (step 6):

- `instance::plan` keeps a cache host a claim takes in `caches`, and the
  claim still takes its policy;
- policy runs first. A call that leaves it stripped (`Action::Outside`)
  or uninjected goes to `Cache::request` instead of straight upstream.
  The cache keeps only what `keepable` already keeps: a credential-less
  `GET` of a tarball path;
- the cache's upstream answers don't bypass the broker's stripped-call
  `401` wording (step 3). Today `Cache::request` writes every answer
  itself (`pass` and the tarball path through `respond`). Step 6 gives
  it the caller's strip reason: a stripped call's upstream `401`, on
  either path, is handed back to the broker unwritten, and the broker
  answers the same `403` as `forward` does, from one function both
  call (`Service::stripped_401`, new). An uninjected call's `401` (the
  user's own key) and a no-credential call's are relayed as is, a broken one's reworded with its reason;
- an injected call is never cached (it carries `Authorization`);
- a phantom-only `Authorization` is dropped on any cache host before
  `keepable`: yarn classic, with `caches = ["yarn"]`, sends the
  `//registry.npmjs.org/` token to `registry.yarnpkg.com` for scoped
  packages (`src/registries/npm-registry.js` `getAuth`;
  `tarball-fetcher.js` passes the package name), so once wired its
  scoped tarball fetches would carry the phantom, which `keepable`
  refuses (`authorization` present), and stop being cached. The
  phantom is worthless upstream, so `Service::serve_packages` removes
  an `Authorization: Bearer` that is exactly the instance's native
  phantom (unclaimed `registry.yarnpkg.com` included) and the request
  goes on as it would without it, cached as today; any other
  `Authorization` passes as today;
- `registry.npmjs.org` stays a fallback host, cache or not. Today
  `instance::broker_spec` gives the shared port `fallback:
  i.caches.clone()` (the broker file's `proxy-fallback`), and devsbd's
  `proxy::serve` tunnels a fallback host's `CONNECT` directly when
  `broker::open` fails before `Accept` (no route, `REFUSED_BUSY`, no
  answer; a failure after `Accept` isn't covered, *Native claims*); a
  bound host outside `fallback` gets a `503`. Every
  sandbox the claim is wired in binds the host, so without a fallback
  every npm install would fail while the daemon is down, where today
  it goes direct. So a claim upstream may pin `fallback` (new,
  `claim::Upstream::fallback`, built-ins only, refused on an `auth`
  upstream), and `broker_spec` lists those beside the unclaimed cache
  hosts. in-container.md's rule ("a claim's host is never dialed past
  its broker") gains that exception. Why it's safe: past the broker
  the request carries the phantom, never the credential, and the
  registry takes a phantom as no token (public reads answer, private
  ones and `/-/whoami` `401`); a publish or a login sent direct is one
  a sandbox can send anyway with `env -u HTTPS_PROXY`, the non-goal
  the Goal names. What's lost on the direct path is the broker's
  answers (fence refusals, asks, the stripped-call `403`): npm sees
  the registry's own `401` there.

This keeps the
[Daemon-written package store](../../architecture/daemon/decisions.md#daemon-written-package-store)
rules as they are, its "No route to the daemon: the helper tunnels
direct" included: the store gets only the daemon's own fetch of a
credential-less `GET` `200` on an immutable tarball URL. A stripped
read of a private tarball answers no `200`, so nothing private lands
there. Public scoped packages inside the read fence (`@types/*` with
the default fence, say) are injected and so not cached. Narrowing
`access.npm.packages` to the private scopes gets the other scoped
packages cached.

npm's own cache (`npm_config_cache`, `/var/cache/devsandbox/npm` with
`caches = ["npm"]`, `config::known_cache`) does hold private packuments
and tarballs fetched with the credential. With `scope = "global"`, that
mount is shared with other sandboxes. `run` already warns of a global
cache in an instance with claims (`commands::run::mounts::global_cache_warning`),
but `has_claims` counts the native claim only when a credential
resolves at `run`, and the usual order is a login after `run`. So step
6 adds a clause of its own, outside `has_claims`: a global `npm` cache
in a sandbox the native claim is wired in, credential or not, gets
"a later `devsandbox login npm` puts private packages in this shared
cache" (*Open questions* 5).

## Publish

- **Fence**: a write's `{package}` must be in `access.npm.publish`
  (config is the boundary:
  [Config is the security boundary](../../architecture/decisions.md#config-is-the-security-boundary)),
  else it's refused naming that field. Unset means no writes;
  `access.npm.scopes` can still turn `publish` or `tags` off.
- **Asks**: `publish` and `tags` routes are presence routes on
  `{package}`, so every call is asked, keyed by its package. No rule or
  *always* answer opens a presence route (broker.md *Presence*).
- **One route, two meanings**: `PUT /{package}` is both publish and
  deprecate, told apart only by the body. The ask says "publish or
  deprecate `<package>`". No body is read, since the target is in the
  path (`presence::reads_body` is false for a `{…}` target). So
  `presence::MAX_BODY` (1 MiB) never applies to a publish, whose
  base64 `_attachments` often pass it. The body streams. Past
  `serve::MAX_REPLAY` (1 MiB) it can't be replayed on a renewal, which
  a pasted token never needs.
- **Refused outright** (`never`), the changes the 2026-07-31 changelog
  lists as sensitive (package access, maintainers, trusted publishing)
  and unpublish; done on the host:
  - `PUT`/`DELETE /{package}/-rev/{rev}` and
    `DELETE /{package}/-/{file}/-rev/{rev}`: unpublish and owner changes,
    body-dependent and destructive;
  - `POST /-/package/{package}/access`: visibility, 2FA policy;
  - `PUT`, `DELETE /-/team/{scope}/{team}/package`: `npm access grant`,
    `revoke`;
  - `POST /-/package/{package}/trust`,
    `DELETE /-/package/{package}/trust/{id}`: trusted publishing
    configuration (`npm trust`), which would let a CI outside the fence
    publish.
- **2FA**: a write token without bypass answers `401` with
  `WWW-Authenticate` naming `otp`. npm-registry-fetch (`check-response.js`)
  then throws `EOTP`. npm/cli `otplease` (`lib/utils/auth.js`), on a
  TTY, either opens the body's `authUrl` and polls its `doneUrl` for the
  OTP (web), or prompts for it (classic), and resends with `npm-otp`.
  Today `serve::Service::forward`, on an injected call's `401`, first
  tries a renewal (`Renewer::after_401`), then answers its own `403`
  through `Service::unauthorized` after the check route
  (`Target::check_401`). `unauthorized` never sees the upstream's
  answer, and npm never prompts. Step 4 adds a pinned `challenges`
  entry, checked in `forward` on the upstream response before
  `after_401`, with both of npm's tests (`check-response.js`): a `401`
  whose `WWW-Authenticate` names `otp` (split on commas, case-folded),
  or, with no `WWW-Authenticate`, a `401` whose body holds `one-time
  pass` (npm's "heuristic for malformed OTP responses"). For the second
  the broker reads at most the first 16 KiB of the body
  (`challenges::MAX_BODY`, new); a longer or non-matching one falls
  through to today's `403`. A match is relayed like any answer, status,
  headers and body (the read bytes, then the rest). No renewal, no
  check, nothing marked broken. Whether the registry still sends the
  header-less form is step 0's; the body test stays either way, since
  npm keeps it. `npm-otp` passes through like any header. `--otp
  <code>` works off a TTY. The resend is a new call, so it's asked
  again (*Open questions* 3).
- **Staged publishing** is the path the hint recommends:
  `npm stage publish` with a stage-only token, then the maintainer
  approves on npmjs.com with 2FA. The sandbox never holds a token that
  can publish directly.

## Minting and login

`never` (refused with the phantom, whatever scope or `other` says):

- `POST /-/npm/v1/tokens`, `GET /-/npm/v1/tokens`,
  `DELETE /-/npm/v1/tokens/token/{key}`: `npm token create|list|revoke`;
- `POST /-/npm/v1/user`: profile changes, password and 2FA included.

That doesn't cover an in-sandbox `npm login` sent without the phantom
(a `--userconfig` with none, say). Policy step 4 sends a phantom-less
call upstream uninjected, so a web login (`POST /-/v1/login`, then
polling) or a couch login (`PUT /-/user/org.couchdb.user:<name>`,
npm-profile's `couchEndpoint`; the 2025-12-09 changelog restored it
as a temporary measure, its removal planned, so it may still be live)
would bring a real two-hour session token into the sandbox. That's the
same hole [Auth hosts fail closed](../../architecture/credentials/decisions.md#auth-hosts-fail-closed)
closes for OAuth hosts. npm's login shares `registry.npmjs.org` with
installs, so it can't be an auth host. Step 5 adds **auth routes**: an
upstream's pinned routes refused phantom or not, in the claim's shape,
naming `devsandbox login npm`, while the home grants an `npm` credential to the instance (*Native claims*: *granted*), any version, or `credentials.toml` can't be read (fail closed).
With none granted to the instance there's nothing the login
could go around: the call is stripped and relayed like every
other (*can't inject*), and an `npm login` in a sandbox never logged in
on the host works as today, its OTP prompt included. `npm`'s are `POST /-/v1/login`,
`PUT /-/user/{user}` and
`POST /-/npm/v1/oidc/token/exchange/package/{package}` (it hands back a
publish token). The couch route is written with today's grammar:
`{user}` takes the whole segment `org.couchdb.user:<name>` (a variable
matches any non-empty segment, `route::segments_match`), and a
partial-segment variable isn't legal (`claim::path_var`). It refuses
every `PUT` of one segment under `/-/user/`, which is only the login.
A `%2F` in it is `Match::Refused`, a refusal too. This narrows Deny by
default's rejected "refusing phantom-less calls too" without undoing
it. A login route carries no
key of the user's to block. Once the host holds a credential, it does
stop a user logging in from inside a sandbox on purpose: they paste a
token into their own `.npmrc`, which passes as their own key. The web OTP poll (`doneUrl`) answers an OTP,
not a token, and isn't refused. Its path is step 0's to find.

## Route grammar

`route.rs` refuses `%2F` in any variable outside `{repo}`
(`route::encoded_slash`) and compares literal segments raw. npm sends a
scoped name as one segment, `@scope%2fname`, for packuments and writes
(`npm-package-arg` `escapedName`), and as two, `@scope/name`, in
tarball URLs. So `GET /{name}` can't serve `@scope%2fname` today.

Step 2 adds one reserved variable, `{package}`, matched before the
rest of the path:

- a segment starting with `@` holding `%2f` (any case) once: the
  scoped name, decoded once;
- a segment starting with `@` with no `%2f`: it and the next segment;
- any other segment: an unscoped name;
- each part strictly `[A-Za-z0-9._~-]`, not starting with `.` or `_`.
  A second encoding (`%25`), any other escape, a dot-segment or an
  empty part refuses the call (`Match::Refused`), as past `{repo}`;
- the segment `-` is no package (`Match::No`): it opens the registry's
  own namespace, so `GET /-/whoami` or `/-/ping` never matches
  `GET /{package}/{version}` or `GET /{package}`, and the `/-/…` routes
  are matched by their literal segments only.

The match carries `scope` and `name` for the fence and the ask key. Why
decoding is safe here when `encoded_slash` refuses it elsewhere: the
`/` lands inside the parsed name, and the registry decodes it to the
same name, so no path routes differently upstream. `{package}` stays
illegal on claims other than built-ins, and `%2F` stays refused in
every other variable.

## Git dependencies

What works today, unchanged by this plan:

- **ssh** (`git+ssh://`, `git@github.com:`): npm runs git, which uses
  the ssh-agent relay
  ([ssh-agent](../../architecture/helper/ssh-agent.md)), so private repos
  work with the user's keys. Under a git-host claim the relay offers only
  `ssh-keys` (`devsbd::agent_filter`), and the gh feature's wiring
  rewrites `git@github.com:` to `https://`
  ([git](../../architecture/credentials/git.md#settings)).
- **https, with the gh feature**: git's port and credential helper. A
  repo in the fence clones with `repo.read`. Outside it the clone goes
  stripped: public works, private answers `403`
  ([broker](../../architecture/credentials/broker.md#the-repo-fence)).
- **https, without it**: anonymous, plus whatever credential helper the
  user set up in the sandbox.
- **`github:` shorthand**: pacote may fetch a tarball from
  `codeload.github.com` before falling back to git. That host is no
  claim's and goes direct (unverified, step 0).

Deliberately left: no git credential in the `npm` claim. A git
dependency's credential is the git host's claim's business, and naming
`github.com` from the npm claim would put two claims on one host.

## Fleet and placement

An instance placed here by another member gets its intercepting claims
through its placer over `CRED`
([Placed instances](../../architecture/credentials/broker.md#placed-instances)):
the worker's `claims::wire` sends one `wire` request, the placer answers
each claim granted or none from its own home and the placement's
profile, and the worker wires every claim, granted or none. Calls under
a granted claim that need the credential or a fence go over `CRED` to
the placer, which injects; everything else, a stripped or unscoped read
included, the worker decides and sends through its own package cache
(package-cache.md *Fleet*). So the `npm` claim follows that path, with
one difference from feature and built-in claims:

- The placer accepts a worker's claim only when its own copy of the
  config selects it (`serve::fleet::wiring::matched` over
  `claims::found_at` and `instance::select`, the feature metadata). The
  native claim has no feature: `run` wires it from the image facts and
  the proxy settings, which only the worker sees. Proposed (not yet
  agreed): the placer takes the worker's word for those facts, and
  checks only what its config decides: `npm` is the built-in canonical
  form, `access.npm.enabled` isn't `false`, and the npm kind isn't
  wired by a feature in a way that differs. A worker lying about the
  facts gains nothing: the claim only decides whether npm's calls go
  through the broker, never which credential they get.

The credential still resolves against the placer's home, never the
worker's, and a `devsandbox login npm` on the placer reaches a running
placed sandbox through the `state` push, with no rebuild. Off unix, no
daemon, no claim.

## Performance

Per request the broker reads `state.toml`. For a call carrying the
phantom it also reads `credentials.toml`, the file store and the
instance's config (`Config::load`), and every request writes an
`access.log` line (broker.md *Per connection*, *`access.log`*), capped
at 10 MiB with one `.1` (`audit::MAX_BYTES`). For the native claim a
`GET` or `HEAD` sent upstream with no credential (no credential to
inject, or an unscoped or `other` read) writes none, and a broken
connection's only its first (with the reason): it's what any client without a
token sends, and thousands per `npm ci` would rotate every other
claim's history out. Injected calls, writes, refusals and asks keep
their line, so every credential use and every decision is still there
(broker.md *`access.log`*, amended to say so, step 3). An `npm ci`
of a large lockfile makes thousands of such calls, all with the
phantom, the stripped ones included (credential resolution, step 5,
comes before the route). The sandbox side keeps its connection: TLS is
terminated once per client connection, with keep-alive (HTTP/1.1 only,
which npm speaks). The upstream side doesn't: the broker's client makes
"one HTTPS request per connection" with `Connection: close`
(`broker::upstream` module header; `broker::serve`'s "one upstream
connection per request"), so every registry request that isn't a cache
hit pays a TCP and TLS handshake to `registry.npmjs.org`, where npm
alone would reuse its sockets. A sandbox with `caches = ["npm"]` pays
that today for every miss and packument; every other sandbox the claim
is wired in starts paying it with this plan, logged in or not.

The upstream side is also uncompressed. The broker's client writes
`Accept-Encoding: identity` itself and drops the client's
(`broker::upstream` module header and `RESERVED`,
`serve::upstream_headers`; broker.md *The call*), so the injected value
can be redacted in a plain body (`broker::redact::Redactor`; broker.md
*The call*: "a `gzip` or `deflate` answer sent anyway is decoded as it
streams and re-framed chunked"). npm asks for
`gzip,deflate` (minipass-fetch). Packuments are big and compress well:
a run through a live broker (2026-12-08) with npm's abbreviated-metadata
`Accept` (`application/vnd.npm.install-v1+json`) measured 8826316 bytes for `typescript` against 1713541 gzipped direct,
2999710 against 1194274 for `react`, 2343030 against 1113363 for
`@types/node`. Tarballs aren't affected: a `.tgz` is gzip already and
comes as `application/octet-stream` with no `Content-Encoding`.

One case needs no decision: a call nothing is injected into (stripped,
or uninjected with the user's own key) has nothing to redact
(`serve::Service::forward` builds `secrets` only from an injection),
and the `npm` claim rewrites no answer (no repo fence, no `orgs`
lists, no `rewrite`). So on such calls to a claim like that the broker
forwards npm's `Accept-Encoding` narrowed to `gzip` and `deflate` (the
registry answers `br` to an offer of it) and relays the encoded answer
and its `Content-Encoding` untouched, which needs a raw mode in
`broker::upstream::response` (step 7a, shipped with the claim). That
covers both paths such a call takes: `serve::Service::forward`, and,
in a sandbox with `caches = ["npm"]`, `packages::Cache::request`'s
`pass` (a non-`keepable` request: packuments, the audit `POST`), which
builds its headers with `serve::upstream_headers` and so asks
`identity` today too. Before a login that's every npm request, and
after it every unscoped read: most of an install. The cache's
`keepable` tarball fetches keep asking `identity` (`fillable` stores
the registry's exact bytes), as does `packages::pass_through` for a
cache host no claim takes (unchanged: not this plan's cost).

Step 7 must meet a bar, by the rule in *When `run` wires it*: a cold
and a warm `npm ci` (about 1000 packages) with the claim wired and no
login take no more than 10% longer than with no claim (and, with
`caches = ["npm"]`, than cache only). The bar can only be run on the
built path: before step 3 there is no strip-and-relay, and a phantom
call with no credential is refused at policy step 5 ("no `npm`
credential … on this host"), so a wired-no-login `npm ci` fails today.
So:

- **step 0 measures what exists**, to size the work early: a cold and
  a warm `npm ci` direct, with `caches = ["npm"]` (today's broker path
  on `registry.npmjs.org`: TLS, `state.toml`, an `access.log` line, a
  fresh upstream connection, `identity`), and through an injected test
  claim on a fake registry (the per-call credential and config reads),
  each split into broker time, upstream handshake time, bytes from
  upstream (packuments and tarballs apart) and the per-call file
  reads; and whether any registry tarball comes with a
  `Content-Encoding`;
- **step 7 runs the bar as its gate**, on the built path (steps 3, 6,
  7a in, the `access.log` exception in), as a scripted benchmark
  against the real registry beside the docker tests. If it misses,
  the step 8 work below that fixes the part that misses lands before
  step 7 ships.

The step 8 work:

- if transfer on injected calls still dominates, the upstream client
  asks for `Accept-Encoding: gzip, deflate` and decodes as it streams, the path
  `broker::upstream::response::body` already takes for an encoded
  answer (`MultiGzDecoder`, `ZlibDecoder`), so redaction still runs on
  the plain body, and the sandbox gets it identity, chunked, over the
  bridge. Costs: inflating on the host, and the bridge carries the
  plain bytes. Not for the cache's `keepable` tarball fetches, which
  stay identity so the store keeps the registry's exact bytes
  (`fillable` refuses a decoded body). Relaying the compressed body
  as is was weighed and dropped: redaction would have to inflate it
  anyway, and passing it unredacted breaks *Shape*'s rule. Because
  the identity request is the broker's design for every claim, it's
  *Open questions* 9;
- if the handshakes miss the bar, `broker::upstream` keeps idle connections
  per dialed address and authority for reuse (keep-alive upstream, a
  small idle cap and timeout, every new dial still through
  `addr::allowed`); this changes that module's one-request design, so
  it's *Open questions* 8;
- if the claim's per-call reads miss the bar, the `Sources` are memoized
  per connection, keyed by each file's mtime and size. That keeps "an
  edit applies to the next call", and makes a sandbox that never logged
  in pay one `credentials.toml` read per connection, not per request.

## Alternative registries

None is trivial enough for the first rollout. Each needs a mechanism
the official registry doesn't:

| registry | verdict | reason |
|---|---|---|
| GitHub Packages (`npm.pkg.github.com`) | later, step 10, its own native claim | its own host, so an intercept claim and a `.npmrc` line like `npm`'s, plus the user's `@owner:registry=`. But it takes only a classic PAT (`read:packages` to install; [GitHub docs](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-npm-registry)), which the gh feature refuses (`ghp_`); accepting one is a [Broad tokens](../../architecture/credentials/decisions.md#broad-tokens) call |
| GitLab (`gitlab.com/api/v4/…/packages/npm/`) | later | path-scoped on `gitlab.com`: intercepting the host catches git and the whole API, so it needs a path-scoped claim (`base-url` through a scope's `registry=`), or a GitLab claim owning the host |
| JFrog Artifactory, Sonatype Nexus | later, with custom URLs | a host per customer: a claim's upstreams are pinned, so it needs upstreams from config, which changes what a claim version means |
| Verdaccio | later, with custom URLs | often plain HTTP on a LAN, which is never intercepted; `base-url` mode could serve it |
| Azure Artifacts | later | Basic auth from `username` and a base64 `_password`, which npm decodes before sending (`npm-registry-fetch` `lib/auth.js`), so a `basic` slot would see the plain phantom. But the phantom file would have to hold the phantom base64-encoded, and a template fills `{phantom}` verbatim with no base64 filter |
| AWS CodeArtifact | out of scope | its token is minted for 12 h from AWS credentials: a new `Mint` and an AWS credential on the home |
| custom URLs (`registry=`) | later, one step for all host-per-customer registries | config-supplied upstreams, the same as Artifactory |

## Ideas weighed

| idea | verdict |
|---|---|
| a `npm` devcontainer feature with a feature claim | no: the user asked for no feature; npm is in most images already, a feature would only wire |
| wire `npm` only once a credential resolves | no (the earlier draft): a login after the sandbox exists would need a rebuild, which the user ruled out |
| wire `npm` in every sandbox, JS tooling or not | not the lean (*Open questions* 1): proxy env, CA and a probe in images that can't run npm |
| wire only when the config names `[sandbox.x.access.npm]` | no: one more step per sandbox before private installs work; `enabled` covers the explicit cases |
| keep `registry.npmjs.org` out of `fallback` once claimed (the earlier draft) | no: every wired sandbox's npm would break with the daemon down, and the direct path carries only a phantom |
| change the helper's fallback once a credential resolves | no: the broker file is written at `start` (`devsbd::prepare`), so it couldn't follow a login without a restart, and the phantom makes it unneeded |
| a no-credential sandbox without the proxy env, added by `start` after a login | no: container env is fixed at create, and VS Code terminals and `docker exec` must see it |
| a new verb (`devsandbox npm login`) or new `login` flags | no: `devsandbox login npm` works through `builtin::by_kind` once `npm` is a built-in; `npm@<profile>` scopes it |
| broker `npm login` (web login through the broker, keep the session token at home) | no: two-hour tokens nothing can renew; a pasted granular token lasts up to 90 days for writes |
| auth only for scoped packages via `@scope:registry=` to a base-URL listener | no: rewrites the user's scopes into config and loses `replace-registry-host` behavior on lockfile URLs; the strip rule gets the same split on one host |
| `NPM_TOKEN` as an env phantom | no (the earlier draft): written after the config's own `-e`s, it replaces a real `NPM_TOKEN` other registries' `.npmrc` lines use |
| where the phantom lives (the premise five findings sat on): (a) a devsandbox-owned file npm reads through `npm_config_globalconfig`, the image's global npmrc copied in (the earlier draft) | no: every npm then reads that file, so the copied `prefix` reaches an nvm node's npm too (`npm i -g` lands in the default node's prefix), the copy needs an `npm config get` probe as the right user (distro builtin npmrcs, `NPM_CONFIG_PREFIX`), and an image token in the copy is overridden by the appended line (`ini`: last key wins). Each needed its own patch |
| (b) one line in the user's `~/.npmrc`, written by devsbd in a `line` mode that keeps every other line | **yes**: a file every npm, pnpm and bun reads by default; no npm config replaced, no global npmrc read or copied, no npm run in the probe; the user's own key in the file stops the write. Costs: a line-level write mode in devsbd, and a registry token in the image's global npmrc (lower than the user config) outranked: an env skip for `NPM_TOKEN`/`NODE_AUTH_TOKEN`, else a limit |
| (c) env only, `npm_config_//registry.npmjs.org/:_authToken` | no: `loadEnv` keeps the nerf-darted key as is (`if (!key.startsWith('//'))` skips the normalizing), and docker's `-e` takes the name, but dash drops it (`env 'npm_config_//registry.npmjs.org/:_authToken=x' dash -c env` prints no such line; bash keeps it), so npm run from an `sh -c` lifecycle script loses it; the env layer also outranks the user's and project's `.npmrc`, so their own token wouldn't pass; `claim::add_env` refuses the name |
| (d) a line in the file `npm config get globalconfig` names | no: still needs the npm probe for the path, the file is root-owned, and an nvm node's npm reads another file, so it misses the line |
| the phantom in npm's builtin config (`<npm>/npmrc`) | no: an absolute path in npm's install dir, not under the home, and replaced by every npm upgrade |
| `NPM_CONFIG_USERCONFIG` at a devsandbox-owned file | no: replaces the user's own `~/.npmrc` |
| `audit=false` beside the phantom line | no: hides advisories the user expects; the `audit` scope costs nothing |
| read the publish body to tell publish from deprecate | no: a body over `presence::MAX_BODY` would be `413`; one scope covers both |
| raise `presence::MAX_BODY` | not needed: the target is in the path |
| fence reads by config only (no default) | not the lean (*Open questions* 2): login alone would install nothing private |
| `never` for unpublish and owner changes | yes, first rollout; reopened if a user needs them from a sandbox |
| cache injected public tarballs | no: the store takes credential-less fetches only (daemon decision) |
| one `access.npm.packages` fencing reads and writes | no: "install all of `@co/*`, publish only `@co/cli`" couldn't be said; `publish` is its own field |
| let the cache write a stripped call's `401` | no, for fence and route strips: npm would print the registry's bare `401` instead of what to change; yes when there's no credential to inject, where the bare answer is today's and holds npm's OTP challenge (broken states reword it, their auth routes being refused anyway) |
| ask the daemon whether its upstream client works, instead of checking in `run` | not first: the daemon only logs "brokered calls answer 502" (`Service::from_host`), with no status field to read; `run` builds the same client and runs the same address check, and a daemon whose env differs is a named limit |
| feed the runtime-injected proxy (docker's `proxies`, podman's env) to devsbd's upstreams instead of skipping | no: still changes `registry.npmjs.org`'s egress (the broker dials from the host), and it's a second source of proxy config to keep in step |
| patch each always-wired cost as a review finds it | no: one rule (never worse than today for a sandbox not using the credential), enforced at `run` and per call (*When `run` wires it*) |
| all four `CA_VARS` in a sandbox wired only for npm (the earlier draft) | no: `REQUESTS_CA_BUNDLE` and `AWS_CA_BUNDLE` would change Python's and the AWS SDKs' trust for every host (`AWS_CA_BUNDLE` beats a profile's `ca_bundle` in botocore's `configprovider.py`; `requests` reads `REQUESTS_CA_BUNDLE` before `CURL_CA_BUNDLE`), to serve a Python or AWS call to `registry.npmjs.org`, which is rare; Node's two variables cover the clients the claim is for, and the rest is a named limit |
| skip on every CA-ish variable (`*_CA_BUNDLE`, `SSL_CERT_*`, tool config) | no: a native-only wiring leaves them as set, so they change nothing it does; only the two variables it sets are a skip |
| probe a login shell (`sh -lc env`) in the facts container for `profile.d` exports | no: it runs the image's init scripts (nvm, conda, corporate hooks) as root in the probe, slow and side-effecting, and root's login env isn't the remote user's; a named limit |
| skip wiring only for a container proxy that isn't `http://` | no: an `http://` one would still change npm's egress (the broker dials from the host, not through it); any container proxy skips, `enabled = true` wires past it |
| keep the `503` on a broker-side config or home error for the native claim | no: with the phantom on every npm request it breaks every public install over a typo in `devsandbox.toml` |
| check the container's `~/.npmrc` for `cafile` at every `start` and unbind the host (the earlier draft) | no: a root exec per `start`, a reordered `start`, state kept on the instance, and still blind to `postCreateCommand` and `autostart = "runtime"` restarts (no `devsandbox start` there); a named limit with `enabled = false` instead |
| create a missing `~/.npmrc` at create's daemon start always (an earlier draft) | no: in a sandbox not using the credential a `stow` dotfiles step would find a plain file and refuse |
| write the line only after the lifecycle commands (an earlier draft) | no: `npm ci` in `postCreateCommand` would miss private packages even with the user logged in, and fail the run |
| an env phantom for the lifecycle commands only | no: `npm_config_//registry.npmjs.org/:_authToken` isn't an identifier, and dash drops it, so npm under `sh -c` loses it |
| write the line only into an existing `~/.npmrc` | no: most sandboxes have none, so a later `devsandbox login npm` wouldn't reach them |
| take over a `~/.npmrc` another user owns (write as root, keep the owner) | no: a root write into an image-managed file for every JS sandbox; left alone with `run`'s note |
| re-create the container unwired when the helper fails at create (the earlier draft) | no: `devsbd::prepare` fails only when the install fails, not when the broker file or daemon doesn't start; the same limit every claim and `caches` sandbox has today |
| refuse the audit `POST` and other writes when the claim can't inject (the earlier draft) | no: `npm audit` and the install summary would break in every sandbox never logged in; with nothing to inject, stripping every call is today's behavior |

## Rollout

`src/credentials/builtin/npm.json` lands in step 2 as a plain built-in
(`builtin::SOURCES`), grown by steps 3-6: with no wiring nothing selects
it (no feature names `npm`), but `devsandbox login npm` works and the
broker tests can drive it. Step 7 adds its native wiring, which turns
it on.

Native claims (step 1) and auth routes (step 5) ship first, with
[mcp-servers](mcp-servers.md) (its rollout steps 1 and 3). When npm
resumes, those steps keep only what is npm's own and build on what
landed there.

0. **Spike** (nothing ships; results replace the "unverified" notes here):
   a fake registry behind the broker and a real `npm` 11/12 run in a
   sandbox. The web OTP flow's `authUrl`/`doneUrl` paths, and whether
   the poll carries auth. `GET /-/whoami`'s answer. What an anonymous
   read of a private package answers (`404`?). Whether npm tokens still
   start `npm_`. Whether `PUT /-/user/org.couchdb.user:<name>` still
   answers a login (refusing it is harmless either way). pnpm, bun,
   yarn classic and berry against the phantom line in `~/.npmrc`,
   `YARN_NPM_AUTH_TOKEN`, `HTTPS_PROXY` and `NODE_EXTRA_CA_CERTS`;
   whether `registry.yarnpkg.com` serves a private package to an npm
   token. Whether the registry sends OTP `401`s without
   `WWW-Authenticate`. Which common images (node, devcontainers'
   javascript-node and typescript-node, distro npm on alpine and Debian)
   ship a global or user npmrc with `cafile`, `ca` or a registry token
   (*Open questions* 7). Whether npm, pnpm, yarn and
   bun through the helper trust the member CA by `NODE_EXTRA_CA_CERTS`
   or the system bundle: any that doesn't would fail every install once
   wired, so step 7 doesn't ship until it's covered or its images are
   a skip condition. How many devcontainer images in common use have
   `node`, `npm`, `pnpm`, `yarn` or `bun` on the image `PATH` versus
   installed only at `postCreateCommand` (the reach of the detection,
   *Open questions* 1), and how many set `NODE_EXTRA_CA_CERTS`,
   `DENO_CERT`, `NPM_TOKEN` or a container proxy themselves (detection
   skips those). Whether a browser in a wired sandbox (the devsbd
   browser wrapper, Playwright) fetches `registry.npmjs.org` itself in
   common workflows (a limit: its own trust store, and the browser
   guard). pacote's `codeload.github.com` attempt for `github:`
   specs. The *Performance* measurements step 0 can take today (direct,
   `caches = ["npm"]`, an injected test claim), to size step 8; the bar
   itself is step 7's gate.
1. **Native claims**, the mechanism, tested with a test-only native
   kind (`npm` itself arrives in step 7). `credentials::builtin` gains
   `NATIVE`, one entry per native kind: its wiring JSON beside the
   claim, and its own skip conditions (`skip: fn(&native::Input) ->
   Option<String>`). `native::skip` runs the shared conditions (platform,
   helper, placement, unknown facts, any proxy setting, the two CA
   variables, the egress check, an unreadable `credentials.toml`, the
   member CA, a shared mount over a wiring file), then the kind's.
   `run` records the result on the instance as `InstanceClaim::native`
   (new, `serde(default)` false), which is what the broker reads: the
   can't-inject strip and the auth routes' *granted* rule key on it,
   never on the kind's name. Step 1 ships the shared conditions and the
   test kind's; `npm`'s own (JS tooling on the `PATH`, its
   `npm_config_*` and `.npmrc` keys, the registry auth keys,
   `NPM_TOKEN`/`NODE_AUTH_TOKEN`) land in step 7 with it, and so do the
   tests below that name npm, which step 1 runs against the test kind
   where a shared condition is meant. Each wiring is parsed by `claim::wire_builtin`; a native wiring's
   `phantom.files` entry may set `mode = "line"` with the auth keys it
   yields to (*Wiring*), carried in the broker file
   (`brokerfile::PhantomFile`, a `mode`, `keys` and `create`), and
   devsbd's `write_phantom` writer gains the line mode beside
   `write_file` (`scripts/build-devsbd.sh` rerun after it), its verb
   `devsbd phantom-write [--line --keys <k,…> [--create]] <path>
   <phantom> < content` exiting `SKIPPED_EXIT` with the reason on
   stderr when it leaves the file alone. Host side: `instance::broker_spec`
   sets `create` per line entry (whether the native credential resolved
   at `run`; always after); `commands::run` re-syncs the broker file
   after the lifecycle commands (`devsbd::sync_broker`) and makes the
   `phantom-write --line --create` exec as the owner for each line
   file (`devsbd::write_line`, new), noting a skip;
   `commands::start::start_logged` makes the same exec after
   `ensure_recorded` in both branches. `state::ImageFacts`
   gains `bundle` (what `trust::PROBE_SCRIPT` finds), `js` (`node`,
   `npm`, `pnpm`, `yarn` or `bun` on the image's `PATH`),
   `bundle_rebuild_drops` (the rebuild check, *When `run` wires it*)
   and `version` (`FACTS_VERSION`, new), shell checks appended to the script
   `image_passwd`'s throwaway container runs as root
   (`runtime::dockerlike::passwd_argv`) and parsed apart from the
   passwd lines, so a broken check never touches the identity facts;
   cached per image id as today, all or nothing (`facts::decide`).
   `claims::probe_bundle` reads the fact instead of
   starting its own container. Entries saved before this step read
   `version` 0 (`serde(default)`), and `facts::decide` treats a
   `version` below `FACTS_VERSION` as a miss, so no upgraded host takes
   a missing `js` or `bundle` for "none" (a Fedora image would
   otherwise get the Debian bundle path). `commands::run` (`mod.rs`),
   once the mounts are final (after `feature_container_opts`' mounts
   join `mounts` and the `own_volumes`/`own_dirs` binding) and before
   `has_claims`, builds `claims::mount_targets(&workspace,
   &extra_mounts, &mounts, &own_volumes, &own_dirs)` once (passed to
   `native::skip` and later to `claims::wire`), loads the home
   and resolves each native kind's credential (`home::load`,
   `home::resolve`, errors kept for the warning), then adds
   `(devsandbox, claim)` to `feature.claims` (the `Found` passed to
   `claims::wire`) when `native::skip` (new, beside `claims::wire`)
   answers nothing, or `access.npm.enabled` is `true` and the answer
   isn't the first condition, and not when it's `false`, unless a
   feature already wires it (then only its wiring joins).
   `native::skip` takes the layers (`facts.env`,
   `container_env.sandbox`, `run_env`, the chain `original_proxy_env`
   reads), `remoteEnv`, the runtime's injected proxy (`backend()`'s
   name: docker's client config `proxies`, podman's process env), the
   facts, the workspace and `folders` dirs (their `.npmrc` read on the
   host) and the
   mount targets, the egress check (`Upstream::from_host` and one
   lookup of each native upstream against `addr::allowed`, whatever the
   proxy), and answers the first condition of
   *When `run` wires it* that holds; `run` notes it once with
   `access.npm.enabled`, or warns under `enabled = true`. `has_claims`
   then counts the native claim only when that early resolve found a
   credential (`commands::run::mounts::global_cache_warning`,
   `binds::warnings`). `instance::intercept_env` sets
   `NODE_EXTRA_CA_CERTS` and `DENO_CERT` only when the native claim is
   the intercept's only reason (no feature claim, no `caches`), all of
   `CA_VARS` otherwise. In
   `claims::check_credentials_at`, a native claim with no credential
   warns nothing (`claims::no_credential` is for feature claims), and
   every other `?` exit there warns and goes on for a native claim:
   `TokenKind::parse` of `access.<kind>.as`, `home::load`,
   `home::resolve`, the `home::update` that records the version
   (`record_builtin`), and `tokens::pick`. Feature claims keep
   failing the run on them.
   `config::Access::enabled`, kept in `config::sandbox_hash`: while
   `builtin::NATIVE` holds no user-facing kind (only the test kind,
   `cfg(test)`), any `enabled` is refused with `access.<kind>.enabled:
   not supported yet! …` (`NOT_SUPPORTED_YET`); from step 7, refused
   on a non-native kind naming the native ones. The user-facing docs
   for it land in step 7. A native wiring's name in `Selected::wirings`
   is a reserved label no feature reference can take (`NATIVE_WIRING`,
   `devsandbox`: a feature reference is an OCI ref or a local path, so
   it always holds a `/`: `features::FeatureSource`,
   `FeatureRef::parse`), and `instance::wiring_label` words any wiring
   ("feature `<ref>`" or "devsandbox's `<kind>` wiring") for
   `claims::features_label`, `instance::render_files`' skipped-file
   warning and not-written note, and `Selected::join`'s duplicate env
   and file errors.
   Tests: `builtin::tests::every_builtin_parses` covers native wirings;
   in `commands::run::claims` tests, the test kind is wired with a
   credential and without one (no warning), wired on an image with JS
   tooling and not on one without or with unknown facts, forced by
   `enabled = true` and dropped by `enabled = false`, joins a feature's
   wiring, is sent to the placer on a placed instance and accepted
   there by the rule in *Fleet and placement*, and is wired with a warning
   (the run succeeding) when two credentials are granted to the profile,
   or `credentials.toml` can't be written (a read-only file: the
   `record_builtin` update fails), or `tokens::pick` fails on the stored
   entry, or the kind's `access.<kind>.as` doesn't parse
   (`TokenKind::parse`, warning with or without a credential), is not
   wired with a warning when
   `credentials.toml` doesn't parse,
   a feature claim in the same states still failing
   the run; `native::skip` answers for each
   condition: `containerEnv` `HTTPS_PROXY=socks5://…`, an `http://`
   `ALL_PROXY` in the image `ENV`, `HTTP_PROXY` alone in `containerEnv`,
   `NODE_USE_ENV_PROXY=0` in the image `ENV`, a docker client config
   with only `httpProxy` and `noProxy` (and a layer `NO_PROXY` alone,
   which doesn't skip), a member CA whose key file can't be read, a native host new to the
   member CA's set (`native::skip` grows it, `MemberCert::grew` is still
   true, and a running instance gets the reissued cert), a docker client config whose
   `proxies.default.httpsProxy` is set (with `DOCKER_CONFIG` pointing at
   a test dir), podman with `HTTPS_PROXY` in devsandbox's env, `remoteEnv`
   `no_proxy`, `containerEnv` `NODE_EXTRA_CA_CERTS`,
   `NPM_CONFIG_USERCONFIG` (upper case) in `remoteEnv`,
   `npm_config_cafile`, `NPM_TOKEN` in `containerEnv`, `NODE_AUTH_TOKEN`
   in `remoteEnv`, `ALL_PROXY` and `all_proxy` in `remoteEnv`,
   `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE` or `SSL_CERT_FILE` in
   `containerEnv` (none skips, and the container keeps its value), a
   project `.npmrc` with
   `//registry.npmjs.org/:_auth=…`, one with `username` and `_password`,
   one with `//registry.npmjs.org/@co/:_authToken`, a `folders` entry's
   with `:certfile` and `:keyfile`, `NPM_CONFIG_//registry.npmjs.org/:_auth`
   in the image `ENV`, a bare top-level `_auth` (doesn't skip), a stub
   `getaddrinfo` answering `EAI_NONAME` (skips) and `EAI_AGAIN`
   (doesn't), a
   workspace `.npmrc` and a `folders` entry's `.npmrc` with `cafile=`
   (and a `folders` entry with none, which doesn't skip), a bind over the
   remote user's home, a resolver answering `198.18.0.1` (a stub
   lookup, with and without `https_proxy=http://127.0.0.1:7890` in
   `run`'s env), `HTTPS_PROXY=socks5://…` in `run`'s own env, and a
   failed lookup that doesn't skip; a
   `containerEnv` `NPM_TOKEN` reaches the container unchanged; a sandbox
   whose only claim is the native one gets the claims clause of the
   global-cache and shared-bind warnings with a credential and not
   without; in `credentials::instance` tests, `intercept_env` sets
   `NODE_EXTRA_CA_CERTS` and `DENO_CERT` and not `REQUESTS_CA_BUNDLE`
   when the native claim is the only reason, all four with `caches` or
   a feature claim beside it, a native wiring's phantom file under a shared
   mount warns "devsandbox's `<kind>` wiring: …", and a feature also
   writing its file is refused naming both; in devsbd's `broker` tests,
   the line mode creates a missing file `0600` with only its line,
   appends to an existing one keeping every byte and the mode, replaces
   its own earlier line in place, drops its own line and adds nothing
   when `//registry.npmjs.org/:_authToken=real` (or `:_auth`,
   `:username`, `:_password`, `:certfile`, `:keyfile`, at
   `//registry.npmjs.org/`, `//registry.npmjs.org` or a deeper dart) is
   there, keeps CRLF line ends, and
   leaves a symlink, a root-owned file and an unreadable one alone,
   and yields to `//${REG_HOST}/:_authToken=…`
   (any auth key holding `${`), exiting `SKIPPED_EXIT` with the reason;
   `claims::warn_foreign_files` ignores `line` files (an image
   `~/.npmrc` holding a token: no warning); in `commands::run` tests,
   with a credential resolved at `run`, a missing `~/.npmrc` is
   created at create's daemon start and `postCreateCommand: npm ci` of
   a private package succeeds through the broker; with none, the
   create-time daemon start creates no file, a `postCreateCommand`
   running `stow` into the missing `~/.npmrc` succeeds, `run` writes no
   line into the link and notes it from the writer's skip, and
   without a dotfiles step the line is there when `run` returns; an
   existing plain `~/.npmrc` gets the line at create in both states; a
   root-owned one is left alone and noted; a stop and `devsandbox
   start` writes it at daemon start;
   `devsandbox start` on a running sandbox whose line was dropped
   writes it back through its `phantom-write` exec; in
   `commands::run::facts` tests, the new facts are read, an image with
   a root appended to its bundle by hand records `bundle_rebuild_drops`
   and isn't wired (a stock image doesn't), a second run starts no probe container, a failing
   `js` check leaves `passwd` read and caches nothing, and an entry with
   no `version` is read again (beside
   `cache_hit_reads_nothing`, which stays for a current entry); in
   `config::tests`, `access_parses_merges_and_is_excluded_from_config_hash`
   extended (`enabled` changes the hash, `scopes` doesn't), and
   `enabled` refused with `NOT_SUPPORTED_YET` on any user-written kind
   (`access.npm` and `access.sentry` alike) while only the test kind is
   native.
   Docs: the `claims.rs` module header (native claims are "wired
   anyway" too; no warning, no failed run); [runtimes](../../architecture/runtimes.md)
   *Image facts* (the new facts and `version`; "content-addressed, so
   never stale" holds for the facts an entry has, an older entry read
   again), the `credentials::builtin` module header ("one per provider,
   for model access", "holds no wiring"),
   [images and features](../../architecture/instances/images-and-features.md#credential-claims)
   (*Credential claims*: the native wiring and its selection; the bundle
   probe now a cached fact). Decisions: a new credentials decision
   *Native claims* (definition; wired whatever the home holds, so a
   later login needs no rebuild or `start`; the rule and why, the
   conditions only as the classes they fall in (the sandbox's own
   proxy, CA, npm config or token; egress `run` can check), the limits
   themselves in status.md (step 7); no warning without a credential, no failed run on
   a `resolve`, home write or `tokens::pick` error; can't inject strips everything, relaying with no credential and rewording when broken;
   the pinned `fallback` upstream and why a phantom past the broker is
   safe; the phantom line in the user config, and why not an npm
   config override or env); *Phantom files on per-instance mounts*
   amended: its Why's "devsbd still leaves a file it didn't write
   alone" holds for whole-file phantom files, and a `line`-mode file is
   the exception, edited in place keeping every other line, never
   written when the file already holds the user's own key; and *Built-in provider
   claims* amended where it doesn't hold for `npm`: its scope ("The
   claims for model access") gains "and the native claims"; "an
   instance pinned to a version that is neither … is refused, naming
   `devsandbox rebuild <instance>`" gains "but a native claim's can't
   inject: its calls are stripped and relayed, its auth routes refused
   (*Native claims*)"; "OAuth
   only" and "every route its scope table doesn't name denied" become
   the model claims'; "Agent features wire it" and "with no wiring"
   gain "or, for a native claim, devsandbox's own wiring". The claim
   contract table in
   [claims](../../architecture/credentials/claims.md#fields)
   gains the `phantom.files` `mode` row; [helper](../../architecture/helper/in-container.md)
   docs name the line mode beside the phantom file writer.
2. **`{package}`, and `npm.json`** with its upstream, inject, login,
   check and `install` scope. `broker::route` (`matches`, `var_value`,
   `encoded_slash` sparing `{package}`), `claim::Route::vars`, and
   `claim::parse_claim` refusing `{package}` outside built-ins. Tests
   in `broker::route::tests`: all three forms, `%2F` and `%2f`, `%252f`,
   a dot or empty part, `%2F` in other variables still refused,
   `/@scope/name/-/name-1.0.0.tgz` against `GET /{package}/-/{file}`,
   and `/-/whoami`, `/-/ping` and `/-/package/@s%2fn/dist-tags`
   matching no `{package}` route but their own.
   Docs: broker.md *Route matching*, the claim contract table in
   [claims](../../architecture/credentials/claims.md#fields).
3. **Package fence, `other: strip`, no-credential strip.**
   `claim::Other::Strip`; a pinned package-fence marker on `{package}`
   routes; `config::Access::packages` and `config::Access::publish`
   (`deny_unknown_fields`, arrays concatenating under `extends` as the
   others do); `broker::policy` placing `{package}` (unscoped reads
   stripped; scoped reads by `packages` or `publish`; writes by
   `publish`, else refused naming `access.npm.publish`);
   a claim `InstanceClaim::native` marks (tests here set it on the
   `npm` claim in their hand-built state) that can't inject (*Native
   claims*: no credential, or
   broken: a `home::load` or `home::resolve` error, an unrecorded
   version, a `Config::load` or `resolve_sandbox` failure in
   `serve::Files::access` or any other `sources.access` error, today
   `policy::read_sources`' `503`, and the per-request `State::load_at`
   in `Service::request` failing, today a `503` before `policy::decide`
   runs: `Service::open_intercept` keeps, for the connection, the
   admitted claim's kind, its `InstanceClaim::native` flag and the
   instance's phantom, and the branch strips on those alone, the slot
   coming from the shipped built-in; a claim not marked native keeps
   today's `503`) strips every call, read or write, after
   the auth-route check (step 5) and before any scope, fence, presence
   or `never` decision. With no credential the answer is relayed as is;
   broken, an upstream `401` goes through `Service::stripped_401` with
   the reason (`devsandbox rebuild <instance>`, the config or file
   error, `access.npm.credential`), and the connection's first such
   call writes an `access.log` line with it.
   `policy::Context`
   carries why a call was stripped (repo fence, package fence,
   unscoped, `other: strip`), and the stripped-call `401`
   branch in `serve::Service::forward` (today always "outside the
   instance's repo fence" with `policy::repos_todo`) words its `403` by
   it, through `Service::stripped_401` (step 6 calls it from the cache
   path too): a package outside the read fence names
   `access.npm.packages`, an unscoped read says it
   went without a credential as a public package, and an `other` read
   (`npm profile get`'s `GET /-/npm/v1/user`, say) says the route is
   none the `npm` claim names, so it went without a credential. Tests
   in `broker::policy` tests for each row of *Installs* and *Publish*
   (`packages = ["@co/*"]`, `publish = ["@co/cli"]`: `@co/lib` read
   injected and its publish refused naming `access.npm.publish`,
   `@co/cli` published after its ask), and in `broker::serve` tests, a
   stripped call answered `401` for each reason gets its `403`; with no
   credential, a packument read, the audit `POST` and a publish each
   reach upstream with no `Authorization` and their answers come back
   as sent (a fake registry answering the audit `200`, the publish
   `401`, and a legacy `PUT /-/user/org.couchdb.user:alice` a `401`
   whose body holds `one-time pass`, which reaches npm unchanged); with
   a `devsandbox.toml` that doesn't parse, the sandbox renamed in it, an
   unreadable `credentials.toml`, the config root missing, an
   unrecorded version and `state.toml` unreadable mid-connection, the
   same calls reach upstream with no `Authorization`, the audit's `200`
   comes back as sent and the publish's `401` as a `403` naming the
   reason (`devsandbox rebuild <instance>` for the unrecorded version),
   while a github claim's call in the same states still gets today's
   `503`; with `state.toml` made unreadable after the connection opened,
   an `npm` connection admitted as native keeps stripping (on the flag
   `open_intercept` kept), and the same `npm` claim recorded without
   `native` gets the `503`. `broker::audit`: no line for a native claim's credential-less
   `GET`/`HEAD` with no credential; test: a no-credential packument
   read, an unscoped tarball read and a cache-less `npm ci` capture
   leave no line; a broken connection's reads leave one line, its
   first, with the reason; a stripped publish, an injected read and a
   refusal one each.
   Docs: broker.md (*Policy* steps 5 and 8, *The repo fence*'s `401`
   paragraph, a new *The package fence*),
   [skills/config-toml-spec](../../../skills/config-toml-spec/SKILL.md)
   (`access.packages`, `access.publish`). The claim contract table in
   claims.md gets `other: strip` (its `other` row names
   only `ask` and `deny`) and the package-fence marker. Decision:
   *Native claims* gets the strip rules and the two fields, and *Deny
   by default* gets `strip`; broker.md *`access.log`* names
   the credential-less read exception.
4. **Challenges.** `claim::Pinned::challenges`; in
   `serve::Service::forward`'s injected-call `401` branch, before
   `Renewer::after_401`, a `401` matching a pinned challenge (*Publish*,
   "2FA": the header, or a header-less body within
   `challenges::MAX_BODY`) is relayed as the upstream sent it. Tests in
   `broker::serve` tests: an OTP `401` (header `WWW-Authenticate: OTP`,
   and npm's mixed-case, comma-listed forms; no header and a body
   holding `one-time pass`) reaches the client with its headers and
   body, no renewal tried and nothing marked broken; a header-less one
   whose match lies past 16 KiB, and any other `401`, still becomes
   `403`. Docs: broker.md (*The call*, its
   `401` paragraph), the claim contract table (a `challenges` row).
   Decision: *Native claims*, why a claim may let a `401` through.
5. **Auth routes.** `claim::Upstream` gains auth routes;
   `broker::policy::steps` refuses them at step 2 like an auth host
   (after `Service::request`'s host, browser and WebSocket checks,
   before `route::check_path` and the phantom-slot checks), on
   a claim `InstanceClaim::native` marks (steps 3 and 5's broker tests
   mark the `npm` claim native in their hand-built `state.toml`; `run`
   marks it from step 7),
   while the home grants an `npm` credential to the instance (*Native claims*: *granted*), any version, or `credentials.toml` can't be read (the home, plus the config and `state.toml` when they read). Tests:
   with a credential, phantom-less `POST /-/v1/login`,
   `PUT /-/user/org.couchdb.user:alice` and the OIDC exchange refused,
   each with the phantom too; `PUT /-/user/org.couchdb.user:a%2Fb`
   refused; `GET /-/whoami` phantom-less passes; with a credential and
   an unrecorded version, and with an unreadable `credentials.toml`,
   still refused; with no `npm` credential, one granted only to
   another profile, and no credential with a `devsandbox.toml` that
   doesn't parse or `state.toml` unreadable, all three reach upstream (stripped with the
   phantom, uninjected without); `npm.json` parses (`every_builtin_parses`). Docs: broker.md *Policy* step 2, the claim
   contract table's `upstreams` row (today `auth` and `pass` only)
   gaining auth routes. Decision:
   *Auth hosts fail closed* amended (routes on a shared host; why that
   doesn't reopen Deny by default's rejection).
6. **Cache on a claimed host, pinned fallback.** `instance::plan` keeps
   claimed cache hosts in `Intercept::caches`; `claim::Upstream::fallback`
   (pinned, built-ins only, refused with `auth`), `npm.json` pinning it
   on `registry.npmjs.org`; `instance::broker_spec` lists as the shared
   port's `fallback` the cache hosts no claim takes and the upstreams
   their claim pins `fallback`;
   `serve::Service` sends stripped and uninjected calls on a cache host
   to `packages::Cache::request`, with the strip reason; the cache
   hands a fence- or route-stripped or broken call's upstream `401`
   back unwritten, from `pass` and the tarball path alike, and the
   broker answers it through `Service::stripped_401` (a no-credential
   call's is relayed); `commands::run::mounts::global_cache_warning`
   names private npm packages for a global `npm` cache whenever the
   native claim is wired, credential or not (its own clause, not
   `has_claims`'). Tests:
   `instance::tests` (a claim and a cache share a host; the broker file
   lists a pinned-`fallback` upstream in `proxy-fallback` with or
   without `caches`, and a claimed cache host not pinned so out of it),
   `claim` tests (`fallback` refused on a feature's claim and on an
   `auth` upstream),
   `broker::serve` tests with `caches = ["npm"]` and the claim: a
   stripped tarball stored, an injected one passed; a stripped
   packument and a stripped tarball each answered `401` get step 3's
   `403` naming `access.npm.packages`; an uninjected `401` reaches the
   client as sent; with `caches = ["yarn"]`, a scoped tarball on
   `registry.yarnpkg.com` carrying the instance's npm phantom is stored
   with no `Authorization` sent upstream, and one carrying another
   bearer passes uncached; `broker::packages` tests: `Cache::request`
   returns a stripped `401` without writing it,
   `commands::run::mounts::tests::global_cache_warning_says_claims_only_with_them`
   extended (the native clause shown with no credential, and only for
   an `npm` cache). devsbd needs no change: `proxy::serve` tunnels whatever
   the broker file's `proxy-fallback` names
   (`a_fallback_host_with_no_route_is_tunneled_and_a_claim_host_still_gets_a_503`).
   Docs: [package-cache](../../architecture/daemon/package-cache.md)
   *Wiring* ("A host an intercept claim takes" rewritten: it stays a
   cache host for the claim's credential-less calls),
   [in-container](../../architecture/helper/in-container.md#proxy-ports)
   (*Proxy ports*: "a claim's host is never dialed past its broker"
   gains "but an upstream its claim pins `fallback`"), broker.md *Cache
   hosts*, the claim contract table's `upstreams` row (`fallback`).
   Decisions: the daemon's *Daemon-written package store* gets a line
   (a claimed host's credential-less calls feed the store too, same
   rules; its no-daemon sentence holds as is); the helper's
   [*The helper answers its client only after `Accept`*](../../architecture/helper/decisions.md#the-helper-answers-its-client-only-after-accept)
   says a pinned-`fallback` claim upstream is sent direct like a cache
   host, with the why (*The package cache*).
7. **The `npm` claim**, which turns the always-wired claim on, so it
   ships only after step 7a, after step 0's client checks pass (each JS
   client through the helper trusting the member CA), and after it
   meets the bar itself (*Performance*): its gate is a scripted cold and
   warm `npm ci` with the claim wired and no login, against no claim
   and, with `caches = ["npm"]`, cache only; a miss pulls the matching
   step 8 work in before it ships.
   `npm` joins `builtin::NATIVE` (so `access.npm.enabled` is accepted
   and `access.sentry.enabled` refused naming `npm`, both tested in
   `config::tests`) with `builtin/npm.wiring.json` (one
   `line`-mode file, `.npmrc` under the home, yielding to the
   registry's six auth keys at any of its darts);
   a docker test that an image `~/.npmrc` with its own token is left
   byte for byte; route
   checks as `broker::anthropic_claim`
   has them (`broker::npm_claim`, test-only) over
   `tests/fixtures/agents/npm-calls.json` (the step 0 capture); a docker
   test like `claims_wire_env_files_and_listeners_with_docker` where
   `npm install` of a scoped package and `npm publish --otp` go
   through the broker to a fake registry, and the end-to-end check
   (beside `package_cache_end_to_end_with_docker`) that a sandbox wired
   before any login installs a public package and runs `npm audit`,
   then, after `devsandbox login npm` on the host and with no restart,
   installs a scoped one with the credential. `devsandbox login npm` needs
   no code (`commands::login::login_at` resolves built-ins by name).
   The `npm_claim` checks cover the `audit` route injected (and
   `audit=false` sending none), and every row of the read-before-write
   table: for a scoped package in the fence, each command's read is
   injected and its write reaches its scope (asked, or `never`); for one
   outside it, the read goes stripped and the write is refused naming
   `access.npm.publish`; `npm dist-tag add` of a private package
   reaches its asked `PUT`; `npm owner add` and `rm` stop at the
   stripped user read's `403`, never sending the `never` write;
   `npm access grant`, `npm trust github` and
   `npm trust revoke` refused as `never`, phantom or not. Step 0's
   capture includes an install's audit call and each command in the
   table. Docs: a new
   `docs/architecture/credentials/npm.md` (modeled on `gh.md`),
   [providers](../../architecture/credentials/providers.md),
   [credentials CLI](../../reference/credentials-cli.md) (`login npm`),
   [skills/devsandbox-cli](../../../skills/devsandbox-cli/SKILL.md)
   (the `login` entry: `devsandbox login npm`, a pasted granular token,
   applying to running sandboxes with no rebuild), the site's
   `secrets.mdx` row,
   [status](../../status.md#credentials) limitations (fleet, other
   registries, yarn until step 9, and the native claim's: npm config
   `run` doesn't read, a member CA or helper that fails, the proxy
   settings podman reads from containers.conf, a daemon whose env or
   resolver differs, the host's egress past `run`'s checks, non-Node
   clients and browsers calling the registry, proxy and CA variables
   from shell startup files, a `credentials.toml` that breaks after
   `run`, a failure after `Accept`, a symlinked or other-user-owned
   `~/.npmrc`, a `stow` of `~/.npmrc` in `postCreateCommand` refused
   when the user logged in before `run` (and its recovery), a login
   after `run` reaching lifecycle commands only at the next rebuild, a
   pre-login in-sandbox `npm login` and its recovery (`npm config
   delete //registry.npmjs.org/:_authToken`, `devsandbox start`), a
   reinstall of the member CA dropping a root added after the build,
   the helper's wait before the direct fallback,
   each with `access.npm.enabled = false` as the opt-out); the
   user-facing `access.<kind>.enabled` docs:
   [config](../../architecture/config.md) (`sandbox_hash`: "minus …
   `profiles` and `access`" becomes "and `access` but its `enabled`
   fields"),
   [rebuild and drift](../../architecture/instances/rebuild-and-drift.md)
   (its `access` exception, the same) and
   [skills/config-toml-spec](../../../skills/config-toml-spec/SKILL.md)
   (the field, and "Exceptions, applied without a rebuild: … `access`"
   gaining "but `access.<kind>.enabled`"). No `src/serve/` wire struct is
   expected to change. If the ask's payload gains a field for
   `{package}`, `npm/devsandboxes/index.d.ts` follows. With npm.md in
   place, [providers](../../architecture/credentials/providers.md)'s
   intro and *The registry* name `npm` as the native built-in and link
   it.
7a. **Compression on uninjected calls**, built before step 7 ships
   (*Performance*). On a call with no injection to a claim that
   rewrites no answer, `serve::Service::forward` forwards the client's
   `Accept-Encoding` narrowed to `gzip` and `deflate` (the codings the
   cache and the broker already know: the registry answers `br` when
   offered it, and npm's minipass-fetch asks `gzip,deflate`), instead of
   `upstream::RESERVED`'s `identity`, and relays the body raw. The
   same for a stripped or uninjected call step 6 hands to
   `packages::Cache::request` when it isn't `keepable`: its `pass` takes
   the client's narrowed `Accept-Encoding` instead of
   `serve::upstream_headers`' `identity` and relays raw too; its
   `tarball` path keeps `identity`.
   `broker::upstream::response::body` today always decodes gzip and
   deflate and `content_encoding` refuses any other coding (the module
   header: "`br` and `zstd` are refused"); it gains a raw mode for
   such calls: no decoder, the upstream framing and `Content-Encoding`
   passed as received, any coding (a `br` an upstream sends unasked
   included) relayed rather than refused, since nothing reads the body.
   Tests in `broker::upstream` and `broker::serve` tests: a stripped
   packument comes back gzipped with its `Content-Encoding` and length;
   a client offering `gzip, deflate, br` reaches upstream as `gzip,
   deflate`; a `br` answer to a raw call is relayed, and to an injected
   call still refused; an injected call still sends `identity`; a
   github claim's outside call still `identity` (its answers are
   scrubbed); with `caches = ["npm"]` and the claim, a stripped
   packument through `Cache::request`'s `pass` comes back gzipped while
   a `keepable` tarball fetch still sends `identity` and is stored;
   `pass_through` (no claim) unchanged. Docs: the
   `broker::upstream` and `response` module headers, broker.md *The
   call*, [package-cache](../../architecture/daemon/package-cache.md)
   (a claimed host's passed requests compressed), broker.md *The call*'s upstream client
   (`Accept-Encoding`).
8. **Performance**, as step 0's numbers size it and step 7's gate
   requires (*Performance*): what keeps step 7 under the bar (keep-alive
   if the handshakes miss it, memoized `Sources` if the per-call reads
   do) lands before step 7 ships; the rest, for logged-in sandboxes,
   may follow it. Upstream keep-alive in
   `broker::upstream` (after *Open questions* 8), compressed answers
   to injected calls decoded at the broker (after *Open questions* 9),
   memoized `Sources` in `broker::serve`, or any of them. Tests: a reused connection still checks the authority, a
   closed one is redialed through `addr::allowed`; an edited
   `credentials.toml` applies to the next call on a kept connection;
   a gzipped answer holding the injected value reaches the client
   decoded with the value masked; a cache tarball fetch still sends
   `identity` and is stored. Docs: the `broker::upstream` module
   header, broker.md "Nothing is cached" and *The call* (its
   upstream client's `Accept-Encoding`).
9. **Other clients**, per step 0. yarn by one of the two ways in
   *Wiring*: `registry.yarnpkg.com` as a second upstream of
   `src/credentials/builtin/npm.json` (pinned `fallback`, fenced and
   cached like `registry.npmjs.org`; `config::cache_hosts` already
   binds it for `yarn`), with `YARN_NPM_AUTH_TOKEN` added to
   `builtin/npm.wiring.json`'s `phantom.env` for berry, set only when no
   layer the container gets or `remoteEnv` already sets it (a native
   `phantom.env` never replaces the sandbox's own value: the rule *Wiring*
   gives for `NPM_TOKEN`; test: a `containerEnv` value survives); or, if it takes
   no npm token, a status limitation naming the user's
   `registry=https://registry.npmjs.org/` (classic) or
   `npmRegistryServer` (berry). pnpm and bun, if step 0 finds they don't
   read the phantom line in `~/.npmrc`: a status limitation, public
   installs only.
   Tests: `broker::npm_claim` over yarn's and pnpm's captured calls
   (`tests/fixtures/agents/yarn-calls.json`, `pnpm-calls.json`), and the
   step 7 docker test run with `yarn` and `pnpm`. Docs: `npm.md`'s
   clients section, [package-cache](../../architecture/daemon/package-cache.md)
   *Wiring* if `registry.yarnpkg.com` becomes a claimed host,
   [status](../../status.md#credentials). Decision: none unless the
   second upstream changes *Native claims*.
10. **GitHub Packages**, after *Open questions* 6: its own native claim
    on `npm.pkg.github.com`, and, with lean (a), a login check reading
    the pasted token's `X-OAuth-Scopes` (its own plan step when it
    comes).
11. **Host-per-customer registries** (Artifactory, Nexus, Verdaccio,
    custom URLs): needs its own plan for config-supplied upstreams.

## Open questions

1. **Which sandboxes get the native `npm` claim?** It's wired whatever
   the home holds (the user's call), so the question is the sandboxes
   without npm. (a) Those whose image has JS tooling on its `PATH`,
   `access.npm.enabled` overriding: zero cost elsewhere, but a tool
   installed after the build (`postCreateCommand`, nvm at runtime)
   needs `enabled = true` once, then a rebuild. (b) Every sandbox on
   unix with the helper, `enabled = false` to opt out: npm installed any
   way works, every sandbox gets the proxy env and CA. Lean (a), the
   default taken, revisited with step 0's count of images that install
   node only at create.
2. **Default read fence.** With `access.npm.packages` unset: (a) every
   scoped package is injected (login alone installs private packages;
   public scoped tarballs miss the cache), (b) only what
   `access.npm.publish` names is (nothing else private installs until
   the config names scopes). Lean (a). Writes stay off until `publish`
   names a package either way.
3. **Publish asks with 2FA.** A presence ask per call means a publish
   that hits OTP is asked twice. Options: (a) accept it; prefer
   `--otp` or stage publish; (b) let an approved call's OTP resend
   (same package, within its `hold`) through unasked; (c) make
   `publish` a plain asked scope so *this instance* answers stick.
   Lean (a) first, (b) if it bites.
4. **In-sandbox `npm login`.** Auth routes (step 5) change a credentials
   decision. Taken: refused while the home grants an `npm` credential to the instance (*Native claims*: *granted*), any version, or `credentials.toml` can't be read, so a sandbox
   with no credential granted keeps today's behavior, a broken config
   included; an unreadable `credentials.toml` at `run` skips the wiring,
   and one that breaks after `run` refuses until fixed (a limit). Options: (a) that;
   (a') refused whenever the home holds any `npm` credential, any
   profile (one home read, no config; but refuses a login in a sandbox
   whose profile was never granted one, where nothing is gone around);
   (b) refused in every wired sandbox
   (closes the two-hour token in sandboxes that never logged in too,
   but makes them worse than today); (c) never refused (the user's own
   login passes, and a logged-in sandbox can hold a token outside the
   fence). Lean (a).
5. **A global npm cache with private packages.** Options: (a) warn
   at every `run` where the native claim is wired, credential or not
   (a login usually comes after `run`, so the warning can't wait for
   one); (b) refuse `scope = "global"` for `npm` when the claim is
   wired; (c) give `npm_config_cache` a per-instance path then. Lean (a).
6. **GitHub Packages with a classic PAT.** GitHub Packages takes only
   classic PATs, which reach every repo when they hold `repo`. Options:
   (a) accept a `ghp_` token for the GitHub Packages claim only (its
   own credential, never the `github` claim's), refused at `login`
   unless its scopes (GitHub's `X-OAuth-Scopes` on a check call) are
   within `read:packages` and `write:packages`; (b) accept it only as a
   broad credential (`--broad`, [Broad tokens](../../architecture/credentials/decisions.md#broad-tokens));
   (c) don't support GitHub Packages until it takes fine-grained
   tokens. Lean (a): a packages-only classic token reaches no repo, so
   it's narrow by what it can do; the scope check is new login code,
   which step 10 plans.
7. **npm config `run` doesn't read.** The image's global and user npmrc
   aren't read at `run`, so a `cafile` there (TLS fails against the
   broker) or a literal registry token in the global npmrc (outranked by
   the phantom line) is a limit; the `${NPM_TOKEN}` and
   `${NODE_AUTH_TOKEN}` forms are caught by the env skip. Options: (a)
   accept, named, `enabled = false` the opt-out; (b) a probe in the
   facts container running `npm config get cafile ca` and reading the
   global npmrc as the remote user, its failure kept to npm's own facts
   and uncached; (c) devsbd, which reads `~/.npmrc` anyway, also leaving
   out the line when the user config sets `cafile` (no help for TLS,
   which the proxy env already routes). Lean (a), (b) if step 0 finds
   common images setting either.
8. **Upstream keep-alive.** The broker's upstream client is one request
   per connection by design. Options: (a) keep it, and accept a
   handshake per uncached npm request; (b) pool idle connections per
   address and authority for every claim; (c) pool only for cache and
   `npm` hosts. Lean: decide on step 0's numbers, (b) if handshakes
   keep step 7 over its bar (*Performance*), decided before step 7
   ships.
9. **Compressed answers to injected calls.** The broker asks for
   `identity` so it can redact plain bodies; calls with nothing
   injected relay compression already (step 7a), so this is only the
   logged-in sandbox's scoped reads and writes. Options: (a) keep it,
   and accept 2-5 times the packument bytes per injected npm request;
   (b) ask for
   gzip and deflate for every claim's calls, decoding at the broker
   (host CPU, plain bytes over the bridge), cache tarball fetches
   excepted; (c) the same for the `npm` claim only. Lean (b) if step
   0's transfer numbers matter: one rule, and other claims' JSON APIs
   gain too.
