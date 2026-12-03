# Credential broker

Status: agreed; steps 1-4 built (with github-and-sentry-access steps
1-2 and git-gateway step 1), step 4b and steps 5-7 after. The core the other credential plans build on:
[github-and-sentry-access](github-and-sentry-access.md),
[git-gateway](git-gateway.md), [agent-credentials](../explore/agent-credentials.md).
The whole design, with diagrams, is the site's
[Credentials and access](../../../site/src/content/architecture/secrets.mdx)
page (`/architecture/secrets`). Supersedes the parked CLI-shim plan
(`cli-proxy`, deleted), whose HTTP-over-the-helper option this
generalizes.

Builds on: the helper's reserved `HTTP_PROXY` channel
([protocol](../../architecture/helper/protocol.md)), the agent relay's
routing to the newest capable bridge
([ssh-agent](../../architecture/helper/ssh-agent.md)), `AGENT` streams and
`[[agent]]` grants by member key over links and routes
([fleet](../../architecture/daemon/fleet.md)), profiles and
[Profile choice](../../architecture/instances/decisions.md#profile-choice)
(only a profile's name crosses machines; what it does is the host's own
file), signed configs
([Signed configs](../../architecture/daemon/decisions.md#signed-configs)).

## Goal

No secret enters a container, on any machine. A tool in a sandbox holds a
*phantom* (`dsbx_<credential>_<random>`, or a prefix the claim declares:
*Phantoms*): token-shaped, bound to one instance, useless anywhere else. Its HTTP goes to a loopback listener of
`devsbd`, over the instance's bridge, to a broker in `devsandbox serve`
that checks policy, swaps the phantom for the real credential and makes
the call. The credential's *home* (the member where you logged in) is the
only place it rests and the only one that grants it. Log in on an
always-on member (a box, not a laptop) for credentials remote sandboxes
use: a static one is brokered only while its home is reachable.

Non-goals here: what a given tool needs (the per-tool plans), network
isolation (a sandbox bypassing the proxy just gets no credentials; making
egress lists binding needs an internal network, not this plan), and
sandboxes that are the host: one with the runtime socket bound or running
`privileged` can read its host's files and use any instance's bridge;
one with the host's display or session sockets bound (`/tmp/.X11-unix`,
Wayland, the D-Bus session bus, `$XDG_RUNTIME_DIR`, which holds
`serve`'s socket) can drive the desktop and answer any instance's asks,
`presence` included, which holds only while none runs where asks are
answered. `run` warns when such a sandbox runs on a host that brokers
any credential or is one's approver, and `access ls` marks it. Nor
host networking: on `--network=host` devsbd's loopback listener would be
the host's, so `run` refuses claims there (unreachable today: `runArgs`
is parsed and ignored).
Two side doors are the other plans': ssh through the agent relay
(git-gateway filters its keys under a git-host claim) and VS Code's
attach, which forwards the host's git credentials and agent (outside
the guarantee; `devsandbox vscode` warns, git-gateway).

## Shape

- **Identity is the bridge.** A stream on an instance's bridge comes from
  that instance; nothing the container sends changes it (as with notify
  records today). Across machines the instance's host signs a claim with
  its member key: `{member, instance_id, incarnation, name, sandbox, root,
  profile, repos, claim, access}` (`incarnation`: random, minted at `run`
  and dropped at `rm`, as `unique_instance_id` hands a removed
  instance's id to the next `run` of that name; `claim`: the digest of the instance's claim for that
  credential; `access`: its config's resolved `access.<credential>`,
  read from the host's config at signing as the local check reads it, so
  an edit reaches both alike; plus `placer`, the member key of the peer that placed it,
  if one did), per `CRED` stream over the proven link. The home checks the
  signature against the membership log and trusts the member for its own
  instances, as far as it granted that member: the home enforces the
  grant, `max`, the profile's name, the bound claim and every route's
  scope (undelegated calls: *Delegation*); the rest (`instance_id`, `incarnation`, `name`, `sandbox`,
  `root`, `profile`, `repos`, `access`, `placer`) is the member's word (the home
  intersects `access` with the grant; its `repos`, which widens the
  fence, is as member-asserted as `repos`), so what the home remembers for
  an instance (answers, denials) is keyed by the member key with
  its `incarnation`, never by an instance id or sandbox name. Locally there's no
  claim to sign.
