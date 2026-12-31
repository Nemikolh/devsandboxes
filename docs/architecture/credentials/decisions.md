# Credentials decisions

The rules that shape the credentials: how a sandbox reaches the broker
and who it is there, what it doesn't guard, why claims ship in feature metadata, why git keeps
its remotes' URLs; how a broad GitHub token is granted
and how the broker fences what any GitHub credential can read, how a
claim's auth hosts and unscoped routes are refused, why provider claims
ship in devsandbox, which built-ins every sandbox gets with no feature,
how a sandbox's own login is brokered, why a placed
sandbox's home is the member that placed it, where its logins run,
which of its calls that member decides, how
permission requests outlive their daemon, what a request's popup may
answer, where a secret is stored,
which WebSockets the broker switches, how a push's refs are asked
and refused, which calls carrying no phantom are injected, which
names are devsandbox's own, how a vendor's several OAuth servers map
to kinds, why an OAuth server shared beyond one MCP server is left
alone, how a login with no client registers one, and why a login
checks its pinned endpoints rather than discovering them, each with
why and what was rejected.

The aim: for a developer working locally, a supply-chain attack in a
sandbox can't destroy them. Some leakage and bounded damage are
accepted: a public read out of the fence, a push to a branch in it, a
client that ignores the proxy env reaching the internet with nothing
redeemable. DX comes first: every restriction has an escape hatch (a
config grant, `ask`, an `always` answer, the user's own key passing
uninjected, a feature left out), and a warning beats a refusal where
the damage is bounded.

## The bridge is the identity

A sandbox reaches the broker only over its instance's bridge, as
`HTTP_PROXY` streams from the helper's loopback listeners (a port per
upstream in base-URL mode, a proxy port in intercept mode), and the
bridge that carried a stream is the caller: nothing the container sends
changes it. TLS ends on the instance's host, under that member's CA,
whose key never leaves it.

- Why: the bridge can't be forged from inside the container and works on
  every runtime, so nothing in the sandbox is worth stealing for
  identity. A port per upstream needs nothing from the tool, which sends
  the loopback's host and may drop a base URL's path.