- **The repo fence** (`repos`) is the host's read of the folders' remotes
  (raw, no `insteadOf` applied, in a one-off container, never by host
  git: git-gateway, *The folder's remotes*) at a folder's first `run`, recorded per folder in `state.toml` (kept past
  `rm`) and snapshotted on each `Instance`; never re-read at `start`,
  `rebuild`, autostart or a later `run`: the checkout's `.git/config` is
  writable from the container. A remote added since counts only once the
  config names it (the one way to widen a fence); `devsandbox access
  forget <folder> <repo>` narrows it (github-and-sentry-access).
- **What a sandbox mounts**: `run` refuses a bind, read-only too, whose
  source covers a config root, a whole `shared-volumes/` dir, another
  instance's volume or worktree, or what `key_guard` guards, and warns of
  a shared writable bind other instances run code from (`cargo`,
  `pnpm-store`, or a checkout another sandbox owns, through a `folders`
  worktree's companion `.git` mount or a `worktree = "never"` bind: hooks,
  `core.fsmonitor`, build scripts), marked in `access ls` when the
  sandboxes' fences or grants differ: an instance bounded by the broker
  still runs as any instance that writes what it executes (git-gateway's
  clones drop the companion mount). The warning is only for an instance
  with claims (orchestrator's narrowing: otherwise every sandbox sharing
  the caches warns on every run). It refuses `runArgs` that join
  another instance's namespaces or volumes (`--network`/`--pid`/`--ipc
  container:`, `--volumes-from`, podman `--pod`) when either has claims,
  as `worker_policy` does for worker trust. A sandbox that needs the config
  gets its files read-only, one bind each (agent-credentials); an edit it
  wants to the live config is a host-side confirm (the diff shown as a
  permission request, step 4b), with [signed configs](../../architecture/daemon/decisions.md#signed-configs) signing on top from step 6.
  The config refusal holds without claims (an edit could hand a sibling or the next
  `rebuild` claims), so a config inside its own `folder` (`folder = "."`)
  stops running: move it beside the repo.
- **In the container**: `devsbd daemon` listens on `127.0.0.1`, a port
  per upstream of each claim the instance carries (approval is checked
  per call, so a later `access approve` needs no recreate) plus the proxy
  ports (one shared, git's own: github-and-sentry-access), from a high range below the ephemeral one (`ip_local_port_range`,
  32768 up by default) so dev servers and loopback clients never hold
  them (ports fixed at `run`, a rebuild adding a new claim version's; `onAutoForward: ignore` in the VS Code name config's
  `portsAttributes`; refused by `forwards.*`). The host writes the listeners and phantom files
  into a broker file of the helper's (not the boot file, which exists only
  for `autostart = "runtime"`), installed with the helper before any
  lifecycle command; every daemon start (install, `devsbd boot`, a
  bridge) reads it, so lifecycle commands never meet a closed
  `HTTPS_PROXY`; what the entrypoints start does, until `devsbd boot`
  runs after them (until `materialize` installs the helper on first
  create): a one-shot fetch there fails. Two modes per upstream:
  - *base URL*: plain HTTP from the tool (`SENTRY_URL`,
    `ANTHROPIC_BASE_URL`), no CA; TLS starts at the broker.
  - *intercept*: `HTTPS_PROXY`, `CONNECT host:443`, TLS to a leaf the
    broker makes for that host. Only bound upstreams go to the broker
    (the hosts a claim's `git` field names only on git's own proxy port,
    github-and-sentry-access; the `CONNECT` host case-folded, trailing dot dropped, before
    matching);
    devsbd dials any other `CONNECT` target itself, from the container
    (its DNS, its networks, through the proxy the container had if
    any: the config's `containerEnv` or the image's ENV,
    `facts::image_facts`, recorded in the broker file; `run` warns when
    `remoteEnv` sets a proxy variable, which would bypass the route).
    Both cases of `HTTPS_PROXY` / `NO_PROXY` (loopback, the
    services' aliases and the original `NO_PROXY` minus bound upstreams) and `NODE_USE_ENV_PROXY=1` (Node 22.21+ / 24;
    older Node: base URL only) go on the container env with the phantoms
    and the CA variables: a process that holds a phantom has the route
    too, VS Code terminals and the container's own processes included.
  Each connection is `Open(HTTP_PROXY)` with a header (mode, target),
  a hint the broker checks against the instance's bound claims and the
  phantom, routed to the newest bridge advertising a new `HTTP_PROXY`
  cap, held up to 1 s like agent streams. Flow control is `Window`
  credit, as on `Connect`.
- **The broker** (`serve`): terminates TLS (intercept; ALPN `http/1.1`
  only), parses **every** request on a connection with strict framing
  (ambiguous `Content-Length` / `Transfer-Encoding` refused; `Upgrade`
  refused until designed; `Expect: 100-continue` answered after policy),
  decides (below), injects, calls upstream with redirects off
  (`Location` passed back, rewritten to the loopback in base-URL mode
  when its host is a bound upstream, as is otherwise) and
  `Accept-Encoding: identity` (an encoded response anyway is decoded as
  it streams, re-framed chunked), streams the body both ways, strips
  token-shaped response headers and redacts the injected value wherever
  it comes back (an exact-match pass over headers and body, for the value
  and its basic-auth base64, a same-length mask so passed-through
  framing holds, carrying over between chunks only a tail that is a
  prefix of the value, so an SSE event isn't held for the next). An upstream address that resolves to loopback,
  link-local or private/ULA ranges is refused at connect, checked on the
  address dialed (so DNS rebinding gets nothing), unless the call is injected and its
  approved bound claim marks that upstream private (a self-hosted Sentry
  on the LAN; a phantom-less call to it gets a bare `401` from the
  broker, never dialed, so git still reaches its credential helper): no
  feature turns the broker into a way into its host's network. Request
  bodies are read only when a scope table needs them (GraphQL's parsed
  document, `git-receive-pack` commands, a model call's `model`, MCP's
  `tools/call`), and parsed strictly: a `Content-Encoding` one decoded
  within the body bound, duplicate keys and batches refused, one that
  doesn't decode or parse denied; a body past the bound (model calls run
  to 128 MB) is scanned as it streams upstream, a violation aborting the
  upstream request before its body ends. Requests with an `Origin` or `Sec-Fetch-Site` are refused,
  and so is a `Host` other than the listener (base URL) or other than the
  `CONNECT` target and SNI (intercept): a browser in the sandbox can't
  drive the broker. Its upstream calls use the host's proxy env (the
  proxy exempt from the address check; the target resolved and checked
  on the host, `CONNECT` to the checked address, SNI by name) and trust
  the host's native store (corporate TLS inspection).
- **Phantoms**: made at `run`, kept on the `Instance` in `state.toml`,
  dropped at `rm`. Not secret, so they go on the container env (`-e`) and
  the files a claim names (written by devsbd from its broker file, never onto a mount
  or volume target nor over a file that isn't a phantom: `run` warns and
  skips such a file, as a shared tool login mounted rw would be
  overwritten and leak-flagged by every other instance). The broker
  knows phantoms by its table, never by their shape, so a claim may
  declare a prefix for a client that picks its auth mode from the key's
  (zidane reads `sk-ant-oat…` as OAuth). Every injected
  request must carry the instance's phantom, in both modes (one
  exception: devsandbox's own `mcp` claim, where the bridge's identity is
  enough, agent-credentials), and the real
  value replaces it only in the bound claim's `inject` slot (a request
  carrying that header twice is refused; a claim naming two slots for
  one credential, Anthropic's `x-api-key` and `Authorization: Bearer`,
  which zidane sends, injects into the one holding the phantom and
  refuses a request filling both): a phantom
  anywhere else (URL, other headers, a body) goes upstream as is, never
  swapped, so no posted text stores the token. Without one it goes
  upstream uninjected (git gets GitHub's 401 first, so the credential
  helper the claim's `git` sets hands over the phantom, git-gateway). A phantom arriving on another
  instance's bridge is refused and logged: leak detection for free.
- **Lifetimes**: the phantom lives until `rm`. A credential at its home
  doesn't expire for us. A token minted from it is renewed behind the
  phantom ahead of expiry, with a margin longer than a long request, so a
  tool never sees an expiry. A 401 anyway renews and replays the request
  only when its body is held (none, or under a bound); a streamed body
  past that can't be replayed, and the 401 reaches the tool with the
  reason in the body. Delegated tokens (*Delegation*) expire at most as
  the upstream says, the backstop for a member gone before `rm` reaches
  it, and are refreshed ahead of expiry the same way. An upstream 401 on
  a freshly renewed or static credential is no 401 to the tool, which
  would send it to the tool's own login: a `403` broker refusal naming
  `devsandbox login <credential>` and the home. The sandbox shapes every
  byte but the slot, so such a 401 marks nothing by itself: the
  credential is marked broken in `access ls` and its `approvers` notified
  (once, until a login) only on a refused refresh, an unreadable store,
  or a 401 on the claim's `check` route the broker calls itself. Broken
  refuses no call. A claim may intercept its provider's token and
  registration endpoints, or another provider's it only guards (no
  `inject` slot) (*Policy*'s third step; agent-credentials).
- **`credentials.toml`**, next to `state.toml`, read only on the home:
  per credential `source` (a file store beside `member.key`, 0600, the
  default on Linux, where a headless box or a user unit started before a
  desktop session has no unlocked keyring; the OS keyring on macOS; an
  external store such as `op://…` later), the approved claim versions
  (the claim minus its container-side wiring, keyed by a hash of that
  part, not the feature artifact's digest; an instance pins the one it
  ran with, so approving a new version never breaks a running instance;
  a version goes with its last instance or by `access revoke`; what's
  pinned and how a version gets approved: github-and-sentry-access,
  *The claim contract*), `profiles`, `members` (who may broker it, like
  `[[agent]]`), `approvers` (member keys that may answer its asks),
  `delegate`, `max` scopes, `as` (the token kinds it offers, for a
  credential that has several), and rules (remembered answers,
  hand-written ones). A `members` entry gives that member the whole grant unless it
  carries its own `max`. Nothing in a config can widen it. A claim and a
  config's `access.<credential>` name the credential's kind (`sentry`);
  an instance takes the home's entry (`sentry-work`) granted to its
  profile (github-and-sentry-access, *Profiles*). One feature
  per instance claims a given credential: a second is refused at `run`.
  `key_guard` matches files by name, so it lists this file, the file
  store, the CA key and `access.json` beside the member key's.
- **Policy** per call, first refusal answers: instance known → the
  target host is an upstream of one of the instance's claims → a
  token or registration endpoint a bound claim (or an `mcp` binding)
  marks is never forwarded, phantom or not: a phantom's refresh gets the
  same phantom and a far expiry, anything else a refusal naming
  `devsandbox login <credential>` →
  credential (by phantom; none, `mcp`'s bearer-less injection aside: the
  instance's host sends it upstream uninjected itself, the steps below
  skipped, so a home that is down breaks only calls that carry a
  credential); the rest evaluated by whoever injects (the home for a
  remote instance, unless *Delegation*) → that credential's bound claim is an approved
  version (else a refusal naming `devsandbox access approve
  <credential>` and the home; checked at `run` too, refused there when the home
  answers, a warning when a remote home is offline) → the target host is
  an upstream of that bound claim (a phantom sent to another claim's upstream,
  on its listener or the shared proxy port, is refused and logged, as a
  foreign one is) → granted to this profile and member →
  asked for in the
  config's `access.<credential>` (the claim's `access` for a remote
  instance; request ∩ grant, an unset `scopes` requesting and an unset
  `max` granting every scope of the claim, also checked at `run`;
  a remote home offline then is a warning, the per-call check stands) →
  the fence, for credentials that have one: the scope table attributes
  the route to a repo (case-folded, `.git` stripped, the query string
  ignored; strict in the repo part, dot-segments, encoded dots and `//`
  refused anywhere in the path before anything is injected, `%2F` past
  the repo decoded once:
  github-and-sentry-access, *Matching*; `/repositories/{id}` and node
  ids resolved by the home) or lists it as repo-less (never asked: an
  `ask` scope denies there, as an answer couldn't name a repo); a route
  it can't place, unknown ones included, is
  denied, and a repo outside the fence gets no credential, never asked:
  the request goes upstream with the phantom stripped, from the
  instance's host, as to a stranger (public data works where the
  upstream serves it anonymously: GitHub's REST API and git, under 60
  requests an hour per IP shared with the host, never its GraphQL); its
  response carries `devsandbox-fence: outside`,
  and an upstream `401` becomes the broker's refusal naming
  `access.<credential>.repos`, so no tool is sent to its own login → the
  bound scope table maps the route to a scope: allow, ask or deny, deny
  wins; for a credential without a fence, unknown routes are scope
  `other` (ask). Routes marked `never` (ones that mint a credential or
  plant one or a standing access path: tokens, deploy keys, hooks): no
  ask or rule opens them.
- **`presence`**: the claim marks routes and ref forms that need a
  human even when the scope allows them (a release, a tag push, a branch
  deletion), each with the field naming its target (a pushed ref, a
  release's `tag_name`, a ref mutation's ref; ids resolved to the ref by
  the home). Not a scope, so no config grants it: always asked, answered
  only once or for this instance on that one target, never by a rule,
  signed policy or a container (a delegate's own code, under
  *Delegation*); unattended, it waits out the hold and is refused. The routes are each tool's plan
  ([github-and-sentry-access](github-and-sentry-access.md),
  [git-gateway](git-gateway.md)).
- **Who's asking**: `access.*` and `credentials.*` are local clients'
  only, `denied` to peers under either trust (as `member.*` is, in
  `lent::admit`), except from a credential's `approvers`: the home pushes
  them `access.changed` over their links and admits their
  `access.pending` / `access.decide` and `credentials.login` (the secret
  over the proven link) for that credential, so a laptop answers for a
  headless home. A placed instance's grant is its host's ∩ its
  `placer`'s (by key, never by its `fleet/<peer>/` root, whose name is
  the host's own), so a host can't borrow a wider grant by naming
  another placer; a `full`-trust peer is the user otherwise. A profile change re-checks
  grants.
- **`devsandbox login <credential>`** on the home or an approver: device
  flow, browser OAuth or paste, per the claim's `login`; stored in the
  home's store, the claim bound beside it.
  `devsandbox access ls|revoke` lists grants, remembered answers, pending
  claim versions and the live minted tokens; `access approve` and `access
  forget` are github-and-sentry-access's.