- Rejected: ending TLS in the container (the helper would hold a CA
  key); on the credential's home when it's another member (every
  handshake would cross the fleet); a container → host `RPC` (a new
  transport for byte streams the mux already carries); a `tools`
  service container (identity by network membership: any container on
  the network is anyone); a client certificate per instance (its key in
  the sandbox); identity by IP (spoofable, gone with host networking);
  routing base-URL calls by a path prefix (tools drop a base URL's path)
  or by `Host` (tools send the loopback's).
- Code: `broker::serve::Service`, `devsbd::broker`,
  `credentials::ca::MemberCa`, `credentials::instance::PORTS`

## A password is the identity on the host

An instance with no container has no bridge. Its connections reach one
loopback port of the daemon, and a proxy password made for the instance
says which it is. Mechanism: [host.md](host.md#the-listener).

- Why: every user of the host can connect to loopback, so arriving there
  proves nothing. The password sits in the instance's env and on its record,
  where the phantoms already are, and with it the caller is known before any
  call is read: `bare` routes work as in a container. git, curl and Claude
  Code all take one from a proxy URL.
- Its limit: another process of the same user can read it, as it can read
  the credential itself, unless it is in
  [the OS's sandbox](../instances/os-sandbox.md), which hides both. It tells
  instances and users apart; it guards nothing from the user's own processes
  outside one.
- Rejected: a port per instance (anyone may connect, so it names nobody);
  the phantom alone (`bare` routes carry none); the peer's process looked
  up from its socket (racy, differs per OS); a listener held by the `exec`
  process (a tmux started in it outlives it, and would lose all its https).
- **Only the claim's own hosts are intercepted for the general proxy**, and
  `github.com` only for git, in the fenced repos. Rejected: all of
  `github.com`. Tools that don't read our CA variables would fail TLS, and
  the user's other repos would lose the logins they have.
- **A tool is wired only when it is there.** `gh` and Codex are looked up on
  the `PATH` the program gets. Rejected: wiring them always, which would send
  GitHub's and OpenAI's hosts through the broker, and fail the tools that
  don't take our CA, in instances that use neither.
- **A login file goes in a config dir of the instance's own**, never the
  user's. Rejected: a phantom in the real home, where it would replace a real
  login, for every shell outside too; copying the user's config beside it,
  which can hold keys and commands to run. A tool that has no variable for
  its config dir isn't wired.
- **The member CA goes in files that variables name.** Rejected: the login
  keychain, where every app of the user would trust it. What reads only the
  keychain can't be wired.
- **On macOS, `gh` is checked for the Go it was built with** before it is
  wired: before 1.27 Go ignores `SSL_CERT_FILE` there, and `gh` would lose the
  login it has for one that fails every call. Rejected: `gh`'s own version
  (packagers build one release with different Gos); trying a call (slow, and
  needs the network); wiring one that can't be read (a shim says nothing of
  what it starts).
- **A login that can't be wired never fails an `exec`**, with a line at
  most: a shell on one's own host has to open. The user's own login stands
  there instead, unless the OS's sandbox hides it.
- Code: `serve::host_logins`, `credentials::host_logins::Route`,
  `credentials::instance::Intercept::secret`, `run::host_logins::Tools`,
  `run::codex_home`, `run::go_build`

## Credentials, not the network

The broker keeps credentials out of sandboxes; it doesn't isolate them.
A tool that ignores the proxy env, or a `CONNECT` to a host no claim
binds, reaches the network from the container directly
([in-container](../helper/in-container.md#proxy-ports)), with nothing
redeemable to send. A sandbox that is the host is outside the guarantee:
one with the runtime socket bound or running `privileged` can read the
host's files and use any instance's bridge, and one with the host's
display or session sockets bound (`/tmp/.X11-unix`, Wayland, the D-Bus
session bus, `$XDG_RUNTIME_DIR`) can drive the desktop and answer any
instance's asks; `run` warns when such a sandbox runs on a host that
brokers a credential
([mounts and state](../instances/mounts-and-state.md#what-no-bind-may-reach)).

- Why: making egress lists binding needs an internal network, which
  breaks every tool that expects the internet; the credential is what a
  supply-chain attack would take and keep, so that is what never enters.
- Rejected: refusing claims in a host-class sandbox (docker-in-docker
  and desktop sandboxes are the user's call, so a warning); counting a
  bypass of the proxy as a refusal (the broker never sees it).
- Code: `commands::run::binds::warnings`, `devsbd::broker`

## Claims in feature metadata

What a tool needs from a credential is the claim its feature ships
([claims](claims.md)), data devsandbox interprets; devsandbox owns the
mechanism and ships only the built-in claims
([Built-in provider claims](#built-in-provider-claims)). The home binds
the secret to a claim's pinned part, versioned by that part's hash.

- Why: a feature ships with its tool, so a new tool needs no devsandbox
  release, and the home approving a copy keeps a feature's later tag from
  pointing the token elsewhere. The hash, because a local feature has no
  digest, the feature cache keeps none, and a tool release that leaves
  the claim alone must not ask again.
- Rejected: devsandbox's own table of known tools (every tool a
  devsandbox release); a CLI shim with an argv policy (misses git, SDKs
  and `gh api`); the feature artifact's digest as the version; gh
  extensions, `gh copilot` and `gh codespace` under gh's claim (other
  upstreams, outside it); any MCP server's token at home by its URL (a
  login on the home naming the URL, a phantom bearer, the server's host
  intercepted; a brokered MCP login from the sandbox; per-tool scopes):
  one claim per kind allows one server per instance, and a claim whose
  upstreams come from a login, not its pinned JSON, is a rework of the
  claim contract, so MCP servers come as built-in claims, one per
  server ([The `mcp:` namespace](#the-mcp-namespace),
  [mcp-servers](../../plans/active/mcp-servers.md)); the agents' side in devsandbox (client code reading the refusal
  object, a skill teaching it, never asking for a secret): the
  refusal's reason and `do`, in the tool's own error shape, already say
  what to do, and agent features ship their own skills.
- Parked: GitHub Enterprise, self-hosted Sentry and non-GitHub git
  hosts (a home-side `upstreams` override, a claim per host), with
  config-supplied upstreams
  ([npm-registry](../../plans/active/npm-registry.md) step 11;
  [status](../../status.md#parked)).
- Code: `credentials::claim::parse`, `credentials::claim::Claim::version`,
  `features::FeatureMetadata::credentials`

## Remotes keep their URLs

Under a git-host claim git reaches `github.com` through the broker's
intercept on a proxy port of its own ([git](git.md#gits-proxy-port)); the
claim's `git` field rewrites only the ssh forms to `https://github.com/`,
so a remote's URL stays a `github.com` one.

- Why: gh finds its repo in `git remote -v`, which applies `insteadOf`,
  and drops remotes on hosts it doesn't know, so a loopback URL would
  break every gh command that reads its repo from the working directory.
  `github.com` stays off the shared proxy port, so release downloads and
  browsers never meet the member CA.
- Rejected: `insteadOf` to the broker's loopback (`git remote -v` shows
  it, gh finds no repo).
- Code: `credentials::git::entries`, `credentials::instance::Intercept::git`

## Broad tokens

A GitHub credential reaches every repo the account can only when the
claim offers a broad login and the user opts in with `devsandbox login
--broad`. The claim's `tokens.broad` lists the prefixes accepted only
from such a credential (disjoint from `accept`), and a `broad` login
carries its own `scope` and gh's public client id; devsandbox ships no
client id of its own. Broadness is the credential's, fixed at its first
login: `--broad` on an existing narrow credential, or a plain login on a
broad one, is refused, so changing it is a file edit like `profiles` or
`orgs`. Narrow logins (a fine-grained PAT, an app user token) stay the
default, and `--broad` on a TTY confirms the reach first.

- Why: in orgs that forbid installing a GitHub App, gh's OAuth login is
  the only credential a user can get, and its `gho_` token is account-wide
  by nature; making that reach an explicit, named opt-in keeps the narrow
  paths from silently widening.
- Rejected: accepting a broad token on any login: the account-wide reach
  would be invisible; a per-feature broad flag: a feature can't be allowed
  to widen what the home accepts, so the claim declares and the home opts
  in; baking gh's client id into devsandbox: it is the feature's, so it
  lives in the claim; `git.push.workflows` (installation tokens minted
  without `workflows`): it binds only under the parked installation
  tokens, and under a PAT GitHub's own permission decides; lending the
  fence's installation token to out-of-fence reads, with them.
- Parked ([status](../../status.md#parked)): GitHub App installation
  tokens and `login github --app` (`repository_ids` and `permissions`
  narrowed per instance, two installations, the manifest flow), and
  with them delegation, a minted token handed to a worker: most users
  can't install an app in their orgs, and a fine-grained PAT plus the
  broker's fence keeps gh small.
- Code: `credentials::claim::Tokens::broad`, `credentials::tokens::check_accepted`,
  `credentials::home::Entry::broad`, `commands::login::choose`

## Fenced GitHub reads

No object of a non-public repository outside an instance's fence reaches
the sandbox, whatever the credential; the broker enforces this on the
answer, not on the request. A query can enter at any repo and traverse
anywhere, so where a request enters can't bound it. GraphQL answers are
pruned against the fence's pinned repository ids; REST lists and every
REST answer are scrubbed the same way, a pruned object becoming `null`
with no `errors` entry so cross-repo tools keep working. A search, whose
counts and pages would still count pruned items, goes with the credential
only when every `repo:` names a fence entry (a plain conjunction, nothing
the broker can't tokenize as GitHub does); any other issue, repository or
commit search goes with the credential and `is:public` appended; a code
search goes credentialed only when every repo is a fence entry or public;
anything else goes without the credential, and an unscoped GraphQL
`search` is refused.

- Why: a broad credential (or a fine-grained PAT reaching past the fence)
  otherwise lets a sandbox read, and even just count, every private repo
  the account can; fine-grained PATs and the home's own GitHub App aren't
  available in every org, so the broker fences reads itself.
- Rejected: fencing on the request's entry point: a traversal reaches
  other repos regardless, so only the answer can be bounded; zeroing
  search counts: it can't hide the `Link` header nor the 422 that reveals
  a named private repo, so a scoped search keeps its counts and the rest
  loses the credential; anonymous public search for everything: it throws
  away the credential's own public rate limit and its fence repos
  needlessly; a dispatcher reaching its children's fences: the config
  names the repos (`access.github.repos`), and an automatic union would
  widen silently.
- Code: `broker::github::Fence::pinned_ids`, `broker::github::prune::prune`,
  `broker::github::scrub::scrub`, `broker::github::search::decide`

## Auth hosts fail closed

A claim's upstream marked `auth` (only on an `intercept` claim, never
one of its `git.hosts`) is intercepted like its other upstreams and
refused every request, phantom or not: no body is read, and policy
refuses before the strict path and the phantom's slot, checking only
for another claim's or instance's phantom (a `leak`, still refused the
same way). The refusal is a `400` in OAuth's error shape,
`unauthorized_client` with the reason in `error_description`, whatever
the claim's `refusal` (the serve loop's own refusals there too), and
names `devsandbox login <kind>`: logging in happens on the home; a
claim pinning `browserRefused` names its hint instead, the login that
works from the sandbox ([Device login only from a
sandbox](#device-login-only-from-a-sandbox)). The
marker is pinned, so dropping it is a new version to approve, and an
upstream marker a build doesn't know fails the claim's canonical form
rather than being dropped. Two exceptions. The routes an auth
upstream's pinned `pass` names, each a `GET` or `HEAD` of one literal
path: a request to one with no query and no body is forwarded
uninjected when no slot holds the claim's phantom, a `leak` when one
does; with a query or a body it is refused like the rest. And the
brokered routes: a `POST` with no query to the claim's pinned
`brokered.token`, which the broker exchanges itself as an
`authorization_code` grant whose verifier names a flow the host
recorded (a device login's: whose phantom code a poll issued), or
answers itself as a `refresh_token` grant carrying the instance's
refresh phantom, never forwarded; and one to its pinned
`brokered.device` user-code or poll endpoint, which the broker makes
itself with the real handle behind the instance's phantom one
([Brokered login](#brokered-login)); any other grant there, a refresh
with any other token, or a poll with any other handle, is refused the
same way.

The rule reaches an upstream not marked `auth` through its pinned
`authRoutes` (built-ins only), on a host the claim shares with its
resource routes or on an authorization server's own host (Stripe's
`access.stripe.com`), where the claim holds its auth routes and, as on
every upstream, its resource routes, the contract having no
host-qualified route: a call on one is decided before the strict path
and the phantom's slot, refused the same way while a credential is granted to the instance (a placed
one's claim `granted`) or while that can't be told (the home or config
unreadable, a `503`; several credentials granted, a `400`), and
forwarded uninjected,
as it came, with none granted. The claim's own phantom there is a
`leak` whatever the grant, as are other claims' and instances'. The
protected-resource and authorization-server metadata `GET`s are no
auth routes and pass as any phantom-less call. Two auth routes the
broker answers itself, granted or not, after those leaks, on a claim
whose client is registered per login, never forwarded ([Brokered
login](#brokered-login)): a `POST` to the claim's pinned
`brokered.register`; and a `POST` to its pinned `brokered.token`,
exchanged or refreshed as on an auth host for the instance's phantom
client, any other grant there refused. An agent's logout is refused
too, granted or not, never forwarded: an RFC 7009 revocation body on
`brokered.token`, and any `POST` to a separate `brokered.revoke`, are a
`400` `unsupported_token_type` naming where to revoke the host's login
and `devsandbox access revoke`.
Either with a query is refused whatever the grant, as on an auth host:
route matching ignores the query, so without this a `?` would carry
such a call past the broker to the server while no credential is
granted.

- Why: a token exchange carries no phantom in an inject slot, so before
  this it went upstream uninjected, and a code redeemed there put a real
  token in the sandbox. Refusing the host, not a list of its routes,
  holds when an endpoint moves or a new grant type appears. `400` with
  an error code is what RFC 6749 §5.2 has a token endpoint answer, so an
  OAuth client prints `error_description` instead of failing on a body
  it can't read; `unauthorized_client` says the grant isn't open to this
  client rather than that its code or credentials were bad. `pass`
  exists for a client's connectivity probe: Claude Code's first start
  needs a `200` from `platform.claude.com/v1/oauth/hello` or exits; a
  bodiless read of a fixed path carries no grant. The exchange is the
  one grant the broker can make safe by forwarding: the code is bound to
  the host's verifier and the tokens come back to the home, not the
  sandbox. A refresh is safe only unforwarded: the sandbox holds a
  phantom, the home the real token. A device login's calls are safe
  forwarded because the broker rewrites both ways: the sandbox only
  ever holds phantom handles, codes and verifiers. A revoke from the
  sandbox has no such pair and stays closed, as does whatever a provider
  adds.
- Why auth routes: Linear, Notion, Sentry, Cloudflare, Intercom, PayPal
  and other MCP servers serve their authorize, token and registration
  endpoints on the MCP host itself, so marking the host `auth` would
  refuse the resource routes too. While
  a credential is granted, the host login is the one the user chose,
  and a code redeemed from the sandbox would put a second, real token
  there. With none granted nothing is brokered on that host, so
  forwarding keeps what holds without devsandbox: the client's own
  login. This doesn't reopen what *Deny by default* rejected (refusing
  phantom-less calls blocks the user's own key on a shared host): only
  built-in claims carry `authRoutes`, the routes pinned in devsandbox's
  own claim for hosts whose login devsandbox brokers, and only while a
  credential is granted.
- Why auth routes, not `auth`, on an authorization server's own host
  (Stripe's MCP server logs in on `access.stripe.com/mcp/oauth2/`): an
  `auth` host refuses every request but its `pass` probes and a pinned
  client's token and device endpoints, so the agent's registration,
  which the broker answers only on an auth route, would be refused and
  the captured login with it, as would the authorize route's
  pass-through while no credential is granted; and the rest of the
  host is the server's: beyond those MCP routes the claim holds only
  its resource routes there, which every upstream shares (Stripe's
  `POST /` and `GET /`, a `404` there), a phantom on any other route
  denied by the claim's `other: deny` and a phantom-less call forwarded
  as it came.
- Why the registration: answering it hands out no credential, only a
  phantom client id the broker alone can redeem, so it needs no grant;
  forwarded, it would register the agent's own client at the server,
  whose login then goes around the host.
- Why the token route whatever the grant: the agent holding phantoms
  must reach the broker's refresh answer while the credential is
  granted, and its login there is the second way to log in, replacing
  the credential only once the home confirms it, as on an auth host.
  The code it carries is bound to the host's verifier, so nothing is
  redeemable from the sandbox either way.
- Why refuse a logout (Linear, Notion, Sentry, Cloudflare, Intercom and
  PayPal serve RFC 7009 on their token endpoint, Stripe on a
  revocation endpoint of its own):
  forwarded, a phantom's revocation means nothing upstream and a real
  token's would revoke the login every sandbox shares; answered `200`
  (RFC 7009's answer to any token it doesn't know), the agent would
  believe the host's login gone while it still works for every agent.
  The refusal says where it is revoked instead; most clients drop their
  local token on any revocation error. `unsupported_token_type` is RFC
  7009 §2.2.1's code for a token the server doesn't revoke, a final answer
  a client doesn't retry (`invalid_request` would say the request is
  malformed). Refused with none granted too: then the agent's token is a
  phantom with no grant behind it, or its own from before the claim's
  brokering, which it still drops locally; a register, authorize and
  exchange are no revocation, so its own login runs as before. The body
  on `brokered.token` is read before policy so the refusal is the same
  whatever the home holds (a credential not granted, no phantom client
  yet, an unreadable home), never a login's refusal; a separate
  `brokered.revoke` is refused on its route alone, since nothing but a
  revocation is sent there.
- Rejected: forwarding phantom-less auth requests as uninjected ones are
  (the sandbox would hold redeemable tokens); refusing in the claim's own
  shape (an Anthropic or JSON error from a token endpoint is one no OAuth
  client reads); `403` (§5.2 answers `400`, or `401` for a client that
  failed to authenticate, never `403`); an `auth` marker on `base-url`
  claims (their listeners stand for one API each; a login host there is
  a mode the claim doesn't have); an `auth` git host (git's proxy port
  intercepts only git, so the host's other requests would be tunnelled
  past the refusal); for the probe, a synthetic `200` from the broker
  (it would hide a real outage from the client) or pre-seeding the
  client's onboarding state so it skips the probe (fragile: a release
  moves the state; devsandbox seeds no client's state, though an agent
  feature owning its client may, the risk then the feature's); `pass`
  routes with a `{var}`, a query, a body or a
  phantom (each could carry a grant); auth routes on a feature's claim
  (a feature could refuse the user's own login on any host it names);
  forwarding an auth route while the home can't be read (an unreadable
  file would open a login the grant closes); an auth route with a query
  constraint (a call dropping or repeating the parameter would miss it
  and go uninjected); marking an authorization server's own host
  `auth` (the agent's registration refused, so no login captured, and
  a client registered per login has no auth routes to be pinned on); a
  marker for an auth-only upstream refusing its other routes (they
  aren't the claim's to refuse); host-qualified resource routes, so
  Stripe's `/` holds on `mcp.stripe.com` alone (a claim-contract change
  for a `404` on Stripe's own host,
  [status](../../status.md#known-limitations)).
- Code: `credentials::claim::Upstream::auth`, `credentials::claim::Upstream::pass`,
  `credentials::claim::Upstream::auth_routes`, `broker::policy::steps`,
  `broker::policy::is_auth_host`, `broker::policy::auth_host_refusal`,
  `broker::policy::auth_route`, `broker::policy::on_auth_route`, `broker::policy::registers`,
  `broker::policy::exchanges`, `broker::policy::brokered_route`,
  `broker::policy::Action::Exchange`, `broker::policy::Action::Register`,
  `broker::serve::Service::request`, `broker::exchange::check`, `credentials::claim::Brokered::endpoint`,
  `broker::refusal::Refusal::body`

## Deny by default

A claim's pinned `other` decides a route in none of its scopes: `ask`
(the default, and what an absent field means, so existing versions keep
their hash) asks for it as scope `other`; `deny` refuses it in the
claim's shape, HTTP routes and GraphQL operations alike. A repo-fenced
claim refuses such routes either way. A call with no phantom in an
inject slot is decided before scopes and still goes upstream
uninjected: a user's own key passes (a built-in's bare and replaced
calls are the exception, [Bare calls on a claim's resource routes](#bare-calls-on-a-claims-resource-routes),
and so are its auth routes while a credential is granted,
[Auth hosts fail closed](#auth-hosts-fail-closed)). A provider claim's `never` names
the routes on its model host that mint or hand out a credential
(`anthropic`'s `create_api_key`; `chatgpt`'s `switch-workspace-token`
and remote control enrollment): refused as `never` whatever the scope
table or `other` say; a revoke or token endpoint on an auth host is
refused there and needs no row.

- Why: a provider's API holds routes no agent should reach with a
  brokered credential (minting keys, switching workspaces), and new ones
  appear without notice; asking for each puts that call on the user, so
  a provider claim names what its client needs and denies the rest.
- Rejected: denying by default for every claim (the sentry and github
  claims rely on asking for routes their tables don't list yet);
  listing the rest in `never` (it can't name routes that don't exist
  yet); refusing phantom-less calls too (it would block the user's own
  key on a host they share with the broker); leak detection, token
  shapes looked for in answers the broker didn't rewrite and in the
  tools' token files (auth hosts fail closed, and `never` and deny by
  default keep minting routes shut; a scan of every answer costs every
  call for a backstop).
- Code: `credentials::claim::Other`, `broker::policy::steps`,
  `broker::policy::graphql_scopes`

## Built-in provider claims

Some claims ship in devsandbox, as data in the feature-claim format
(`credentials::builtin`), parsed by the same rules a feature's claim
takes (`claim::parse_builtin`) but with no wiring: one per model
provider (`anthropic`, `chatgpt`), which agent features wire, and one
per hosted MCP server and region (`mcp:linear`, `mcp:notion`,
`mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`,
`mcp:paypal`, `mcp:stripe`, `mcp:atlassian`), which `run` wires
itself ([Native claims](#native-claims)). Each is an intercept claim on the
provider's own hosts, every route its scope table doesn't name denied. A model provider's is OAuth only, its auth hosts refused but a
brokered login's code exchange; an MCP server's injects calls carrying
no token on its resource routes
([Bare calls on a claim's resource routes](#bare-calls-on-a-claims-resource-routes)),
its OAuth endpoints auth routes on that host (or on its authorization
server's own host, Stripe's), refused only while a credential is
granted. An OAuth server shared beyond the MCP server is no upstream,
so its claim holds no auth routes at all ([A shared OAuth server is
never intercepted](#a-shared-oauth-server-is-never-intercepted)).
Features
wire a built-in: `credentials.<builtin-kind>` with wiring fields only
(`phantom.env`, `phantom.files`, `ca`, each optional: a tool writing its
own token file after a brokered login needs no phantom wiring); any other field there is
refused, `git` and `baseUrl` included, and so is a feature's own claim
on a built-in's kind or host.
At `run` every wiring of one built-in joins its one claim: one claim,
many wirings, one phantom, a duplicate env var or file between wirings
refused naming both features. The phantom's prefix is pinned in the
built-in. Its version, only the one this devsandbox ships, is recorded
approved for the credential at `run` without a prompt; an instance pins the version it ran with. The broker
takes the home's recorded copy of that version, else the built-in this
devsandbox ships when the versions match; an instance pinned to a
version that is neither (it ran on an older devsandbox, no credential
resolved then) is refused, naming `devsandbox rebuild <instance>`,
which pins and records the shipped version.
One model login is code per provider: `openai-device` (`chatgpt`'s), OpenAI's
device login on the home, a built-in's only. It names only its sign-in
page; it runs the claim's `brokered.device`, `clientId`, `token` and
encodings, so the home and a sandbox's brokered login call the same
endpoints from one copy.

- Why: two agents in one sandbox (Claude Code and zidane) would both
  claim the provider's model host in intercept mode, which `run` refuses
  (one intercept claim per upstream); one claim per provider, owned by
  devsandbox, is the one both use. So with an MCP server, which every
  agent in a sandbox may call: one claim per server, its hosts, routes
  and endpoints pinned in devsandbox, not taken from a login. A built-in is the home's own code, so
  asking the user to approve it would be approving devsandbox itself.
  The recorded copy keeps an instance on what it ran with after an
  upgrade, as for any claim, without an approval nobody could refuse.
  The phantom's prefix is the claim's,
  so it can't differ between agents. `anthropic`'s, `sk-ant-oat01-dsbx_`,
  starts like a real OAuth access token on purpose: Claude Code takes a
  token as OAuth by its `sk-ant-oat` prefix. So a scan for token-shaped
  values (a leak detector, a pasted token's check) must exclude the
  phantom table first, or it flags every phantom. `chatgpt`'s,
  `dsbx_chatgpt_`, keeps to base64url's alphabet: a JWT phantom carries
  the plain phantom as its signature segment. OpenAI's device login
  isn't RFC 8628 (a handle polled in JSON, pending as a 403 or 404, a
  code and verifier the provider makes, exchanged with a fixed callback),
  so `device` can't describe it.
- Rejected: agent features owning provider claims (each would claim the
  same host, and each feature's copy would be one more version to
  approve); base-URL mode (any `ANTHROPIC_BASE_URL` off
  `api.anthropic.com` turns off Claude Code's first-party features,
  Remote Control among them, and its OAuth URLs can't be pointed
  elsewhere); a provider's login as code per tool beyond OpenAI's device
  login (a claim is data, so a release changing it changes its version);
  `openai-device` carrying its own endpoints and client id (a second
  copy of the brokered ones, free to drift from what the broker checks);
  OpenAI's browser login on the home (a fixed loopback port, not wanted
  while the device login covers it); pasting its access token on the
  home (it lasts hours and nothing renews it); a phantom per wiring (one
  credential would have several phantoms in one instance, and the prefix
  each tool needs would be the wiring's to pick); pinned fields in a
  wiring (a feature could then change what the home enforces); `git`
  in a wiring (its hosts leave the shared proxy port for every wiring of
  the claim, so one feature would tunnel another's traffic past the
  broker and have the git helper hand out the phantom; a built-in that
  needs git hosts names them in its pinned part);
  re-resolving an older pinned version to the shipped one (the instance
  would run on rules it wasn't created with); treating a built-in
  version drift as config drift (`commands::drift_decision` compares
  config and build hashes; a rebuild is the one path that re-pins);
  metering (budgets, a model allowlist per profile, over-budget asks,
  and with them the model routes' retryable `529` and a streaming scan
  of a model call's `model`): the damage is money, bounded by the
  provider's own limits and dashboard; ending a stream cut mid-answer
  with the provider's transient error event (a client already retries a
  cut stream).
- Parked ([status](../../status.md#parked)): devsandbox as an OIDC
  issuer, Anthropic's workload identity federation, an agent identity
  per process: no static secret at home, but nothing needs them yet.
- Code: `credentials::builtin::by_kind`, `src/credentials/builtin/anthropic.json`,
  `src/credentials/builtin/chatgpt.json`, `src/credentials/builtin/mcp-linear.json`,
  `src/credentials/builtin/mcp-notion.json`, `src/credentials/builtin/mcp-sentry.json`,
  `src/credentials/builtin/mcp-cloudflare.json`,
  `src/credentials/builtin/mcp-intercom.json`,
  `src/credentials/builtin/mcp-intercom-eu.json`,
  `src/credentials/builtin/mcp-paypal.json`,
  `src/credentials/builtin/mcp-stripe.json`,
  `src/credentials/builtin/mcp-atlassian.json`,
  `credentials::oauth::openai_device`,
  `credentials::claim::parse`, `credentials::instance::select`,
  `credentials::home::record_builtin`, `broker::policy::steps`,
  `broker::anthropic_claim`, `broker::chatgpt_claim`

## Native claims

devsandbox wires its own built-ins listed in `builtin::NATIVE` in every
sandbox `run` creates, credential or not, with no feature, unless
wiring them can't work or would change what the sandbox sets: a native
claim is a [built-in](#built-in-provider-claims) whose wiring is
devsandbox's own (`instance::NATIVE_WIRING`, a label no feature
reference can take), and a feature naming the kind joins it as any
built-in wiring does. A later `devsandbox login` reaches it with no
rebuild or `start`. While no feature wires the kind, `run` warns
nothing with no credential, and a broken credential (several granted,
`credentials.toml` unwritable, `access.<kind>.as` refused) is a
warning, the claim wired with none, never a failed run; a feature
wiring it fails the run as for any built-in.

`run` skips every native wiring at once (they share the intercept) on
the first of these that holds, and notes it once, naming the condition
and `access.<kind>.enabled`:

- hard, which `access.<kind>.enabled = true` doesn't pass: not unix or
  no embedded helper (nothing would serve the proxy port; silent, as it
  would be noted everywhere); a placed instance (not wired there yet);
  a `credentials.toml` that exists but can't be read or parsed, or no
  data dir to find it in (the broker fails closed on it, so the kind's
  auth routes would be refused where the sandbox's own login works
  today);
- soft, which `enabled = true` passes with a warning: a proxy or CA
  variable the wiring sets (`HTTPS_PROXY` and the other proxy
  variables, `NODE_USE_ENV_PROXY`, which makes Node read `HTTP_PROXY`,
  `instance::CA_VARS`) already set non-empty in the image `ENV`,
  `containerEnv` or `--env` (an empty one sets nothing to replace), or
  set at all in `remoteEnv` (every exec gets it over the wiring's, so
  it goes around the wiring), or a proxy the runtime injects (docker's
  client config `proxies` for the active daemon host, which docker's
  CLI turns into the container's proxy variables; the proxy variables
  podman passes from its own env by default). These
  hold only while nothing else gives the instance the proxy: with a
  feature's `intercept` claim or a cache host, the intercept env is set
  anyway and native wiring changes nothing more.

`enabled = false` keeps a kind off with no note.

- Why: an MCP server needs no feature, and its login comes later; the
  broker resolves the credential per call, so wiring without one costs
  nothing but routing the listed hosts through the broker. A sandbox
  that never uses the kind mustn't warn or fail over it, nor lose its
  own proxy, CA or login over it; a feature wiring the kind says the
  sandbox does use it.
- Rejected: a feature per server (every sandbox config edited, a
  feature release per server); wiring only once the home holds a
  credential (a `start` after each login); failing the run on a broken
  credential as for a feature's claim (the run may have nothing to do
  with the kind); wiring regardless of the conditions, which would
  silently replace a sandbox's own proxy or CA settings, or refuse its
  in-sandbox login behind an unreadable home.
- Code: `credentials::builtin::native`, `commands::run::native::skip`,
  `commands::run::native::wired`, `commands::run::claims::with_native`,
  `commands::run::claims::check_credentials_for`,
  `commands::run::claims::has_claims`, `credentials::instance::wiring_label`,
  `credentials::instance::InstanceClaim::native`

## Phantom files on per-instance mounts

A claim's phantom file is written outside every mount, or under a
mount that is the instance's own: a volume among `Instance.volumes`, or
a bind whose canonical source is one of `Instance.bind_dirs` (recorded
canonical; both named with `${devcontainerId}` / `${instance}`, made by
`run` for this instance, deleted by `rm`, and refused to every other
instance's mounts by the bind fence, `commands::run::binds::Fence`). The
innermost mount covering the path decides, targets and paths compared
normalized (`//` and `.` dropped); under any other mount the file is
skipped with a warning. What can't be placed counts as shared: a mount
spec that doesn't parse (by the target it names, else covering `/`), a
target or path with `..`.
A template may name the login variables (`{accessToken}`, `{idToken}`,
`{refreshToken}`, `{accountId}`, `{now}`), filled at `run` from the
home's record of the claim's credential with phantoms only: JWT
phantoms of the access token and of the kept id claims, the refresh
phantom, the id claim the claim's `brokered.accountId` names. Each is
JSON-escaped, so such a template must be JSON with each of them inside
a string. All but `{now}` are for a built-in claim's brokered login
only. `run` mints the refresh and id phantoms a file it will write
needs when the claim has none, recorded with the instance; a record
that can't fill the file leaves it unwritten. A brokered login in the
sandbox drops the claim's recorded files filled from a login.

- Why: the skip guarded logins shared through a mount; a per-instance
  mount holds only this instance's state, so its phantom there reaches
  no other instance and overwrites no real login (devsbd still leaves a
  file it didn't write alone). Agents keep their config dir on such a
  mount so a rebuild keeps their state. The login variables let a new
  instance start logged in (Codex's `auth.json` needs an id token, an
  account id and a refresh token, none of which the plain phantom is)
  instead of the tool logging in again and the home confirming a
  replace of the login it already holds. A refresh is answered only for
  the refresh phantom the instance records, so whoever hands the
  sandbox one records it first: `run` for the file it writes, the
  broker for a login's answer; kept across rebuilds, the file's refresh
  phantom is the one the broker answers. Minting only for a file that
  will be written leaves no phantom recorded that nothing holds.
  JSON-escaping inside a string, checked at parse, keeps a provider's
  claim value (an account id) from adding fields to the file. A
  feature's own claim gets no token variable: its wiring isn't
  approved, so it must not copy a token's header and claims into the
  container. After a login in the sandbox the tool holds its own file,
  of that login's account, and Codex's refresh never rewrites
  `account_id`; `start`, which writes the recorded file again, would
  put back the earlier account, so the record drops it and the next
  rebuild renders it from the new login.
- Rejected: env-only wiring (Codex and zidane read their tokens from
  files); writing under any mount (a shared one hands the phantom to
  every instance mounting it, and clobbers a real login there); matching
  a bind source by prefix (a per-instance dir's parent is shared) or by
  the path as given (a recorded dir swapped for a symlink would be
  trusted); a per-file `format` field for escaping (one more field, and
  a raw value outside a string would still be possible: requiring the
  string is the rule); hard-coding Codex's account claim (a provider is
  claim data, so `brokered.accountId` names it); writing the file with
  no usable login (no real token's claims to copy, and Codex offers its
  own login only while it has no `auth.json`); re-rendering at
  `start` (it would read the store at every start, heal and forward,
  and the JWT phantoms' `exp` from `run` costs Codex one refresh at
  most); swapping a re-login's markers into the recorded file (its
  account id and claims would still be the earlier login's);
  per-instance agent settings read from a read-only host file (agent
  features' call).
- Code: `credentials::instance::render_files`, `credentials::instance::Mount`,
  `commands::run::claims::mount_targets`, `credentials::instance::mint_file_phantoms`,
  `credentials::instance::InstanceClaim::drop_login_files`, `credentials::claim::JSON_VARS`,
  `commands::run::claims::held`

## Secrets in the file store

A credential's secret lives only in the home's file store, one 0600
file beside `member.key`, written as it is. `source` takes only `file`.

- Why: the store is on the host, beside `member.key`, which already
  holds the member's identity: that is the host's bar, and a store
  beside it meets it.
- Rejected: `source = "keyring"` (the macOS keyring) and external
  stores (`op://…`), refused at parse; sealing the file store
  (`systemd-creds`, a TPM): it's on the host, beside `member.key`, at
  the same bar.
- Code: `credentials::store::Store`, `credentials::home::Source`

## Secrets per profile

A credential holds a shared secret, under its bare name and reaching the
profiles in `profiles`, and any number of profile secrets, each keyed
`<credential>@<profile>`, reaching only that profile and shadowing the
shared one there. `@` is in neither the credential name grammar nor the
profile one, so the key parses totally and is what every per-secret
thing is keyed by: the store's record, the `Renewer`, expiry notices,
the GitHub and org fence caches, ask keys and `access.log`'s
`credential`. A secret's own state is per secret (its record,
`expires_at`, `broken`, the latter two in `[<name>.for.<profile>]` for a
profile secret, present exactly when the store holds its record, so
resolution reads only `credentials.toml`); the claim and the grant stay
on the credential, shared by its secrets (`kind`, `approved`, `pending`,
`rules`, `max`, `as`, `broad`, `orgs`). Resolution for an instance on
profile P: a named credential (`access.<kind>.credential`) gives its
`@P` secret if it has one, else its shared one when its `profiles`
grant P, else nothing; else the entries of the
kind holding an `@P` secret come first, then those whose `profiles`
grant P, two at one level refused; a profile-less instance only ever
resolves shared secrets. `access.<kind>.credential = "N@P"` is refused:
the config names a credential, the instance's profile picks its secret.
An *always* answer to a request on `N@P` is a rule on N limited to
profile P: the person approved that account, and a rule without a
profile would also let the sandbox's calls through on N's other secrets.
A login for profile P (a sandbox's brokered login) never touches a
secret another known profile uses: it replaces what P resolves to when
that is `N@P`, or a shared secret whose grant reaches P and that every
known profile but P its grant reaches shadows with its own `for`
secret, no profile-less instance using it (`profiles` unset); else it
adds a new `N@P` on the credential that resolved or on the credential
named `access.<kind>.credential` (else the kind) when it exists but
isn't granted to P; nothing of that name makes a new credential with
`profiles = ["P"]` and the shared secret. The known profiles are those
of the instances in `state.toml`, the ones picked for a sandbox before
(`State::last_profile`), those of this host's placements holding
claims, the credential's own `profiles` and `for` keys, and P, plus a
config's `[profiles.*]`: the instance's own for a sandbox's login (a
placed instance's login runs on its placer, so the placer's config;
none when it can't be read), the one `run` would find from here for
`devsandbox login` and `access revoke`, the run's for the upgrade note
(`credentials::home::Known`, `Known::of_host`,
`broker::policy::Sources::declared_profiles`). A config naming a
credential stays within its grant: naming picks among the credentials,
never widens one, so the profiles a shared secret reaches are exactly
those its `profiles` grant, the ones the known-profiles rule counts.
Rejected: a named credential's shared secret reaching any profile, past
`profiles`, since a P login judging "only P uses it" from the grant
would replace the secret instances on other profiles took through their
config, and no host can read every config to count them. A profile-less login replaces the resolved shared
secret. A refresh keeps renewing what P resolves to: the exchange
carries both targets, decided before the body says which grant it is.
On the CLI, `N@P` is the one spelling of a profile's secret, in
`login`, `access revoke` and every hint naming a secret (a hint naming
only a kind stays `devsandbox login <kind>`), and `devsandbox login
N@P` is a login for P by the same rules; `access revoke N@P` names the
same secret a login for P writes (`N@P` when N holds it, else N's
shared secret when no other known profile uses it, else refused).
`--shared` names the shared secret at login, as `--broad` names
a broad token. A bare `login N` with one known profile P logs in `N@P`
when N has it, else N's shared secret, a new credential getting
`profiles` unset so a profile added later inherits it. With several
known profiles it asks the profile on a terminal and is refused off
one.

- Why: two accounts of one kind (a work and a personal subscription)
  would otherwise need two credentials named by hand, and a sandbox's
  login on a profile could replace another profile's token. A profile
  secret of one credential beating another's shared grant (rather than
  both refused as ambiguous) is what makes a login for one profile land
  on that profile by itself. An existing `credentials.toml` means the
  same: every entry is a shared secret under its bare name. A login
  replacing a shared secret other profiles use would hand them the
  new account (a personal login replacing the work token). A
  single-profile host re-logs in place, its shared secret with
  `profiles` unset included, as does the hand-made pair per profile
  (the workaround before profile secrets): adding `N@P` there would
  leave the shared secret stale behind every re-login. The known
  profiles are the ones in use (here or placed elsewhere from here),
  used before or declared, not every profile there could ever be; the
  declared and earlier-picked ones count so a host whose instances of
  one profile were all removed still keeps that profile's shared
  account from another profile's login. A profile added later still
  inherits a shared secret with `profiles` unset, as unset always
  meant; a config naming the credential shares that secret past
  `profiles`, and the replace is asked as one; refusing
  the login when the kind's name exists ungranted left no way to add
  a second account from a sandbox.
- Rejected: auto-named credentials on a collision (`anthropic-personal`:
  the names multiply, each approves claim versions on its own, and a
  config can't name "the anthropic one" for every profile); profile
  secrets only, without the shared secret and `profiles` (one token
  reaching several profiles would need a login per profile, and every
  existing `credentials.toml` breaks for no gain); approvals per secret
  (a claim version is about the claim, not the account behind it);
  letting a login request's answer pick the profile (the instance's
  profile is the only one the person can check; any other would let a
  sandbox plant an account for profiles it isn't in).
- Code: `credentials::SecretKey`, `credentials::home::ProfileSecret`,
  `credentials::home::resolve`, `credentials::home::login_target`,
  `credentials::home::Known`,
  `commands::login::secret_profile`,
  `credentials::home::store_login`, `broker::policy::Exchange`,
  `credentials::store::Store::remove_credential`

## Revoking

Revoking goes per secret or per credential, the store first:
`devsandbox access revoke <credential>` removes its secrets (the shared
one and every profile's) from the store before its entry in
`credentials.toml`; `<credential>@<profile>` removes that secret's
record before its `for.<profile>` table, with what an answer on it
approved: the rules on the credential limited to that profile that a
request left (an *always* answer; a rule written by hand, with no
request id, stays) and the answers `access.json` keeps on that secret;
`<credential> --shared` removes the shared secret's record before
its expiry and broken marks, keeping the entry, its approvals, rules and
profile secrets. Each removes the store's records inside the update of
`credentials.toml`, under its lock, as `home::store_login` writes them,
so a login landing meanwhile can't leave a record without its table or
entry; a failed write of the file leaves an entry or table that serves
nothing, never a secret nobody lists. Claim versions are the
credential's, so `--version` takes the bare name only and `access
approve` refuses an `@`. A bare name on a credential holding several
secrets asks on a terminal, Cancel preselected, the whole credential or
one secret; off one, `--yes` revokes the whole credential and without
it the refusal names each secret's spelling. An OAuth token stays valid
at the provider until it expires: no claim declares a revocation
endpoint to call, so the revoke says so for every OAuth record it
removes. `access revoke <request id>` drops a kept answer or rule
without asking: the calls it covered are asked again, nothing is lost.
The daemon's `access.revoke` (the dashboard's Credentials tab) does
that one only and refuses anything but a request id.

- Why: a bare name keeps naming the whole credential, so a scripted
  `revoke N --yes` drops what it dropped before profile secrets; on a
  terminal the person most often means one account of two, and a pick
  with Cancel preselected keeps a reflex Enter from dropping both. A
  profile secret's approvals go with it: once it is revoked the profile
  falls back to the credential's shared secret, another account, which
  the person never approved those calls for.
- Rejected: a logout revoking the instance's phantoms locally (`rm`
  drops them); a bare name meaning the shared secret once profile
  secrets exist (a script's `revoke N --yes` would leave them behind);
  claim versions per secret (approvals are the credential's).
  Revoking a credential, a secret or an approved claim version over the
  API (`access.claimDecide` drops a pending one): what goes
  (the instances losing it, where they fall back) is shown and confirmed
  on the CLI's terminal; a request's answer loses nothing.
- Code: `commands::access::revoke_at`, `commands::access::pick_revoke`,
  `commands::access::drop_secret`, `commands::access::revoke_credential`,
  `commands::access::revoke_answer_at`, `serve::api` `access_revoke`

## Login order

`devsandbox login` picks the claim first: a feature's (`--feature`), else
the built-in one `--kind` or the credential's name is, else the version
pending for the credential. It refuses a flag the claim can't take
(`--broad`, `--org`, a `--method` it doesn't list and the flags that
method refuses), then decides the secret (the profile, asked when a
bare name leaves several), since that picks the token page's text and
the browser a page opens in, so no profile is asked only to refuse a
flag after. It approves a feature's claim next, then asks for the
login method (a refused claim never asks; `--yes` approves, it
doesn't pick the method); a built-in claim has no approval step, no
review and no question, its version recorded approved with the secret
(`home::record_builtin`); the built-in is the one this devsandbox ships,
picked by `--kind`, else the existing credential's kind, else the name,
so a re-login after an upgrade records the shipped version. It then
checks the token and each `--org` slug
against the claim's routes (a slug the token can't reach would only ever
be refused upstream, and a home may be offline: an unreachable check
warns and stores unchecked), a pasted phantom refused first (a
built-in's distinctive prefix, an exact phantom of `state.toml`, or
exactly a minted phantom's shape: never a feature's prefix alone, which
mimics the real token's), and stores
the secret before the claim's approval is recorded: a claim approved
without a secret serves nothing. A broad entry's reach is agreed when it
is made, so a re-login doesn't ask again. The paste login's token page
makes a narrow token; a broad paste is a token at hand (`gh auth token`),
so it opens no page.

- Why: a built-in is devsandbox's own code, so a review of it would ask
  the user to approve devsandbox itself; what the user should know about
  the provider (how long its tokens last, what its terms allow) is the
  claim's `note`, shown before the paste or the device login.
- Rejected: asking to approve a built-in like a feature's claim (a
  question with one honest answer); the note as code per provider (it is
  the provider's data, kept in the claim's file); the note in the
  claim's version (a wording edit would move every instance's pinned
  version and force rebuilds, for text the broker never enforces);
  refusing a paste by a feature's phantom prefix or a stored phantom's
  head (a feature picks its prefix to look like the real token, so real
  Sentry `sntrys_` org tokens would be refused); `devsandbox login`
  running a provider's browser login on the home (the brokered login
  and a pasted token cover it).
- Code: `commands::login::login_at`, `credentials::instance::looks_like_phantom`

## Asks outlive their daemon

An open permission request and a late `once` grant are state, not
memory: the registry writes each to `asks.json` when it opens, is joined
or is granted, removes it when answered, taken or expired, and a
starting daemon loads them with their ids. A held call never moves
between processes: a draining daemon releases every held call with the
claim-shaped `pending` refusal and `Retry-After`, and every `access
wait` with `pending`; the client's retry opens a new connection, which
reaches the successor, which joins it to the request it loaded. Two
daemons share the file during a handoff, so the file decides, memory
caches: a late grant is taken only while it is still in the file, and a
draining registry opens no request, raises no popup and writes no join
(a join is released
against the id it holds, any other call refused `pending` with no id).
The file is written under the registry's lock, one fsync per open, join,
answer or grant, never per call that policy lets through: the writes
reach the file in the order the registry made them, which a snapshot
written after the lock would need a generation to keep. A failed write
is logged and the call goes on, leaving the file stale: a successor
misses an unsaved request (the retry opens a new one, with a new id),
lists an answered one again until it is answered again or expires, or
misses a grant (the retry is held and asks again); a grant whose
removal failed is not given. A login request is the exception: memory
only, never written, so a drain releases it and a successor never
lists it. The Inbox mirrors the registry (one ask thread per request),
but a draining daemon doesn't sync it: during a handoff the
successor's sync, from the file it loaded, is the one that counts; a
login request's thread closes `expired` at the successor's first sync.
The check is the daemon's drain flag, read under the Inbox's lock, so
only a sync already writing when the drain starts can land after it.

- Why: upgrades and restarts drain the daemon while agents wait on
  requests; an id the user was shown, and the answer they give it, must
  still mean something to the successor, and one round trip on a retry
  is cheap.
- Rejected: moving held calls to the successor: a blocked handler thread
  and its bridge stream are the old process's, not something a socket
  hand-off carries; keeping requests in memory only: every drain cut the
  open ones, `access wait` read `unknown`, and an approval given after
  the restart had nothing to land on; refusing a call whose write
  failed: the request and its answer still work on this daemon, only a
  restart loses them; writing login requests to the file too: a login
  request stands for real tokens held in the opener's memory, which a
  successor can't produce, and the file would hold what the request is
  about; syncing the Inbox from a draining registry too (two mirrors of
  one file would race, and the draining one's view goes stale first).
- Code: `broker::asks::Registry::load`, `broker::asks::Registry::drain`,
  `broker::asks::Registry::listing`,
  `credentials::open_asks`, `broker::serve::Service::hold`

## Brokered login

An authorize URL on a brokered claim's endpoint, opened by an instance
holding that claim, is rewritten (the host's `code_challenge`, the
claim's paste `redirectUri`) or refused, never opened as is. The rule
guards the client's own login: an authorize URL that isn't one the
client would make (a duplicate or missing parameter, another
`client_id`, a method other than `S256`, an implausible challenge, a
second callback key, a fragment, userinfo, plain `http`; on its host, a
path a browser would rewrite or a near-match of the authorize path) is
refused, never opened as is. It doesn't stop a sandbox that wants to
phish: `devsandbox login <kind>` stays the strict path. For a claim
whose client is registered per login, the URL must name the agent's
client, either the phantom client the broker issued to that instance's
claim or a client metadata document's URL (an `https` URL with a host
and a path, no query, fragment or userinfo, at most 512 printable ASCII
bytes, which needs no phantom client; any other `client_id` is
refused, the phantom client's included when none was issued yet),
with a loopback `http` `redirect_uri`; devsandbox's
own client is then registered from the host for that exact redirect
(a failed registration refuses the open, naming the server's error)
and put in the URL with the host's challenge and the claim's
`resource`, the agent's callback kept. The flow (instance, kind, the
sandbox's challenge, the host's verifier, and for a registered client
the agent's client, devsandbox's client id and secret, the redirect and
the resource) is kept in memory for 10
minutes, at most 4 per instance, and used once.

The exchange goes through the broker: a code exchange whose
`S256(code_verifier)` matches no flow of the instance is refused, never
forwarded; one that matches is sent with the host's verifier in place
of the sandbox's, every other field as sent. The tokens are held until
the home confirms the login (a login request showing the account the
provider named), stored before the tool is answered, and the tool gets
the token response with the instance's phantom for the access token, a
refresh phantom of its own for the refresh token and, for an id token
that is a JWT, an id phantom of its own (each minted then, kept on the
instance's claim, replaced at a re-login, never injected); a token that
is a JWT gets a JWT phantom ([JWT phantoms](#jwt-phantoms)) with the
real token's claims and `exp`, an id token that isn't is dropped. The
record keeps the id token's header and claims, not the token. A device
login (OpenAI's: a handle the client polls with, then a code and a
verifier the server makes) goes through the broker at each step: the
user-code answer's handle becomes a phantom, a poll carrying it is sent
with the real one, a successful poll's code and verifier become
phantoms (its challenge the phantom verifier's), and the exchange
carrying those is sent with the real ones; another instance's phantom
is a `leak` and any other value is refused, neither sent. That flow is
kept in memory for 16 minutes, its clock restarted when its code is
issued, at most 4 live per instance (a fifth refused before the
provider is asked), and its code used once; a failed device call is
answered with its status and at most the provider's plain `error`
code, and a policy refusal there is a `400`. A refresh grant is
answered by the broker, never forwarded: one in the claim's refresh
encoding (`refreshBody`, else `body`; a grant in the other encoding is
refused) carrying the claim's refresh phantom in this instance's record
(by its marker, [JWT phantoms](#jwt-phantoms)) gets the same refresh
phantom back, a plain access phantom as it is and a JWT one re-minted
from the current real token, an id phantom re-minted from the kept id
claims, and the real access token's remaining life, the home renewing
the real token first when it is due. The stored login renews in that
same refresh encoding, a renewal's JWT `id_token` replaces the kept
claims, and a JWT access token's record expires at the earlier of its
`exp` and `expires_in`. Another claim's or instance's phantom is a
`leak` as in an inject slot, and any other token, or a credential that
no longer holds a login of the claim (a pasted token, removed, its
renewal refused), is `invalid_grant` naming `devsandbox login` for the
secret a login from the instance would write (its login target, a new
credential's name when none resolves), while the refresh itself renews
the secret the instance resolves to. A target a login would be refused
for (another kind's) refuses the refresh the same way, before its body
is read. A provider's error is
rebuilt, its `invalid_grant` on a recorded flow explained (a link copied
by hand, or an expired code) in the answer, the log and a desktop
notice; a renewal's error reaches the sandbox with the record's real
tokens masked. A claim whose client is registered per login
(`brokered.register`) may have a phantom client the broker issues: an
agent's registration there is answered by the broker, never sent, with
a client id minted for the instance's claim, no secret, only loopback
`http` redirects and the code and refresh grants taken; it is kept on
the claim as a minted phantom (a second registration replacing it),
never injected, and in a slot it is a `leak`. Its code exchange must
name the agent's client and the loopback callback the flow recorded:
the broker sends it with devsandbox's client, its secret and the
flow's `resource` in, and stores the login with devsandbox's client,
secret and `resource`, as `devsandbox login` does; a client metadata
document's URL a stored login named is then remembered on the claim
(the latest 4), never as a phantom. Its refresh must name the phantom
client or a remembered URL, and is answered from any login whose
token URL is the claim's. A claim naming no account field (an MCP
server's) has its login request name the kind and instance instead.

- Why: opened as is, its localhost callback was forwarded into the
  container, which then held a code and the verifier to redeem it
  directly; the code is now bound to a verifier only the host holds.
  The paste callback, because the host's browser can't reach the
  sandbox's localhost and Claude Code takes a paste beside its callback.
  It guards the client's own flow, not a hostile one: a redirector or a
  look-alike host reaches the provider's authorize page with the
  sandbox's challenge, and a printed URL needs no opener. No flow, no
  exchange: a code from the attacker's own browser with its own PKCE
  pair is the one a sandbox could get stored. Confirmation before
  store, because the tokens decide whose account every instance of the
  profile uses. Store before answering, so a `once` given after the
  client gave up (Claude Code waits 30 s) still logs the agent in. The
  answer is rebuilt from the provider's JSON so a field the broker
  doesn't know passes, but no real token does. A refresh token in the
  tool's file must be a phantom: the real one rotates and has one
  holder, the home. So the tool's refresh can't go upstream, and the
  broker answers it: a client keeping its tokens in a file then never
  has to log in again while the home's login lives. A plain phantom
  stays as it is, since it names the claim, not a token; a JWT phantom
  is re-minted, since Codex reads its `exp` to decide when to refresh
  and its claims (a plan) may change with a renewal, with the same
  marker, so the table never changes. `expires_in` and the access
  phantom's `exp` are the real token's, so the client refreshes when
  the home would renew anyway (Codex 5 minutes ahead, inside the
  home's 10). That holds only if the record is due when the phantom's
  `exp` nears, so a JWT's record expires by its `exp` when
  `expires_in` is missing or longer: else the client would refresh
  again and again, each answer the same nearly spent phantom. The
  refresh encoding is the client's: Codex's code exchange is a form and
  its refresh JSON, and the home renews in the encoding OpenAI is known
  to take from that client. A provider's error text may echo the token
  it refused, so the record's tokens are masked out of it before it
  names anything. `invalid_grant` is what has a client log in again; a lost login must lead there, and the advice names the
  secret a login from the instance would write, so following it fixes
  the instance it was given to. A
  refusal a new login would meet too isn't `invalid_grant`: logging in
  again wouldn't help. A hand-copied link
  carries the recorded challenge too, so `invalid_grant` is the first
  point the two differ, and Claude Code prints no `error_description`:
  the home has to say it. A device login's server makes the verifier,
  so the host can't hold one of its own there: it keeps the real values
  and the sandbox gets phantoms, and a handle that names no flow is
  refused, since one the sandbox got some other way would let it poll
  the code out itself. Codex reads no body of a failed device call, so
  none the provider wrote is passed on; it reads a poll's `403` or `404`
  as pending, so a refusal must be neither or Codex polls on silently.
  16 minutes outlasts Codex's 15-minute poll loop (`poll_for_token`'s
  `max_wait` in its `login/src/device_code_auth.rs`), and the restart
  lets a code issued near its end be exchanged. A cap that refuses
  keeps a sandbox looping on user codes from having the home ask the
  provider at its pace. The id token's claims are what an id phantom is minted
  from again; the token itself is a bearer (the browser login's API-key
  exchange takes it as `subject_token`) the home never needs. A phantom
  client, because the vendor must only ever see devsandbox's client: the
  agent's is one the broker can swap for the one devsandbox registers
  from the host when it opens the login. No secret, since a secret in
  the sandbox would be a credential there; loopback redirects only,
  since the agent's callback is its own, which the opener forwards. One
  per claim and instance, since a new registration means the agent
  started its login over. The authorize URL must name the agent's
  client, as the check proves the login is this instance's own: the
  phantom client, or a client metadata document's URL, the agent's
  public identity (Codex names `https://chatgpt.com/oauth/codex/client.json`
  and never registers when the server advertises
  `client_id_metadata_document_supported`, as Linear, Notion, Sentry,
  Cloudflare and PayPal do),
  which like the phantom never reaches the vendor, since devsandbox's
  client replaces it. A URL naming another client (one the sandbox
  registered at the server some other way) is never opened with the
  host's challenge. The exchange must name the flow's agent client, so
  only the client that opened a login redeems its code; a refresh has
  no flow, so the URL a confirmed login named is remembered for it, a
  few only, as each agent logs in as one. devsandbox's
  client is registered when the URL is opened, not at the agent's
  registration, since only the authorize URL carries the redirect the
  server will match; the callback stays the agent's, since an agent's
  MCP login, unlike Claude Code's, takes no pasted code, and its port is
  forwarded as it is, never remapped (a callback forward binds its own
  port or fails), so the redirect opened is the one registered. The
  exchange swaps the real client in, since the code was issued to it;
  the stored credential is devsandbox's client, never the agent's, so
  the home renews it alone and an agent's login and `devsandbox login
  mcp:<server>` leave the same record. The refresh can't match a
  pinned client id, as each login registers its own: the token URL
  says the record is a login at this server.
- Rejected: storing before confirmation (a sandbox could plant its own
  account for the profile); forwarding with the sandbox's verifier when
  no flow matches (that is an attacker's own PKCE pair, redeemable);
  answering the provider's raw body (it holds the real tokens);
  omitting `refresh_token` (a client may then never refresh, nor know
  it should log in again); a refresh phantom equal to the access phantom
  (a refresh grant couldn't be told apart from a leaked access token);
  forwarding a refresh with the real refresh token swapped in (the
  provider's rotated tokens would have to be caught and stored in
  flight, racing the home's own renewal of the same one-holder token);
  minting fresh plain phantoms at each refresh (nothing gains, and every
  other copy the tool keeps goes stale); taking either encoding for
  either grant (the endpoint takes what its client sends, nothing else);
  renewing a `chatgpt` login in the code exchange's form (never what
  Codex sends, so unchecked against OpenAI); a `refreshBody` naming
  `body`'s own encoding (two spellings of one claim, two versions);
  answering a refresh without renewing a token that is due
  (`expires_in` would then promise a life the real token may not
  have);
  forwarding the callback (the sandbox gets a redeemable
  code); filtering every opened URL for a hidden authorize page (a
  redirector or a look-alike host reaches it anyway, and a printed URL
  needs no opener); refusing callback forwards for instances holding a
  brokered claim (other tools' loopback logins would break, and the
  paste path needs no forward); rewriting `state` as the signal for a hand-opened link (Claude
  Code ignores a pasted `state` and sends its own in the exchange, so
  nothing tells them apart before the provider's `invalid_grant`);
  persisting flows (the verifier is a secret, a login spans minutes, and
  a flow a restart loses is one more login); opening a malformed
  authorize URL as is (it would carry the sandbox's challenge); swapping
  only a device login's handle (its poll's code and verifier would be
  redeemable in the sandbox); passing the poll's real `code_challenge`
  (it isn't the phantom verifier's); matching a device exchange by
  `S256(code_verifier)` (no challenge of the host's exists: the phantom
  code is the key, its verifier checked too); storing the real id token
  (a bearer the home never needs); dropping the oldest device flow for
  a new one (no bound on the provider calls); a second successful poll
  replacing the first pair (the answer already given would stop
  exchanging); forwarding an agent's registration (the server would
  hold a client the sandbox registered, its codes redeemable without
  the host); keeping every phantom client an instance registered (the
  login looks up one, the agent's latest); registering devsandbox's
  client at the agent's registration (its redirect may not be the one
  the authorize URL names); a registered client's paste callback (MCP
  clients take none); opening an authorize URL whose client couldn't
  be registered as is (it names the phantom client, which the server
  doesn't know, with the sandbox's challenge); storing the phantom
  client id with the login (the home couldn't renew it); keeping the
  `resource` the agent sent (the flow's is the claim's, the one the
  code was asked for); forcing agents to dynamic registration (Codex
  then needs `--oauth-client-registration dcr` on every login); keeping
  a client metadata document's URL as a minted phantom (it is public:
  in a slot it is no `leak`).
- Code: `broker::logins::rewrite`, `broker::logins::Logins`,
  `broker::logins::Flow`, `broker::logins::FLOW_TTL`,
  `broker::logins::MAX_FLOWS_PER_INSTANCE`, `open::prepare`,
  `serve::opens::send`, `broker::exchange`, `broker::serve::Service::redeem`,
  `broker::serve::Service::refresh`, `broker::policy::refresh_holder`,
  `credentials::oauth::refresh::Renewer::current`,
  `credentials::home::store_login`, `credentials::instance::InstanceClaim::minted`,
  `broker::device`, `broker::logins::DeviceFlow`, `broker::logins::DEVICE_TTL`,
  `broker::serve::Service::device_poll`, `broker::exchange::answer`,
  `broker::exchange::refreshed`, `broker::exchange::token_encoding`,
  `credentials::claim::Brokered::refresh_encoding`,
  `credentials::oauth::refresh::renewed`,
  `credentials::store::OAuthToken::id_claims`, `broker::register`,
  `broker::serve::Service::register`, `credentials::instance::CLIENT_ID`,
  `broker::logins::Client`, `broker::logins::Register`,
  `credentials::instance::phantom_clients`,
  `broker::logins::metadata_client`,
  `credentials::instance::InstanceClaim::agent_clients`,
  `credentials::instance::remember_client`

## The placer is a placed instance's home

An instance placed by another member has that member, its placer, as
its credentials' home: where the user typed `run`, holding the
credentials, the config the sandbox runs and the checkouts its code
came from. Its worker reads no home of its own for it and holds none of
its credentials. The placer decides which claims apply, from its own
copy of the config, and checks them against its home for the profile it
chose ([Profile choice](../instances/decisions.md#profile-choice)). The
worker wires every claim as a local instance's either way, `granted` or
`none`, and the placer sends each claim's state again, with the
sandbox's `access` table, when either moves, so a login or a revoke
there reaches the sandbox without a rebuild. Its asks are raised on the
placer, where the user answers them. Its base-URL claims are skipped
with a warning. An instance run on a named machine (`--machine`) is that
host's own, and so are its credentials.

- Why: for a developer the credentials sit on the machine they work
  at, which is the one that places; it already holds the config the
  worker runs and the remotes the repo fence is made of. A claim left
  unwired while `none` would let a tool's own login in the sandbox go
  direct, its refresh token landing there, and a login on the placer
  would take a rebuild. A base-URL claim's loopback rewrites are the
  worker broker's, and no shipped claim uses base-URL mode.
- Rejected: fleet-wide homes named in the membership log (a home
  proposed through `fleet.propose`, signed claims per `CRED` stream,
  `members` grants, a grant that is the host's and the placer's
  intersection, one home per credential name fleet-wide), worth it only
  once an always-on box serves many members; `approvers` answering a
  headless home's asks and logins from a laptop, with a host-class
  warning on an approver's host (with the placer as home, asks are
  raised where the user is); signed policy, authority-signed rules
  members install (`credentials.toml` rules on the one home cover a
  developer); wiring only `granted` claims, a later login taking a
  rebuild; base-URL claims on placed instances, for now.
- Code: `commands::run::claims::brokered_here`,
  `commands::run::claims::wire_placed`, `serve::fleet::wiring::matched`,
  `serve::fleet::cred_state::claim_states`

## Placed logins on the placer

A placed instance's brokered login runs on the member that placed it:
its worker's broker sends every request to a claim's auth upstream but
a `pass` probe, and every registration on a claim's
`brokered.register`, over `CRED`'s `call`, whatever the claim's state, and
every URL its claims' authorize endpoints take (brokered or
`browserRefused`) over `CRED`'s `open`. The placer serves them as its
own instance's, against a record built from the placement, and the
worker routes the URL the placer answers as any open, unless it is
still on an authorize endpoint unrewritten; the placer answers no URL
off its claims' authorize endpoints. A worker that can't reach its
placer, or whose placer's broker isn't up yet, answers a login `503`
with `Retry-After`, and refuses such an open. The login's minted
phantoms, and a registration's phantom client, go back to the worker in
`CRED`'s `state`.

- Why: the exchange needs the flow the opener recorded and the store the
  tokens go to, and the user who confirms the login: all three are the
  placer's, the home of the placed instance's credentials. A relayed
  call is the head as read and its body as streamed, one per `CRED`
  stream, so the placer runs the broker's own per-call path unchanged,
  with its guards and bounds; the worker never
  holds a flow, a verifier or a real token, and sees only what the
  sandbox gets. The worker routes the rewritten URL, since only the
  instance's host knows where the user last attached, and the URL holds
  no secret (the host's challenge, the paste callback, a registered
  client's id).
- Rejected: running the login on the worker (no flow there, no store,
  and its home isn't the user's); ending the sandbox's TLS on the placer
  (the worker's `run` would install another member's CA, and the worker
  sees nothing the sandbox doesn't);
  the placer opening the page itself (it can't tell where the user last
  attached, and a delivery from it would fail the receiver's own-attach
  check); keeping the worker's connection open after a relayed call (its
  answer's framing would have to be read and rewritten on the worker; a
  relayed call costs the tool a new connection to its own host's broker,
  not to the upstream).
- Code: `broker::placed`, `broker::serve::Service::relay`,
  `broker::serve::Service::serve_placed`, `serve::fleet::cred_call`,
  `open::prepare`, `broker::logins::on_authorize`

## Placed calls split on the worker

A placed instance's worker decides its calls but those needing the
home: it runs policy's steps up to the phantom (the instance's record,
the claim, the guards, the strict path, the leak checks), the same steps
a local instance's call runs, on the head alone. A call with a
`granted` claim's phantom in one of its inject slots goes to the placer
over `CRED`'s `call`, which decides it from the start as its own
instance's: its credential, its copy of the claim, the repo and org
fences, its asks. A call without the phantom in a slot goes from the
worker uninjected (a phantom elsewhere goes as is, never swapped, as
locally), and under a `none` claim a call with it in a slot is refused
there, naming a login on the placer. The worker reads no home of its own
for such a claim, ever. The placer's refusals name their commands as
its own (`on the member that placed this sandbox`). A sandbox holds at
most a fixed number of `CRED` streams at once, and each end bounds a
body's total reading time.

- Why: what the worker can decide without a home is exactly what a
  local broker decides before reading one, so one policy definition
  serves both and the rules can't drift; the phantom in an inject slot
  is the line a credential needs crossing, so every such call is the
  placer's or refused and none reaches an upstream unswapped from the
  worker (a phantom elsewhere was never swapped, locally either);
  calls without it (public reads, package installs) don't wait on a
  placer that may sleep. A call the worker sends wrongly is decided
  again on the placer, one it keeps wrongly goes with no credential. The
  body streams over `CRED` instead of being read whole, since a push or
  an upload has no bound the worker could hold, and the tool's `Expect:
  100-continue` reaches the placer, whose policy decides whether a body
  is wanted, so a push refused at its head is never sent (one read to
  its command list first is the placer's to read:
  [Pushes read to their command list](#pushes-read-to-their-command-list)). A stream relayed for a
  sandbox is a link's, shared with every other placed instance, so a
  sandbox gets a cap of them and a slow body a total deadline (counting
  reading time only, as an ask's hold may be long); a command in a
  placer's refusal runs where the user's home is, not in the sandbox's
  host.
- Rejected: sending every call carrying a placed instance's phantom to
  the placer whatever its state (a `none` claim's refusal would need the
  placer up to be said); deciding the fences on the worker (the repo
  fence's ids and the org fence's slugs resolve with the credential, which
  only the placer holds); reading a GraphQL or presence body on the
  worker for policy, a push's command list included (the placer reads
  it again, and a placed claim's call is the placer's whatever it
  holds).
- Code: `broker::policy::on_placer`, `broker::policy::read_sources`,
  `broker::serve::Service::request`, `broker::serve::Service::relay`,
  `broker::placed::send_body`, `serve::fleet::cred_call::claim_upstream`

## Placed LFS handles and waits on the placer

A placed instance's LFS handles are its placer's: the placer rewrites
an injected batch into its own store, owned by the placement, the
actions pointed at the instance's LFS listener on the worker, and the
worker relays every request on that listener over `CRED`'s `lfs`. A
claim pinning `lfs` is wired only with that listener, and a batch that
would be injected for an instance without one is refused. A relayed
transfer's body gets 2 h of reading in all and 30 s per read, not a
call's 10 min. Its `devsbd access wait` is relayed over `CRED`'s `wait`
to the placer's asks, at most 8 at once per placement; the worker
answers a placer it can't reach, or one refusing retryable, `no-host`,
not `pending`; a refusal `denied`; a record naming no placer `failed`.

- Why: an action's header holds the batch's credential or a storage
  signature, so it stays where the credential is; the sandbox reaches
  only its own listener, so the handle's href names the worker's port,
  and without one the actions would reach the sandbox headers and all.
  An LFS object has no size bound, so a call's deadline would cut a
  large one on a slow link; the per-read wait still ends a stalled
  body, and the per-instance relay cap bounds how many streams a
  sandbox holds. The ask lives on the placer, so only there can a wait
  see its answer; a wait holds a link stream for minutes, hence its own
  cap. `pending` means "the timeout passed unanswered" and carries no
  reason, while `no-host` (`EX_TEMPFAIL`) says to retry and prints why;
  `denied` (`EX_NOPERM`) is a refusal retrying won't change, and
  `failed` a record that can't reach any placer, which no retry fixes.
- Rejected: handing the actions' storage hosts to the worker to call
  (their headers would leave the placer); reading LFS handles on the
  worker and asking the placer per handle (two stores to keep in step);
  passing a batch's actions through unrewritten when no listener was
  wired (the storage headers would reach the sandbox); a deadline
  proportional to the object's size (a chunked upload names none); no
  whole-transfer deadline (a body trickled under the per-read wait
  would hold a link stream indefinitely); answering a wait with its
  placer down `pending` (an agent would read a timeout and retry the
  call, which the placer can't answer either).
- Code: `broker::serve::Service::lfs_request`, `broker::policy::no_lfs_listener`,
  `broker::placed::LFS_BODY_DEADLINE`, `serve::fleet::wiring::matched`,
  `serve::fleet::cred_call::lfs`, `serve::fleet::cred_call::wait_on_placer`,
  `serve::fleet::cred_call::MAX_WAITS_PER_PLACEMENT`

## Device login only from a sandbox

A provider whose client's browser login isn't brokered pins that
login as refused (`browserRefused`: its authorize URLs and a hint), and
its client logs in from a sandbox by its brokered device flow only.
`chatgpt` is the one: Codex's browser login (`codex login`) is refused,
naming `codex login --device-auth`. An instance holding the claim that
opens a URL on (or near) one of those endpoints is refused by the
opener, never opened as is; the broker's refusals on the claim's auth
hosts name the same hint, and a browser code exchange that got there
anyway (a URL opened by hand, a browser inside the sandbox) is refused
for its `redirect_uri`, naming the device callback, never sent. The
hint is pinned with the endpoints: it is the claim's data, not code per
provider.

- Why: opened as is, Codex's authorize URL carries the sandbox's own
  challenge and a `redirect_uri` on its `127.0.0.1:1455` (or `1457`),
  a loopback callback the opener forwards into the instance
  (`open::loopback_ports`, `open::forward_loopbacks`): the sandbox would
  receive a code bound to a verifier it holds, redeemable at
  `auth.openai.com` by any client in it that ignores the proxy. The
  device flow holds no callback and, brokered, leaves the sandbox
  neither a handle it could poll with nor a code and verifier it could
  redeem. Refused at the opener, the user learns the way that works
  before signing in.
- Rejected: brokering the browser flow as `anthropic`'s is (the host's
  challenge in the authorize URL, the existing loopback forward carrying
  the callback, the exchange swapping in the host's verifier): a second
  brokered flow for one client when its device flow covers the login.
  The browser login is also followed by the API-key token exchange
  (`requested_token=openai-api-key`, a real key), which fail closed
  refuses on the auth host; Codex makes that exchange best-effort
  (`obtain_api_key(…).ok()` in its `login/src/server.rs`), so its
  refusal would leave `OPENAI_API_KEY` null without failing the login. A plain
  refusal without the hint (Codex prints a code exchange's
  `error_description`, the one place to say what works); a hint per
  call site in code (the next provider would need code too).
- Code: `credentials::claim::BrowserRefused`, `broker::logins::refused_browser`,
  `open::prepare`, `broker::policy::auth_host_refusal`, `broker::exchange::check`,
  `credentials::claim::Device`, `src/credentials/builtin/chatgpt.json`

## Login requests

A login request is answered only `once` (a new credential's name
with it) or `deny`, by a person: neither answer is kept, no rule or kept
answer applies to it, and it leaves no late grant. One per target
secret (`anthropic` and `anthropic@personal` are two): while one is
unanswered, another for that secret, from any instance, is refused at
once, naming it. So two profiles may log in at once once the
credential exists; with none yet, both target the same new credential
and the second is refused as pending until the first is answered (its
retry then targets what exists by then: its own secret added to the
credential the first made). The request names
the profile whose secret it writes and whether it adds one; a name is
taken only for a new credential, never for an added profile secret.

- Why: a login decides whose account every instance of the profile
  uses; a rule or a kept answer would let a sandbox plant an account
  later without a person seeing it. Per secret, since two profiles'
  logins write different secrets and neither can overwrite the other.
  An added secret belongs to the credential the instance resolved: a
  name would move the profile's account out of it.
- Rejected: `instance` and `always` (the same planting, on a timer);
  joining a second login to the pending one (each carries its own
  tokens, maybe another account's, so the person would confirm one and
  store the other); one pending per credential (a work and a personal
  login of one credential would wait on each other for nothing).
- Code: `broker::asks::LoginAsk`, `broker::asks::Registry::decide`,
  `broker::asks::Registry::wait_login`

## Answering from a popup

A permission request's desktop popup answers it with two buttons:
"Approve once" answers `once`, never `instance` or `always`; "Deny"
denies that request only (`Answer::DenyOnce`, marker `deny-once`):
nothing is kept, no late grant is left, the calls held on it are
refused naming no `access revoke`, and a retry asks again. The CLI's
and the Inbox's `deny` stay kept for the instance. `deny-once` is the
daemon's own: `Answer::parse` doesn't take it, so no client, CLI or
dashboard sends it. A login request's popup offers "Approve once" only
when the login names an account (one the provider named), and puts it
in the title ("web-1 logs in claude as me@example.com"), the body
opening with what the login writes or replaces; one naming none, or
one the provider didn't name, offers "Deny" only, and so does one whose
account holds an invisible formatting character (a bidi control, a
zero-width or tag character, …), which the popup shows escaped
(`\u{202e}`) in its title and body. A permission request's popup shows
them escaped too, so a repo or a target can't make Approve read as
another. The notifier passes on only an action the popup offered. Deny on a login is
the login's `deny`, never kept anyway. A click on either kind opens
the dashboard on the request in a terminal (the spec's `default`
action, labelled "Open Inbox", offered only when the daemon found a
terminal), which answers nothing; this one is to revisit once it has
been lived with.

- Why: a popup is one click away from a reflex, so it takes only the
  answers whose damage ends with the request; a broader one is a
  decision for the Inbox or the CLI, where the request is read whole. A
  popup deny that stuck would lock out an instance on a misclick, with
  only `access revoke` to undo it. A login gets Approve, though, since
  the user usually just started it and is waiting on this popup, and
  switching to the Inbox is the friction removed; but not blind:
  1. account planting: in a device-flow login whoever enters the code
     picks the account, so a compromised sandbox can finish a login with
     an attacker's account, and one click would make it the account
     every instance of the profile uses ([Login
     requests](#login-requests));
  2. clipping: a collapsed banner shows the title and one body line, so
     an account or a "replaces a pasted token, expires …" further down
     can be cut off, hence the account in the title and what is written
     on the first line;
  3. a login naming no account (every `mcp:` login) would be approved
     blind;
  4. a login popup the user didn't expect is the attack's signature, and
     a button invites the reflex.

  The account string is the attacker's pick in account planting: a bidi
  override or a zero-width character makes the title read as another
  account, so such an account is shown escaped and never approved from
  the popup. An action the popup didn't offer (an `ActionInvoked` for
  "once" on a Deny-only popup, from a buggy or hostile server) is
  dropped, so the button set is the rule, not a hint. Open Inbox is the
  `default` action rather than a third button: GNOME shows at most 3
  buttons (`MAX_NOTIFICATION_BUTTONS`) and `default` takes none there,
  as most servers (GNOME, KDE, mako, swaync) invoke it on a click on the
  body; xfce4-notifyd draws it as a button, hence its real label.
- Rejected: `instance` and `always` buttons (a kept grant from a
  reflex); a kept deny from the popup (a misclick locks out the
  instance); Approve on an account-less login (approved blind, reasons 1
  and 3); escaping only control characters and whitespace in the title
  (`open::printable` alone lets a bidi override reorder it); opening
  the web dashboard on a click instead of a terminal (it has no Inbox
  yet).
- Code: `broker::asks::popup_actions`, `broker::asks::POPUP_OPEN`,
  `broker::asks::Registry::answer_from_popup`, `broker::asks::denied_once`,
  `broker::exchange::login_popup`, `broker::exchange::invisible`,
  `notifier::session::Owner`, `notifier::terminal::Launcher`

## A login says what it replaces

A brokered login on an existing credential may replace whatever it
stores, a pasted year-long `setup-token` included, once the request
says what that is: `a pasted token, expires …`, `a login, renewable
until …`, `nothing stored`. It is read on the home from the store and
`credentials.toml`, never from the sandbox; a store that can't be read
says `unknown (…)` and the login still asks. A replaced profile
secret's request names the profile too. The confirmed login is
stored only if the credential still reads the same, rechecked under the
store's lock; otherwise it is refused and nothing stored. A profile
secret added to an existing credential replaces nothing and says so
(`adds profile <P>'s secret, its other secrets stay`); it is stored
only if the credential still exists and the secret still doesn't
(`home::Expect::Add`), so a credential removed during the hold isn't
made again from the login's fresh entry.

- Why: confirming overwrites the record wholesale and revokes nothing,
  so the person trades a long-lived token for a renewable login with
  eyes open; the sandbox can't word the description. A host `login` or
  a refresh during the hold would otherwise be overwritten unseen.
- Rejected: refusing a login over a pasted token (the user may want the
  login); refusing on an unreadable store (the store error isn't the
  login's fault, and the person still confirms); rechecking in
  `Service::redeem` before `store_login` (a refresh could still land in
  between); rewording at the store time's clock (an expiry passing
  during the hold would refuse a login nothing changed).
- Code: `credentials::tokens::replaced`, `credentials::tokens::login_writes`,
  `broker::policy::Sources::secret`, `credentials::home::Confirmed`,
  `credentials::home::Expect`

## JWT phantoms

A phantom for a JWT is a JWT: the real token's header and claims as
they are, but its own `iat` (now) and `exp` (now plus the lifetime its
caller gives: the real token's remaining life, by its `exp`, else the
token response's `expires_in`; an id phantom re-minted at a refresh
from the kept claims, their `exp` less `iat`, else the access
token's), `nbf` and `jti` dropped, unsigned, with the instance's plain
phantom for that token as the signature segment. Every exchange and
every refresh mints it again, with the same marker. devsandbox never
decodes that segment, so the plain phantom there need only be
base64url's alphabet, not valid base64url data. The phantom table keeps
the plain phantoms only, and every lookup of a presented value (an
inject slot, a leak, a refresh's holder, a pasted login) goes by its
marker: a value that parses as a compact JWT (exactly three unpadded
base64url segments, header and payload JSON objects) is known by its
signature segment, any other by itself. A real JWT is no phantom: its
signature is the provider's.

- Why: Codex decodes its JWTs unsigned (`exp`, the
  `https://api.openai.com/auth` claims; an `id_token` that doesn't parse
  fails its `auth.json`), so a plain phantom can't stand in for one; and
  a JWT phantom's `exp` changes at each refresh, so exact equality
  against the table would lose it. Codex needs three non-empty segments
  and an unpadded base64url JSON payload, and never decodes or checks
  the header or the signature. The claims aren't secret: anyone holding
  a token reads them, and a token is redeemable only by the provider's
  signature, which the phantom lacks. The signature segment is the part
  no client parses, so the marker is never one a client reads, rewrites
  or drops; and a phantom wrapped as a compact JWT is still caught as a
  leak (any other wrapping is a value of its own, matching nothing). An
  id phantom minted from kept claims keeps the id token's span, not its
  date: their `exp` passes while the login lives.
- Rejected: a table entry per minted JWT (it grows with every refresh,
  each one a `state.toml` write, and a copy the tool kept is known only
  while its entry is); a phantom signed with a home key (nothing
  verifies it, and the provider never would); a `jti` marker (a client
  may not echo it, and it's a claim the client reads, where the
  signature segment is the one it never parses).
- Code: `credentials::jwt::marker`, `credentials::jwt::phantom`,
  `credentials::jwt::phantom_from`, `credentials::jwt::lifetime`,
  `credentials::jwt::id_phantom`, `credentials::instance::by_phantom`,
  `credentials::instance::looks_like_phantom`, `broker::policy::leaked`,
  `broker::policy::refresh_holder`, `broker::exchange::answer`,
  `broker::exchange::refreshed`

## Brokered WebSockets

A route a claim lists in `websocket` is switched to a WebSocket in
intercept mode: its handshake decided and injected like any call, then
the session relayed as opaque bytes both ways until either side ends, no
byte moves either way for the upstream's idle bound (5 min), or the
session is an hour old (`MAX_SESSION`). Frames
are never parsed, decompressed, masked or scoped per message. A placed
instance's handshake with a `granted` claim's phantom is its placer's
call like any other, and after the `101` its `CRED` stream carries the
session, each end pumping opaque bytes under the same bounds. Every
other upgrade (`h2c`, a WebSocket to a route no claim lists, one in
base-URL mode) is refused at its head as before.

- Why: Codex opens its WebSocket first, at start and for every turn, and
  switches to SSE only on a `426`; any other refusal fails the turn.
  Brokering keeps it on its own transport, its prewarm and its socket
  reused across turns. The injected value goes upstream in the handshake
  only: Codex sends no credential in a frame, and the provider is the one
  party already holding the token, so the upstream's frames go back
  unmasked (and a `permessage-deflate` frame would hide a token from a
  byte mask anyway). Opting in per pinned route keeps a WebSocket to a
  route nobody reviewed out, and the claim's version moves with the
  list. The idle bound is a call's bound on one read: Codex sends no
  ping of its own (it answers the server's), fails a turn whose stream
  is silent that long, and connects again at its next turn when its
  socket closed between turns, so a cut costs it one handshake. The
  session's policy is its handshake's, and Codex answers the server's
  pings, so a session may never idle out: the age bound makes a revoked
  scope or credential apply within an hour. An hour because a cut
  between turns costs one handshake, and one mid-turn costs that turn's
  in-flight response (Codex retries a stream error with backoff over a
  new socket, the partial answer regenerated), so it happens at most
  once an hour per session. A session's end shuts each side's write
  and reads it to its close, within 5 s, so closing a socket with
  unread bytes doesn't send a reset that discards the tail just sent.
  A placed session rides the `CRED` stream that carried its handshake:
  the injection is the handshake's, on the placer, so the worker needs
  no frame and no credential, and the session stays one stream under
  the instance's relay cap.
- Rejected: answering the handshake `426` so Codex falls back to SSE (no
  new code path, but the user chose brokering: Codex's default transport
  kept); parsing frames to scope or meter per message (no metering:
  [Built-in provider claims](#built-in-provider-claims)); buffering whole messages (a message may be large, held in
  memory); a thread per direction over blocking rustls streams (one TLS
  connection's state can't be read and written from two threads without
  a lock a blocked write would hold); a placed session on a link
  channel of its own (another stream to bound, while the handshake's is
  open already) or refused (Codex would fail its turns).
- Code: `credentials::claim::Pinned::websocket`,
  `broker::head::read_upgradable_head`, `broker::route::upgrades`,
  `broker::upstream::Upstream::upgrade`, `broker::serve::Service::switched`,
  `broker::websocket::pump`, `broker::websocket::MAX_SESSION`,
  `broker::websocket::Plain`, `broker::serve::Service::relay`

## Pushes read to their command list

On a claim with `presence` ref forms, a push's receive-pack request is
read before policy through its command list and no further: each
command's ref is a presence target, asked as the REST ref writers'
targets are, and the pack waits unread on the connection while the push
is held. Once let through, the upstream gets the bytes read as they came
and the rest of the body streamed behind them, in the request's own
framing and encoding: a gzip body is decoded only to read it, never
re-encoded. A push refused once its command list is read is answered in
`report-status` when it negotiated it, after its pack is read and
dropped up to a bound (128 MiB); past the bound, or without
`report-status`, it is refused as before, git's text with its own
status, the connection closed unless the body was read to its end. One refused ref refuses the whole push, every other
ref marked so. A signed push is refused there, and so is a request
that doesn't parse to receive-pack's grammar.

- Why: git moves tags and deletes branches by push as often as by gh's
  API, and a presence rule that only the API path honored would be
  skipped by a plain `git push --tags`. The commands come before the
  pack, so reading them costs a few bytes and holds nothing large; a
  pack held whole would be memory a sandbox chooses, and git's push
  needs no replay. Keeping the bytes as they came sends upstream
  exactly what git sent. `report-status` is git's own way to refuse a
  ref: git prints the reason on each ref and its push fails cleanly,
  where an early `403` mid-upload reads as "the remote end hung up"; it
  needs the request read to its end, so the drain is bounded, a larger
  push costing the nicer message only. Letting the other refs through
  would mean rewriting the command list git sent, and a partial push
  surprises more than a refused one. A signed push's certificate signs the
  commands: the broker can't change what reaches the upstream under it,
  and a push the broker reads differently from receive-pack could slip
  a ref by.
- Rejected: reading the whole body (a pack has no bound the broker
  could hold); asking once per push for all its refs (a presence answer
  covers one target, as on the API); answering a refusal `403` before
  the pack (git hides the reason behind a hung-up connection); deciding
  a push's head before reading its commands to refuse a fence or scope
  without the body (two decisions per push, and those refusals come at
  `info/refs` before git sends a push anyway); re-encoding a decoded
  gzip body (git never gzips a push, and sending the bytes as they came
  needs no second encoder); branch and tag rules on every ref writer
  (`access.<kind>.branches`, `tags`, creation and deletion rules, every
  REST and GraphQL ref writer marked): binding them means a ref-writer
  mark on every route gh can call, and GitHub's branch protection does
  it server-side for every client; `access.<kind>.branches` stays
  parsed and unread, and `ask = ["git.push"]` asks every push;
  force-push detection, and acting on push options or `--atomic`
  beyond the parser (force needs the repo's ancestry, which the broker
  doesn't hold; branch protection again).
- Code: `broker::presence::reads_push`, `broker::presence::push`,
  `broker::serve::push_body`, `broker::serve::Service::refuse_push`,
  `broker::receive_pack::parse`, `broker::receive_pack::report`

## Bare calls on a claim's resource routes

A built-in claim may pin `bare` routes (`GET`, `POST` or `DELETE`, none
of them `never`, on an `intercept` claim with exactly one `header`
slot). A call to one sending none of the claim's slots counts as
carrying the instance's phantom: it is decided as a phantom call is,
from the scopes and `other` to the placer's relay, and injected with
the header added. With no credential resolved (or a placed instance's
claim `none` or with no state yet) it goes upstream uninjected, as it came, the upstream's
`401` included (a `private` upstream's is the broker's, as for any
uninjected call). A call to one sending the header slot once with
anything but the phantom (a token, another auth scheme) is replaced:
decided as a bare call, its header overwritten on injection, and with
no credential resolved it goes as it came, its token untouched. Another
claim's or instance's phantom (or the claim's minted refresh phantom)
in any slot is still a `leak`, checked first.

- Why: MCP clients start OAuth only on a `401` from the server, so
  answering before it moves every agent onto the host's login with no
  agent config, and an agent with no host login keeps its own. It is
  safe: the phantom sits in the sandbox's env or files, readable by
  every process there, so a bare call gains nothing a process in the
  sandbox can't already get; the instance is known from its connection
  (`Service::open_intercept`), not a token; a browser's call is still
  refused (`broker::guard::refuse_browser`); and built-ins only, so no
  feature can make a host inject on calls carrying nothing.
- Why replaced: such a token is an agent's login from the sandbox
  before the host login; replacing it moves that agent onto the host's
  credential without touching its store. It matches refusing auth
  routes while granted: the host login is the one the user chose.
- Warned, not deleted: once the broker replaced a kind's token for an
  instance it records it (`replaced.json`), and `run`, `rebuild` and
  `start` warn, per recorded kind whose credential is still granted,
  that the sandbox holds its own login and where the vendor revokes it.
  Why: the replaced token stays in the agent's store, readable by
  anything in the sandbox, and its refresh token stays valid at the
  vendor until it expires or the user revokes the grant, so the
  replacement alone leaves it live. With no credential granted the
  agent's own login is the one in use, so nothing is warned. Keyed by
  the instance's incarnation, not its id: `rm` frees an id for the next
  `run`, whose sandbox holds no such login. Rejected:
  deleting the agent's store, a file devsandbox doesn't own and whose
  removal wouldn't revoke the grant.
- Rejected: a phantom in each agent's MCP config (Claude Code's
  `headers`, Codex's `bearer_token_env_var`): it is per agent, and a
  repo's checked-in `.mcp.json` lacks it; a devsandbox MCP gateway on a
  loopback URL, which rewrites every agent's config; forwarding a
  foreign token as the user's own, which keeps the sandbox login in use
  and refreshed there until the user finds and deletes it.
- Code: `credentials::claim::Pinned::bare`, `broker::policy::steps`,
  `broker::policy::bare_slot`, `broker::policy::inject`,
  `broker::policy::Phantom::Bare`, `broker::policy::Phantom::Replaced`,
  `broker::serve::Service::record_replaced`, `credentials::replaced`,
  `commands::run::claims::replaced_lines`

## The `mcp:` namespace

Kinds and credential names take one namespace, `mcp:` (`mcp:linear`).
Only a built-in claim may have an `mcp:` kind: a feature's claim with
one is refused (`claim::parse_claim`), while a feature may still wire a
built-in one. A credential with an `mcp:` name must be of an `mcp:` kind
(`credentials::check_name_of`, at `login` and at `credentials.toml`'s
load); a plain name may be of any kind. A default phantom start writes
the `:` as `_` (`dsbx_mcp_linear_`), and `looks_like_phantom` maps it
back.

- Why: `devsandbox login mcp:linear` names the server as the user
  thinks of it, and reserving the namespace keeps a feature from
  claiming an MCP server's kind; its hosts are guarded as every
  built-in's, by the upstream-owner check in `claim::parse`. An `mcp:`
  name of another kind would read as an MCP server's credential while
  being something else. Names are keys in the home's files only, never
  a path or an env var, so a `:` is safe there; a phantom can't carry
  one (Basic auth's user part, git URLs, a bearer's token68).
- Rejected: `mcp-linear` (reads as any kind, and a feature could take
  it); any `<namespace>:` (nothing but MCP servers needs one).
- Code: `credentials::claim::check_kind`, `credentials::claim::MCP_NAMESPACE`,
  `credentials::check_name`, `credentials::check_name_of`,
  `credentials::toml_key`, `credentials::instance::looks_like_phantom`

## One kind per OAuth server

An MCP vendor running a separate OAuth server per region or product
(Intercom's `mcp.intercom.com` and `mcp.eu.intercom.com`) ships one
built-in claim per server, its kind named after the region
(`mcp:intercom-eu`).

- Why: a claim pins one `resource` and one login, and a token from one
  server is no token at the other, so each server is its own
  credential and login either way; one kind each keeps the claim
  contract, `access.<kind>` and the replaced-token record as they are.
- Rejected: one claim with both hosts and a login per host (a claim's
  login, `resource` and `brokered` endpoints would each become a list
  keyed by host, and one credential would hold two unrelated grants).
- Code: `src/credentials/builtin/mcp-intercom.json`,
  `src/credentials/builtin/mcp-intercom-eu.json`

## A shared OAuth server is never intercepted

An MCP server whose OAuth server also serves apps beyond that MCP
server (Atlassian's `auth.atlassian.com`, whose `/authorize`,
`/oauth/token` and `/oauth/revoke` serve every Atlassian OAuth app)
keeps that host off its claim: the claim's one upstream is the MCP
host, with no `authRoutes` and no `brokered`, so its only login is the
host's, `devsandbox login mcp:<server>`. The login's endpoints are
still pinned and checked against the server's metadata
([Endpoints pinned, checked against the
server](#endpoints-pinned-checked-against-the-server)); the host makes
those calls itself, never through the broker. An agent's own login in
the sandbox goes to the vendor as it would without devsandbox, and its
token is replaced on the resource routes while a host login is granted
([Bare calls on a claim's resource
routes](#bare-calls-on-a-claims-resource-routes)).

- Why: a claim's upstream is intercepted in every sandbox that wires
  the claim, and a native one is wired in every sandbox. Auth routes
  there would refuse every other Atlassian OAuth app's login (`acli`'s
  web login among them) while a credential is granted, and the
  captured login's token route would take their code exchanges as the
  MCP server's: a shared token endpoint can't be captured for one
  client without taking every other client's.
- Cost, accepted for that: elsewhere the captured login also keeps a
  real token out of the sandbox when the host has no login. Here an
  Atlassian login made in a sandbox leaves a real, refreshable token
  there, as it would without devsandbox, valid until revoked even once
  a host login replaces it on the resource routes.
- Rejected: intercepting `auth.atlassian.com` (it refuses or captures
  every Atlassian app's login in every sandbox); telling the MCP
  client's calls apart by the token body's `client_id` (a claim-contract
  change for one server).
- Code: `src/credentials/builtin/mcp-atlassian.json`

## A client registered per login

A browser login whose claim gives `registerUrl` registers a public
client (RFC 7591, `token_endpoint_auth_method` `none`) for that
login's exact loopback redirect, and keeps the issued client, and its
secret when the server issues one, with the credential for its
refreshes. `--client-id` skips the registration; a claim never gives
both `registerUrl` and `clientId`. A login an agent starts in the
sandbox on a claim whose `brokered.register` is set registers the same
way, from the host, when its authorize URL is opened: for the agent's
exact loopback redirect and the URL's `scope`, the issued client and
secret kept with the login's flow for its exchange, then with the
credential it stores. Its `register`, `token`, `revoke` and `authorize`
URLs are each an auth route of the upstream serving it, the MCP host
or the authorization server's own host (Stripe's `access.stripe.com`),
never an `auth` one. Such a host is no auth-only host: the claim's
resource routes hold there too, as on every upstream (Stripe's `POST
/` and `GET /`).

- Why: no client devsandbox ships could be pre-registered with every
  MCP server; servers such as Cloudflare's `workers-oauth-provider`
  match redirect URIs exactly, and the loopback port is random per
  login; Notion's refresh needs the registered client. Auth routes, not
  an `auth` host: the broker answers the agent's registration on an
  auth route, and an `auth` host refuses it.
- Rejected: one registration per host reused across logins (its
  redirect URI wouldn't match a new port); `register` on an `auth`
  host, as a pinned client's endpoints are (the host refuses the
  agent's registration, and the captured login with it); host-qualified
  resource routes keeping the auth server's host to its auth routes (a
  claim-contract change for a `404` on Stripe's own host,
  [status](../../status.md#known-limitations)); a client metadata
  document hosted on devsandboxes.com (CIMD) for now, since every
  first-tier server takes dynamic registration and CIMD's loopback
  redirect rules are unclear.
- Code: `credentials::oauth::browser::register`,
  `credentials::oauth::browser::Client`, `credentials::store::OAuthToken`,
  `broker::logins::rewrite`,
  `credentials::oauth::refresh::refresh`, `credentials::claim::Login::Browser`

## Endpoints pinned, checked against the server

A browser login's endpoints are the claim's (`authorizeUrl`,
`tokenUrl`, `registerUrl`); a claim giving `metadata` has the login
only check them against the server's live OAuth metadata (RFC 9728,
then RFC 8414 or OpenID discovery) before registering or opening the
browser. A document that answers but names other endpoints, another
`resource`, or no PKCE `S256`, ends the login, asking for a devsandbox
upgrade; a malformed one ends it as malformed, with no upgrade asked.
One that can't be read within a short timeout (10 s per call) is a
warning, as is an OpenID configuration listing no PKCE methods, and
the login goes on with the pinned endpoints.

- Why: the claim stays the authority, under its version and its
  approval; a server that moved needs a devsandbox release, not a
  silent switch to wherever its metadata points. A malformed document
  is the server's fault, which a release doesn't fix. An unreadable
  document only warns, since the pinned endpoints may still work, and
  the short timeout keeps a hanging `/.well-known/` from stalling the
  login for the broker's 300 s idle bound. OIDC Discovery doesn't make
  a missing `code_challenge_methods_supported` mean no PKCE, as RFC
  8414 does, so there it only warns.
- Rejected: discovering the endpoints at login (the upstreams would
  come from the server, the rework *Claims in feature metadata*
  rejects); failing on an unreadable document (an outage of
  `/.well-known/` would block logins the pinned endpoints can still
  do).
- Code: `credentials::oauth::metadata::check`,
  `credentials::oauth::metadata::check_server`,
  `credentials::oauth::browser::login`, `credentials::claim::Login::Browser`