- **The member CA**: an ECDSA P-256 key and self-signed CA per member
  (ed25519 stays the member identity: browsers and other verifiers
  refuse Ed25519 certificates), beside `member.key`. Name-constrained to
  the hosts some claim intercepts; a new host reissues the cert over the
  same key and re-installs it in place over the helper (a stopped
  instance at its next `start`), no drift. Leaves
  are backdated for clock skew. Trust goes in at create: the CA into the
  container's system bundle (written as root over the helper, then
  `update-ca-certificates` or the distro's equivalent, from its anchors
  dir so later regenerations keep it), and on the container env
  `NODE_EXTRA_CA_CERTS`, `DENO_CERT` (they add) plus `REQUESTS_CA_BUNDLE`,
  `AWS_CA_BUNDLE` (they replace certifi's roots) pointing at the system
  bundle file itself, never a snapshot, so a corporate CA added later
  still counts. An image with no system bundle gets one written from a
  vendored Mozilla set (`webpki-roots`) plus the CA, never the CA alone.
  No `SSL_CERT_FILE`: Go (gh), OpenSSL and libcurl (git, curl) and Bun
  (zidane) read the system bundle on Linux, no custom build. git gets `http.https://github.com/.sslCAInfo`
  pointing at the same file, over a dotfile's or nix's own bundle path
  (git-gateway). Java ignores `HTTPS_PROXY`, so it and
  compiled-in roots are base-URL only.
- **Permission requests**: an `ask` holds the request (the claim's
  `hold`, 120 s default, as tools' timeouts differ) and
  raises a request on the home: `access.changed` notifications,
  `access.pending` / `access.decide` methods, a dashboard modal, a desktop
  popup, `devsandbox access pending|approve|deny <request>` (the
  `machine pending|approve|deny` shape; `access approve <credential>`,
  naming no request, approves a pending claim version instead). Answers: once, this instance (until
  `rm`), always (a rule in `credentials.toml` matching credential, scope,
  the repo for repo-attributed scopes and `sandbox`, plus the member key
  for a remote instance; hand-written ones may match `profile`, `sandbox`
  or member), deny (remembered; its
  refusal says so and names `access revoke`, so an agent stops retrying);
  `presence` and budget asks ([agent-credentials](../explore/agent-credentials.md))
  take fewer. Asks dedupe per instance, credential, scope and, for
  repo-attributed scopes, repo (`presence`:
  method, route and target), a retry of a pending call joins it, and an
  answer after the hold becomes a one-shot grant for the instance's next
  matching call within minutes. In the container, `devsbd access wait
  <request>` (a `control` op exempt from the dispatcher check and held
  like `events-follow`, its own instance's requests only, ids
  unguessable, relayed to a remote home over `CRED`) blocks until the
  answer. Targets and routes, sandbox-shaped, are shown to approvers
  with control characters escaped. Stored
  in `access.json`; a remote instance's "this instance" answers age out
  after 30 days unused, as the home doesn't see its `rm`. Open asks are
  capped per instance (one `presence`, a few scope asks): a call past
  the cap is refused at once ("another request pending"), no popup, so
  volume can't wear an approver down. Not built on the Inbox, which is frozen and going away
  ([status](../../status.md#planned)).
- **Refusals** take the upstream's own error shape, which the claim
  declares (`refusal`: GitHub's `message`, Anthropic's `error`, git's
  `report-status`; for MCP's `tools/call` a `200` result with
  `isError`), with a one-line reason and a `devsandbox` object (verdict,
  request, credential, scope, what to do): `403` for pending, denied,
  not approved, not granted, an out-of-fence write and a broken home
  credential; `503` with `Retry-After` only for an unreachable home;
  never `WWW-Authenticate`, which starts a client's own login. A pending
  call on a model route gets the provider's retryable shape instead
  (Anthropic's `529`), and a stream cut mid-response ends with an error
  event of the provider's transient type (agent-credentials).
- **Signed policy**: rules the authority signs and members install like
  configs. A home applies them only if it opts in, and only within its own
  grants.
- **Fleet**: a `CRED` channel on links and routes, opened by the
  instance's host towards the home and answered while the home grants that
  member (read per stream, like `daemon::agent_for`). A credential's
  home is the authority's word, never the home's own: `login` on a
  member the log doesn't already name as home (there it just replaces
  the secret; an approver's `credentials.login` counts as the home's)
  proposes it (`fleet.propose`, as membership changes are,
  `serve::machines::changes`, a new `Change` kind) and the authority-signed membership log
  names one member key per credential, followed through rotations and
  ended by a revocation. `login` stores the secret first, then prints the
  `devsandbox machine approve <id>` to run on the authority (the
  authority's own login signs directly; an unreachable authority is
  reported and a re-run proposes again); meanwhile the host brokers its
  own instances only while the log names no home for that credential,
  and other members' calls get a refusal naming the pending approval and
  the authority. So a member can't make itself a home (it would
  read the calls and forge the answers) and there are never two. The
  home's signed link report (`graph::Report`) only says which members it
  grants, as for agents; a report naming a credential the log gives
  another member is ignored and logged, and a local copy that isn't the
  log's home goes unused, marked in `access ls`. Outside a fleet the home
  is the host. The instance's host ends TLS and,
  for a call carrying a phantom or on an `mcp` route, sends the parsed head with the signed claim (and the claim's canonical
  content the first time the home lacks that version, which it re-hashes
  and keeps pending for `access approve`), and the body once the home
  accepts the call or asks for it (a scope table reading it; the host
  keeps that copy, bounded); an out-of-fence verdict has the host send
  the request upstream stripped itself. The home runs policy, injects,
  calls upstream, redacts and returns the response; the host rewrites `Location` and `rewrite`
  fields to the instance's loopback. A static credential never leaves the
  home. Home unreachable: the
  instance's host holds the request (bounded) while it redials, then
  `503` with `Retry-After`, the reason in the body.
- **Delegation** (decision 3: credentials the home narrows by minting,
  GitHub App installation tokens first) to members its `delegate` lists:
  the instance's host sends `CRED` `mint` with the signed claim; the home
  runs every check up to the fence (grant, `delegate` and `members`
  read per mint, approved version, profile, `access`) and mints for that
  instance alone (keyed by member key and `incarnation`), narrowed to
  fence ∩ granted repos and the permissions of its *allowed* scopes, at
  most the upstream's lifetime. The delegate injects it, running the bound
  scope table and the fence itself; a call that would ask, needs
  `presence` or names a repo by id goes to the home as an undelegated
  call, so asks, rules and `access.json` stay there. Permissions are
  coarser than routes (GitHub's `contents: write` for a push also tags,
  deletes refs and publishes releases), so `delegate = [m]` trusts *m*'s
  daemon to route `presence` home, as fully as the home trusts itself;
  `access ls` marks a delegated credential whose claim has `presence`
  routes. Audit lines go to the home over `CRED`. The delegate deletes an
  instance's token upstream (`DELETE /installation/token`) at its `rm`,
  the home every outstanding one at `access revoke`; expiry covers a
  delegate gone dark.
- **Audit**: one JSON line per call in `access.log` on the home, rotated
  by size
  (instance, credential, route before injection, scope, verdict, who
  decided); per instance in the dashboard beside its requests.
- **The daemon's life**: a running instance with a claim is a
  `live_instances` holder (`host::holds_host`): the broker can't idle out
  under it.

## Ideas weighed

| question | option | verdict |
|---|---|---|
| where TLS ends | in the container (devsbd with a CA key) | fails: the key would be in the sandbox |
| | at the instance's host | chosen: one CA per member, the key stays there, local calls stay local |
| | at the home | every handshake crosses the fleet, and the home needs every member's claims |
| how calls reach the broker | `HTTP_PROXY` channel over the bridge | chosen: the bridge is the identity, works on every runtime |
| | container → host `RPC` | a new transport for byte streams the mux already carries |
| | a `tools` service container (the old CLI-shim plan) | identity is network membership: any container on the network is anyone |
| base-URL routing | path prefix (`/sentry.io/…`) | some tools drop a base URL's path |
| | a loopback port per upstream | chosen unless ports run short: no tool cooperation needed |
| | `Host` header | tools send the loopback host |
| instance identity | from the bridge | chosen: unforgeable from inside, nothing to steal |
| | a client cert per instance | the key would be in the sandbox |
| | by IP on a network | spoofable, breaks with host networking |
| beyond credentials | devsandbox as an OIDC issuer: signed instance tokens for services that accept OIDC (cloud IAM, Vault) | later; the claim is already most of a token |

## Spike findings

2026-11-21, before any broker code. Versions: gh 2.105.0, git 2.39.5
(Debian 12, libcurl-gnutls), git-lfs 3.3.0, curl 7.88.1, sentry-cli 3.8.2
and 2.29.1, zidane 9.6.1 (Bun 1.4.3), mitmproxy 12.3.1. Method: a
devsandbox instance on docker, a mitmproxy broker as a sidecar on the
instance network (forward proxy, its CA in the sandbox's system bundle
only), phantoms in the sandbox, the real GitHub token only in the broker,
temp private repos allowed/forbidden by a path-based fence prototype,
mocks for Sentry and Anthropic.

- Rig: `[services.*]` takes no `mounts`, and a sandbox gets a
  per-instance network only when it lists an isolated service, so the
  sidecar was a plain `docker run`. Nothing here assumes a service holds
  a credential (the broker is `serve`'s).

gh in intercept mode:

- CA from the system bundle alone, phantom in `Authorization: token`,
  any token shape accepted: holds (*Shape*, *The member CA*).
- `gh auth status` assumed to read `GET /`: it first sends GraphQL
  `viewer{login}`, then `GET /`; stripped, "token invalid"
  (github-and-sentry-access, *Routes it can't*).
- Out of the fence "public repos work": false for gh. GitHub serves no
  anonymous GraphQL (403), so stripped `repo view`, `issue/pr list`,
  `repo clone`'s lookup fail on public repos; REST and git work under
  the shared 60/h (*Policy*, github-and-sentry-access *Outside the
  fence*).
- GraphQL can't be fenced by path: holds. New: gh's own queries carry
  `owner`/`name` in variables (parseable); mutations name node ids
  (`addComment.subjectId`), so node-id resolution is needed
  (github-and-sentry-access *Routes it can't*, open questions).
- Under `as = "user"` with queries, search and `/user/repos`
  credentialed, the forbidden repo's metadata leaks (accepted); its
  contents don't (clone 401, mutations stripped).
- A prefix fence injected on `repos/<allowed>/../<other>`, `%2e%2e`,
  `//`; `uploads.github.com` resolves `..` (301 to the other repo):
  strict refusal before injection, now explicit (*Policy*,
  github-and-sentry-access *Matching*).
- Hosts: release assets redirect to
  `release-assets.githubusercontent.com`, LFS objects to
  `github-cloud.githubusercontent.com` / S3; telemetry to
  `cafe.github.com`, set off by the feature (github-and-sentry-access
  *Reaching the broker*, *Redirects*).
- gh never refuses up front: it sends the phantom and passes GitHub's
  error on.

git (git-gateway, *The gateway*):

- Precedence holds: `http.proxy` beats `HTTPS_PROXY`; command-scope
  URL-scoped settings beat a dotfile's plain or equal ones; a more
  specific user `http.<url>.proxy` wins.
- New: `GIT_SSL_CAINFO` env beats every config scope; a `NO_PROXY`
  covering `github.com` bypasses the per-URL proxy (fails closed: the
  phantom is rejected upstream). The boot check now covers both.
- `--get-urlmatch` needs each remote's real URL, doesn't reflect env
  overrides; `--show-scope` prints `unknown` on git 2.39.
- "A dotfile's `sslCAInfo` replaces the system one": not on Debian's
  libcurl (its compiled-in CA path stays; `sslCAPath` replaces it).
- git-lfs honors the URL-scoped proxy, CA and helper; object transfers
  go direct to storage hosts; batch actions carry `RemoteAuth` and AWS
  signature headers: the batch rewrite is needed (*LFS*).
- The helper sees protocol and host only; git sends `store` after
  success, `erase` after failure; without the reset a user `store`
  helper saves the phantom; gh's `-c` helper overrides the gateway's
  (same phantom). Push via receive-pack with the Basic swap works.

sentry-cli in base-URL mode (github-and-sentry-access, *sentry-cli, the base-URL path*):

- Plain-http `SENTRY_URL`, no CA, no proxy: holds on both versions.
- "≥ 2.30 posts to an absolute URL": the gate is the server's
  (User-Agent in `ChunkUploadEndpoint.get`); every client posts to any
  absolute URL with the token, and self-hosted options force absolute
  for all, so `rewrite` applies whatever the version. With it, uploads
  complete end to end on both.
- New `rewrite`: 2.x `organizations list` follows
  `/api/0/users/me/regions/`'s absolute region URLs.
- 3.x pairs URL and token by source: the `.sentryclirc` template needs
  `[defaults] url`; dropping `SENTRY_URL` while passing a token sends it
  to sentry.io.
- Phantom: an unstructured `sntrys_…` (or one embedding the loopback
  URL); a structured copy of the real token goes to sentry.io.
- Format warnings: 3.x for `--auth-token` only, 2.29 for env and rc
  too; both redact the header in logs, 2.29 logs the `--auth-token`
  argv.

zidane (agent-credentials):

- Base-URL mode for Anthropic: every model call reached the mock. The key
  goes as `Authorization: Bearer`, never `x-api-key` (*API key*; here,
  *Phantoms*).
- Bun trusted the CA from the system bundle alone (here, *The member
  CA*).
- Base-URL env: Anthropic, xAI (`PI_XAI_BASE_URL`, `XAI_BASE_URL`),
  Bedrock (untested), `LOCAL_LLM_BASE_URL`; OpenAI Codex is hard-coded
  to `chatgpt.com/backend-api`, OpenRouter, Gemini and Cerebras take no
  env: intercept mode (*Rollout* step 6).
- OpenAI phantom: an opaque key fails client-side; an unsigned JWT with
  `chatgpt_account_id` passes (*Phantom shape*, open questions).
- Other egress: the npm update check (`ZIDANE_NO_UPDATE=1`); the bare TUI
  probes local model ports on the container's loopback.
- A fresh config dir opens the setup wizard even with
  `ANTHROPIC_API_KEY` set, which saves keys to `credentials.json`:
  *Rollout* step 1 sets `ZIDANE_NO_ONBOARDING=1`. Likely a zidane bug,
  not a plan change: `--json`/`--stream-json` without a schema hang in
  the wizard even then.

All clients negotiated HTTP/2 with the proxy (*Open questions*).

## Rollout

1. Phantoms on the instance, the `HTTP_PROXY` cap and channel end to end,
   base-URL mode, the broker with static rules from `credentials.toml`,
   `devsandbox login` by paste into the store with the claim bound,
   the helper's broker file, profiles gating grants,
   `access.log`, `run`'s bind, `runArgs` and host-class checks, broker
   ports refused by `forwards.*`; `ask` is deny and `presence` passes until step 4 (git-gateway
   step 2 the same). First user: sentry-cli
   ([github-and-sentry-access](github-and-sentry-access.md)). New
   dependencies: `rustls` with `ring` (shared with
   [mtls-links](../active/mtls-links.md)), `httparse` for request and
   response heads, `rustls-native-certs` and `flate2` for the upstream
   client (`broker::upstream`, over rustls and the broker's own parsers
   rather than `ureq`, whose proxy path tunnels by name and whose
   response headers come back as a map). The `runArgs` refusal waits for
   `runArgs` to reach the runtime (parsed and ignored today, so nothing
   to refuse). The config-root bind refusal ships here: the live
   config's `sandbox.devsandboxes` drops its read-write
   `.devsandboxes` folder and the dispatcher run from it, which is out
   of use.
   Built: all of it but the `runArgs` refusal. Deferred, each a
   [status](../../status.md#credentials) limitation: a claim field marking
   token and registration endpoints, stripping token-shaped response
   headers (only the injected value is masked).
2. `devsandbox login`'s device flow and browser OAuth, `access ls|revoke`.
   Built: both logins (`login --method`, `--client-id`), the store's
   token record ([login](../../architecture/credentials/login.md)),
   renewal behind the phantom with the 401 replay and the `check` route
   marking a credential broken ([broker](../../architecture/credentials/broker.md)),
   `access ls|revoke`. Approvers aren't notified of a broken credential
   until step 4b.
   No claim `scope` for them yet (GitHub Apps take none); one would join
   the pinned `login` entry and so the claim's version.
3. The member CA (`rcgen` for leaves), intercept mode, trust installed
   at create.
   Built: the CA ([ca](../../architecture/credentials/ca.md)), the
   helper's proxy ports, the broker terminating TLS
   ([broker](../../architecture/credentials/broker.md#intercept-mode)),
   and `run`'s wiring: the shared proxy port, its env, the CA installed
   at create, reinstalled at `start` and into running instances when a
   `run` reissues it
   ([images and features](../../architecture/instances/images-and-features.md#credential-claims)).
   Two intercept claims of one upstream in a sandbox are refused. The
   Mozilla set for an image without a bundle comes from
   `webpki-root-certs` (`webpki-roots` has trust anchors, not whole
   certificates). Hosts a claim's `git` field names stay off the shared
   port: git-gateway step 1 gave them git's own.
4. Permission requests: the hold, remembered answers, API, CLI,
   dashboard modal and desktop popup, `devsbd access wait`, `presence`
   on REST routes and GraphQL mutations. A request's id is `R-` and 12
   uppercase base32 characters (no credential name has an uppercase
   letter, so `access approve|deny|revoke` tell the two apart; unguessable
   to another instance). *Always* answers are rules on the credential in
   `credentials.toml` (`[[<credential>.rules]]`), hand-editable beside
   `max` and `profiles`; *this instance* and deny answers are in
   `access.json`. Asks open when a daemon drains are lost with the held
   call (*Open questions*, handoff).
   Built: all of it, for REST routes and GraphQL mutations
   ([broker](../../architecture/credentials/broker.md#permission-requests)):
   the hold and `asks::Registry` (joins, the caps, late `once` grants),
   kept answers in `access.json` and rules in `credentials.toml`, the
   `access.*` methods ([API](../../reference/api.md#access)), `access
   pending|approve|deny|revoke <request>`
   ([credentials CLI](../../reference/credentials-cli.md#permission-requests)),
   the dashboard modal
   ([dashboard](../../architecture/dashboard/tabs-and-actions.md#permission-requests)),
   the popup, `devsbd access wait`, and `presence`
   ([broker](../../architecture/credentials/broker.md#presence)): REST
   path and body targets and GraphQL inputs, a release id and a ref's node
   id resolved by the home, a release asked only when it publishes, one
   open presence request per instance. A held call takes a broker handler
   slot of its bridge, an `access wait` a control one. Requests surviving a
   drain: built ([drain-handoff](drain-handoff.md) step 1). Deferred, a
   [status](../../status.md#credentials) limitation: presence on pushes (4b).
4b. `presence` on git pushes (the receive-pack commands, with
   git-gateway step 2's parsing), `approvers` (a headless home's asks
   answered from a laptop, with step 5's links), a sandbox's config edit
   confirmed on the host (with agent-credentials).
5. `CRED` over links and routes; claims signed by the instance's host;
   homes in the membership log. Until then each host is its own
   credentials' home; once the log names one, the other hosts' copies go
   unused (marked in `access ls`) until revoked.
6. Signed policy.
7. Delegation (github-and-sentry-access step 4 its first user).

## Open questions

- Handoff and restart: a drain drops the bridges within `DRAIN_TIMEOUT`
  (5 s) so a successor never overlaps them, which cuts open broker
  streams (a model's SSE, a long push, a held ask). Let a draining daemon
  keep its bridges for open broker streams (bounded) while new ones go to
  the successor's, newest bridge first, and re-attach pending asks from
  `access.json`? In the container, an upgrade's helper takeover (`Quit`,
  up to 3 s) drops every proxied connection, claimed or not, and refuses
  new ones meanwhile: hand the listeners to the successor over
  `devsbd.ctl` (`SCM_RIGHTS`) and let the old daemon finish open
  connections, bounded, or run the proxy as its own process?
- HTTP/2 upstream (gRPC-ish APIs) and WebSockets through intercept mode.
  The tools that offer h2 fall back to the broker's `http/1.1`-only ALPN
  (gh end to end, a client offering both in the broker's
  tests); an h2-only client fails the handshake.
- The file store at rest: plain 0600 like `member.key`, or sealed with
  `systemd-creds` / a TPM where there is one?
- One home per credential name fleet-wide: two members can't keep
  separate accounts for one tool (a personal Sentry on the laptop, a work
  one on the box). Let `login` pick the credential name the claim binds
  to (also github-and-sentry-access's GHES question)?
- Windows hosts: the broker lives in `serve`, unix-only like the relay.
