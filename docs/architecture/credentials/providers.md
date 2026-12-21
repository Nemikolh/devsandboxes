# Provider claims

The credential claims devsandbox ships, one per model provider and one
per hosted MCP server, and what each one lets an agent reach. The generic claim
schema, and how the broker decides a call against it, are in
[broker](broker.md) (*Policy*, *Intercept mode*, *Refusals*) and the claim
contract ([claims](claims.md)).
Why these ship in devsandbox and not in agent features:
[decisions](decisions.md#built-in-provider-claims).

Code: `src/credentials/builtin.rs` (`all`, `by_kind`, `is_builtin`,
`native`),
`src/credentials/builtin/` (one JSON file per claim; an `mcp:` kind's
file drops the namespace's `:`, `mcp-linear.json`),
`src/broker/anthropic_claim.rs` and `src/broker/chatgpt_claim.rs` (the
route checks, test-only), `tests/fixtures/agents/claude-code-calls.json`,
`tests/fixtures/agents/codex-calls.json`.

## The registry

Eleven ship: `anthropic` (Claude Code's) and `chatgpt` (Codex's) for
model access, `mcp:linear`, `mcp:notion`, `mcp:sentry`,
`mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`,
`mcp:stripe` and `mcp:atlassian` for those
hosted MCP servers (*The MCP claims*). Each built-in claim is a JSON file under `src/credentials/builtin/`,
embedded with `include_str!`, in exactly the format of a feature's
`customizations.devsandbox.credentials.<kind>`. `builtin::all` parses
every file once (a `LazyLock`) through `claim::parse_builtin`, so a
built-in obeys every rule a feature's claim does, but holds no wiring:
its `phantom` names only the prefix, pinned (`Pinned::prefix`), and
`ca`, `git` and `baseUrl` are refused. Its version is `Claim::version`
like any claim's. A file that doesn't parse leaves its
kind absent (`by_kind` answers `None`, `all` skips it) rather than
panicking; `builtin::tests::every_builtin_parses` fails on it, so one
never ships. `is_builtin` answers from the file list, parsed or not.

`builtin::NATIVE` lists the built-ins `run` wires itself in every
sandbox it can, with no feature (`builtin::native`; *How a claim reaches an
instance* in [claims](claims.md#how-a-claim-reaches-an-instance)):
`mcp:linear`, `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`,
`mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`, `mcp:stripe` and
`mcp:atlassian`. A test build adds one test-only kind to both lists
(`TEST_SOURCES`, `TEST_NATIVE`), `native-test`, an intercept claim on
`native.example.com` with `bare` routes.

## The fields a built-in uses

- `mode: intercept`: the destination stays the provider's host, so
  the agent's first-party features keep working.
- `upstreams`: the model host, then the provider's auth hosts marked
  `auth` (authorize, token, revoke, device, registration hosts), each
  refused every request ([broker](broker.md#policy), step 2) but the
  probes its `pass` lists, forwarded uninjected when sent with no query
  and no body. An MCP claim instead lists its OAuth endpoints as
  `authRoutes` (built-ins only) on the host serving them, the MCP host
  itself or the authorization server's own host (Stripe's), neither
  marked `auth`: the routes refused while a credential is granted and
  passed as they came with none ([broker](broker.md#policy)), none of
  them a scoped, `never` or `bare` route. An authorization server
  shared beyond the MCP server (Atlassian's) is no upstream at all.
- `inject`: the one slot the provider's OAuth access token goes in.
- `tokens.accept`: the prefixes a pasted token must have (every
  login's token is held to them, an OAuth one included).
- `login`: how `devsandbox login` gets the token: a `paste`;
  `openai-device` (built-ins only), OpenAI's device login run on the
  home with the claim's `brokered.device`, `clientId`, `token` and
  encodings, naming only the sign-in `page` it shows
  ([login](login.md#openais-device-login),
  [decisions](decisions.md#built-in-provider-claims)); or `browser`, an
  MCP server's, with no `clientId` but its `registerUrl` (a client
  registered per login), its `resource` (sent on the authorize, token
  and refresh requests) and its `metadata` document (the endpoints
  checked against it first) ([login](login.md#browser),
  [decisions](decisions.md#a-client-registered-per-login)).
- `note` (`Pinned::note`, built-ins only): one line `devsandbox login`
  and a login request's confirmation show about the provider's tokens;
  out of the canonical form, so a wording edit keeps the version.
- `revoke` (`Pinned::revoke`, built-ins only): one line naming the
  provider, then where in its settings a login is revoked, which the warning about a
  replaced token names ([broker](broker.md#replaced-tokens)); out of the
  canonical form, as `note`.
- `bare` (`Pinned::bare`, built-ins only): an MCP server's resource
  routes, where a call carrying none of the claim's slots is decided as
  carrying the instance's phantom, and one carrying another bearer gets
  the host's in its place while a credential is granted
  ([decisions](decisions.md#bare-calls-on-a-claims-resource-routes)).
- `refusal`: the provider's API error shape, so the agent prints the
  reason as it prints the provider's errors.
- `scopes`: the model routes and the reads the client makes to start;
  `never`: routes that mint a credential; `other: deny`: every route
  the table doesn't name is refused, never asked.
- `phantom.prefix`: the prefix the client reads the token's mode from,
  pinned: every feature wiring the claim shares its one phantom.
- `brokered` (`Pinned::brokered`, built-ins only, refused on a
  feature's claim): the data the brokered login reads, the client's own
  OAuth flow: its client, either pinned (`clientId`) or registered per
  login (`register`, the server's registration endpoint), exactly one;
  a browser login's `authorize` URLs and `redirectUri` (the paste
  callback), both or neither; a `device` login
  (OpenAI's shape: its `usercode` and `poll` endpoints and the
  exchange's `redirectUri`, `claim::Device`); at least one of the two;
  its `token` endpoint and that endpoint's `body` encoding (`json` or
  `form`), and `refreshBody`, the encoding of the client's refresh there
  when it isn't `body`'s (the sandbox's refresh is checked in it and the
  home renews the stored login in it; absent, `body`, and naming
  `body`'s own encoding is refused, so a claim has one spelling), the
  `account` fields of the token response and the `accountClaims` of its
  `id_token` (each a path of whole claim names, so a name may hold `.`,
  `:` or `/`), 1 to 4 in all, naming whose the tokens are, `accountId`,
  one such path, the id claim a phantom file's `{accountId}` reads
  (absent, it leaves the canonical form as it was), and the `hold` in
  seconds. Every URL is https, with no
  query or fragment, on one of the claim's `auth` upstreams, and the
  token, user-code and poll endpoints are three. A field left out leaves
  the canonical form as it was.
  A client registered per login (`register`; an MCP server's) is a
  browser login on a host's `authRoutes`: its `redirectUri` is the literal
  `loopback` (the tool's own loopback callback, kept as the tool sends
  it; `loopback` is refused without `register`), no `device`, `revoke`
  optionally the server's RFC 7009 revocation endpoint and `resource`
  the RFC 8707 resource its exchange names (both refused without
  `register`), and `account` and `accountClaims` may name nothing. Each
  `authorize` URL is a `GET`, and `register`, `token` and `revoke` each
  a `POST`, of one of the claim's `authRoutes` on that URL's host
  (`claim::check_auth_route_url`), so the claim needs an upstream with
  `authRoutes`; `register` is neither `token` nor `revoke`, which may be
  one endpoint. The broker answers the tool's registration with a
  phantom client, rewrites an authorize URL naming it to devsandbox's
  own client, registered from the host (`broker::logins::rewrite`),
  makes the code exchange with that client (`policy::exchange`,
  `broker::exchange::check`) and refuses a revocation
  ([broker](broker.md#policy) step 2,
  [brokered login](broker.md#brokered-login)).
- `browserRefused` (`Pinned::browser_refused`, built-ins only, refused
  on a feature's claim): the client's browser login that can't be
  brokered from a sandbox, its `authorize` URLs (each as `brokered`'s,
  and none of them a `brokered.authorize` one) and a `hint`, one line
  naming the login that works instead. An instance holding the claim
  that opens a URL on (or near, as for `brokered`) one of those
  endpoints is refused, naming the hint (`broker::logins::refused_browser`,
  from `open::prepare`), and the broker's refusals on the claim's auth
  hosts name the hint instead of `devsandbox login <kind>`. Absent, it
  leaves the canonical form, and so the version, as it was.
- `websocket` (`Pinned::websocket`): the routes a client may switch to a
  WebSocket, each a `GET` route of one of the claim's scopes, intercept
  mode only; its handshake is decided and injected as its route's call
  and the session relayed, and a handshake to any other route is refused
  as every upgrade is ([broker](broker.md#websockets)). Absent, it leaves
  the canonical form as it was.

## How a feature wires a built-in

A feature names a built-in's kind under
`customizations.devsandbox.credentials` with wiring fields only
(`claim::parse` takes the built-in's pinned part and the feature's
wiring): `phantom.env` and `phantom.files` (no `prefix`) and `ca`, each
optional: a tool that writes its own token file after a brokered login
needs no phantom wiring, though the instance still gets the claim's
phantom.
Any other field there is refused, naming the built-in: the pinned ones,
and `git` and `baseUrl` too (a git host leaves the shared proxy port, for
every wiring of the claim; a built-in that needs one names it in its
pinned part). So is a feature's own claim on one of a built-in's hosts. At `run`, every feature wiring
the same built-in adds to its one claim (`instance::select`): one
phantom, minted once and kept across rebuilds, every wiring's env vars
and files, a duplicate env var or file refused naming both features
([images and features](../instances/images-and-features.md#credential-claims)).
Its version is recorded approved for the credential without a prompt
(`home::record_builtin`, which takes only the version this devsandbox
ships); the broker takes the built-in itself as the
approved copy of the version this devsandbox ships, and the recorded
copy of an older one.

The example is Claude Code's (`tests/fixtures/features/claude-code/`):

```json
"credentials": { "anthropic": { "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"] } } }
```

Its CA (`NODE_EXTRA_CA_CERTS`) and proxy (`HTTPS_PROXY` and
`https_proxy`) are set for every intercepting instance
(`instance::intercept_env`), so the wiring names neither.

A phantom file's template holds `{phantom}` (the plain phantom) or
`{accessToken}`, and may hold the login variables
(`claim::JSON_VARS`), filled at `run` from the home's record of the
credential the claim resolves to: `{accessToken}` (a JWT phantom of the
real access token, the instance's phantom as its marker), `{idToken}` (a
JWT phantom of the kept id claims, the instance's id phantom as its
marker), `{refreshToken}` (the instance's refresh phantom), `{accountId}`
(the id claim at the claim's pinned `brokered.accountId`) and `{now}`
(the render time, RFC 3339). Each value is JSON-escaped, so a template
naming one is JSON with each of them inside a string
(`claim::check_json_template`, at parse): no value, a provider's claim
included, can leave its string. `{accessToken}`, `{idToken}`,
`{refreshToken}` and `{accountId}` are for a built-in's brokered login
only (a feature's own claim's wiring isn't approved, so it copies no
token's claims), `{accountId}` where it names `brokered.accountId`. A record that can't fill one (no
credential, a pasted token, no JWT, no id or refresh token, no account
id) leaves the file unwritten, so the tool's own login writes it
([images and
features](../instances/images-and-features.md#credential-claims),
*Phantom files*).

Codex's (`tests/fixtures/features/codex/`) writes its `auth.json` and
names its CA env, which gets the image's system bundle:
`CODEX_CA_CERTIFICATE` adds to Codex's roots, where `SSL_CERT_FILE`
would replace the platform store for its WebSocket client. Its
`CODEX_HOME` (the default `~/.codex`) is a per-instance bind dir,
`${sharedVolumes}/codex/${instance}`:

```json
"mounts": [{ "type": "bind", "source": "${sharedVolumes}/codex/${instance}", "target": "${containerEnv:HOME}/.codex" }],
"customizations": { "devsandbox": { "credentials": { "chatgpt": {
  "phantom": { "files": [{ "path": ".codex/auth.json", "template": "{\"auth_mode\": \"chatgpt\", \"OPENAI_API_KEY\": null, \"tokens\": {\"id_token\": \"{idToken}\", \"access_token\": \"{accessToken}\", \"refresh_token\": \"{refreshToken}\", \"account_id\": \"{accountId}\"}, \"last_refresh\": \"{now}\"}" }] },
  "ca": { "env": "CODEX_CA_CERTIFICATE" }
} } } }
```

That is the smallest `auth.json` Codex `rust-v0.174.0` takes as a
ChatGPT login (`AuthDotJson`, `TokenData`): `auth_mode` `chatgpt` (or
none, with `OPENAI_API_KEY` null), an `id_token` whose payload is
unpadded base64url JSON, `access_token` and `refresh_token` strings,
`last_refresh` (without it the tokens go unused); `account_id` is
optional, and Codex sends it as `chatgpt-account-id`. Its refresh goes to
the default token endpoint and client id, as no `oauth_provenance` is
written. Codex replaces the file after its own refresh and refuses to
when it is read-only; it is the exec user's, `0600`.

A token-file wiring (zidane's `credentials.json` in its config dir) is
written only where the file is the instance's own: outside any mount, or
under a per-instance mount, a volume or bind dir named with
`${devcontainerId}` or `${instance}`. A tool keeping its config dir on a
mount shared between instances gets no phantom file there (skipped with
a warning), so the feature mounting it keys that mount per instance
([images and features](../instances/images-and-features.md#credential-claims),
*Phantom files*).

## The MCP claims

`mcp:linear` (`src/credentials/builtin/mcp-linear.json`),
`mcp:notion` (`src/credentials/builtin/mcp-notion.json`),
`mcp:sentry` (`src/credentials/builtin/mcp-sentry.json`),
`mcp:cloudflare` (`src/credentials/builtin/mcp-cloudflare.json`),
`mcp:intercom` (`src/credentials/builtin/mcp-intercom.json`),
`mcp:intercom-eu` (`src/credentials/builtin/mcp-intercom-eu.json`),
`mcp:paypal` (`src/credentials/builtin/mcp-paypal.json`),
`mcp:stripe` (`src/credentials/builtin/mcp-stripe.json`) and
`mcp:atlassian` (`src/credentials/builtin/mcp-atlassian.json`),
native: `run`
wires each in every sandbox it can, credential or not
([decisions](decisions.md#native-claims)), so a host login reaches
every agent in every sandbox the credential's profiles grant, with no
rebuild and no MCP config in the agent. Each pins the same shape on its
MCP host, `mcp.linear.app`, `mcp.notion.com`, `mcp.sentry.dev`,
`mcp.cloudflare.com`, `mcp.intercom.com`, `mcp.eu.intercom.com`,
`mcp.paypal.com`, `mcp.stripe.com` or `mcp.atlassian.com`, each but
Stripe's and Atlassian's serving the OAuth endpoints its metadata
names on that host too. Stripe's authorization server is
`access.stripe.com` (its metadata's issuer
`https://access.stripe.com/mcp`), so `mcp:stripe` has two upstreams:
`mcp.stripe.com` and `access.stripe.com`, its auth routes (under
`/mcp/oauth2/`) on the second. The claim's resource routes hold on
both, as every claim's hold on each of its upstreams (the contract has
no host-qualified route), so `POST /` and `GET /` on
`access.stripe.com` are injected too; every other route there is the
server's, a phantom on it denied by `other: deny` and a phantom-less
call forwarded as it came. That host is an `authRoutes` upstream, not
an `auth` one: an `auth` host refuses every request but its `pass`
probes and a pinned client's token and device endpoints, so it would
refuse the agent's registration, which the broker answers on an auth
route, and the captured login with it
([decisions](decisions.md#auth-hosts-fail-closed)).
Intercom serves a US-hosted workspace on
`mcp.intercom.com` and an EU-hosted one on `mcp.eu.intercom.com`, each region's metadata naming
its own authorization server and resource, and a claim pins one
resource and one login, so each region is its own kind
([decisions](decisions.md#one-kind-per-oauth-server)); a user of both
logs in to each.
Atlassian's authorization server, `auth.atlassian.com` (its metadata's
issuer `https://auth.atlassian.com/VCeDsk8ZHncYF1g234fKtc4lNipbBhu3`),
serves its `/authorize`, `/oauth/token` and `/oauth/revoke` to every
Atlassian OAuth app, `acli`'s web login among them, so it is no
upstream of `mcp:atlassian`
([decisions](decisions.md#a-shared-oauth-server-is-never-intercepted)):
the claim's one upstream is `mcp.atlassian.com`, with no `authRoutes`
and no `brokered`, and its one login is the host's, `devsandbox login
mcp:atlassian`. `mcp.atlassian.com` also serves a legacy OAuth server
of its own for its `/v1` paths (its RFC 8414 metadata names
`/v1/authorize`, `/v1/token` and `/v1/register`), which the claim
doesn't pin either. An agent's own login from the sandbox, on either
server, goes to Atlassian as it came and its token stays in the
sandbox, replaced on `/v2/mcp` once a host login is granted (`bare`,
below). With a host login granted an agent calling `/v2/mcp` never
gets the `401` that starts one; one configured with `/v1/mcp` or
`/v1/sse` still does, and logs in itself.

- **Resource routes**, the scope `mcp`, each path the server serves an
  MCP transport on:
  - all: `POST /mcp`, `GET /mcp` and `DELETE /mcp`, streamable HTTP
    (a message, the listening stream, the session's end);
  - Linear: the same three on `/mcp/readonly`, its read-only server
    (Linear's legacy `/sse` is gone, a `404`);
  - Notion: `GET /sse`, the legacy SSE transport's stream, and `POST
    /sse/message`, its message endpoint (called with a `sessionId`
    query, which the route ignores);
  - Sentry: the same three on `/mcp/{org}` and `/mcp/{org}/{project}`,
    its server held to one org or one project, each path its own
    protected resource (Sentry's legacy `/sse` is gone, a `410`);
  - Cloudflare: the three only, its Cloudflare API server (its legacy
    `/sse` is gone, a `404`), `?codemode=false` included, a query the
    route ignores. Cloudflare's per-product servers on
    `*.mcp.cloudflare.com` each run their own OAuth server and aren't
    this claim's hosts;
  - Intercom (both regions): `GET /sse` and `POST /sse/message`, its
    deprecated legacy SSE transport, as Notion's;
  - PayPal: `GET /sse` and `POST /sse/message`, its legacy SSE
    transport, as Notion's. Its `/sse` opens the legacy stream on any
    method, and only `GET` is pinned: a `POST /sse` from a client
    trying streamable HTTP first (`mcp-remote`'s default) would get a
    stream it can't read, while uninjected it gets the server's `401`. PayPal's sandbox-environment server,
    `mcp.sandbox.paypal.com`, runs its own OAuth server and isn't this
    claim's host;
  - Stripe: `POST /` and `GET /` only, its streamable HTTP served on
    the root (`/mcp` is a `404`). Its `DELETE /` isn't the transport's
    (a `404` from Stripe's API router, not the spec's `405`), so it
    isn't pinned: a `DELETE /` carrying the phantom (a captured agent
    closing its session) is refused by `other: deny` instead of
    reaching Stripe's `404`, and one carrying none goes as it came. A
    claim's routes hold on each of its upstreams, so `/` on
    `access.stripe.com` is a resource route too, a `404` there;
  - Atlassian: the three on `/v2/mcp` in place of `/mcp` (a `404`).
    Its `/v1/mcp` and `/v1/sse`, which Atlassian retires on
    2027-03-01, aren't pinned, and it serves no `/v2/sse`.

  `other: deny` refuses any other route called with the phantom. A path
  off the list goes uninjected as it came, so the server's `401` reaches
  the agent, whose own login there is captured by the host (below;
  Atlassian's isn't).
- **`bare`**: the same routes. An MCP client starts its own OAuth
  only on the server's `401`, so the broker puts the host's token on a
  call carrying none and the agent takes the server as one needing no
  login; with no credential granted the call goes as it came, the
  `401` included, and the agent's own login runs, captured by the
  host (below; Atlassian's isn't). A call
  carrying another bearer (an agent's earlier login in the sandbox) gets
  the host's in its place while a credential is granted
  ([decisions](decisions.md#bare-calls-on-a-claims-resource-routes)).
  The broker records the kind for the instance once it replaced one, and
  `run`, `rebuild` and `start` warn while the credential stays granted:
  the sandbox's token stays valid until revoked
  ([broker](broker.md#replaced-tokens)).
- **`revoke`**: where to revoke it, the provider first: `Linear:
  Settings → Security & access → Authorized applications, then Revoke
  access`; `Notion: Settings → Connections, then the connection's •••
  menu → Disconnect`; `Sentry: Settings → Account → Authorized
  Applications, then revoke the Sentry MCP app`; `Cloudflare: My
  Profile → Access Management → Connected Applications, then Revoke the
  MCP server's access`; `Intercom: Settings → Integrations → App
  Store, then Uninstall the Intercom MCP app` (both regions); `PayPal:
  Settings → Data & Privacy → Permissions you've given, then Remove
  the MCP server's access`; `Stripe: Settings → User settings → OAuth
  sessions, then the client's ⋯ menu → Revoke access`; `Atlassian:
  Account settings → Connected apps, then Remove access for the MCP
  client`.
- **`authRoutes`**: `GET /authorize`, `POST /token`, `POST /register`
  (Sentry's under `/oauth`: `GET /oauth/authorize`, `POST /oauth/token`,
  `POST /oauth/register`) on the resource host itself, where every
  server but Stripe's serves its OAuth endpoints; Stripe's on
  `access.stripe.com`, `GET /mcp/oauth2/authorize`, `POST
  /mcp/oauth2/token`, `POST /mcp/oauth2/register` and `POST
  /mcp/oauth2/revoke`, its revocation endpoint; Atlassian's none. The
  registration and token routes are the captured login's (below)
  whatever the grant; the authorize route is refused while a
  credential is granted and passed with none; the `/.well-known/`
  metadata `GET`s always pass ([broker](broker.md#policy)).
- **Brokered** (all but Atlassian's): an agent's own login from the
  sandbox (zidane's, Claude Code's, Codex's: *Codex*) is captured by
  the host, a second way to
  log in beside `devsandbox login`: `register` `https://<host>/register`,
  `authorize` `https://<host>/authorize`, `redirectUri` `loopback`,
  `token` `https://<host>/token` (all three under `/oauth` for Sentry),
  a `form` body, `revoke` the same token URL (RFC 7009, as every server
  but Stripe's serves it), `resource` `https://<host>/mcp`; Stripe's
  three under `https://access.stripe.com/mcp/oauth2/`, `revoke` its own
  `…/revoke` and `resource` `https://mcp.stripe.com`, as Stripe's
  metadata writes it; no account field, `hold` 300, as `anthropic`'s:
  the agent's code exchange waits on the home's confirmation. The
  broker answers the agent's registration with a phantom client (an
  agent naming a client metadata document registers nothing), the
  authorize URL the agent opens gets devsandbox's own client,
  registered from the host for the agent's loopback callback, and the
  agent's code exchange goes out with that client, its secret, the
  host's verifier and the `resource`. Once confirmed on the home, the
  login is stored as `devsandbox login` stores it, into the secret only
  the instance's profile uses (its own `<credential>@<profile>`, added
  when the granted credential's shared secret reaches other profiles
  too, or a new credential named after the kind, granted to the
  instance's profile, when none is granted; [broker](broker.md#policy)
  step 2); the agent gets phantoms and
  its refreshes are answered by the broker. Like `devsandbox login`,
  the captured login asks for the `/mcp` resource, whichever path the
  agent calls (Linear's `/mcp/readonly`, Notion's, Intercom's and
  PayPal's `/sse`, Sentry's `/mcp/{org}`). An agent's logout, a
  revocation on the token URL or any `POST` to Stripe's revocation
  endpoint, is refused, never forwarded,
  naming the claim's `revoke` text ([brokered
  login](broker.md#brokered-login)).
- **Slot**: `Authorization: Bearer {token}`; the phantom's prefix is
  `dsbx_mcp_linear_`, `dsbx_mcp_notion_`, `dsbx_mcp_sentry_`,
  `dsbx_mcp_cloudflare_`, `dsbx_mcp_intercom_`,
  `dsbx_mcp_intercom-eu_`, `dsbx_mcp_paypal_`, `dsbx_mcp_stripe_` or
  `dsbx_mcp_atlassian_`,
  the default start with the `:` as `_` and the
  kind's `-` kept. No
  feature needs the phantom: a bare call stands for it.
- **Login**: `devsandbox login mcp:linear` (or `mcp:notion`,
  `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`,
  `mcp:paypal`, `mcp:stripe`, `mcp:atlassian`) on the host, a
  `browser` login with
  no client of devsandbox's: it registers one per login at the registration
  endpoint (Atlassian's
  `https://auth.atlassian.com/VCeDsk8ZHncYF1g234fKtc4lNipbBhu3/dcr/register`),
  sends `resource` (`https://<host>/mcp`, Stripe's
  `https://mcp.stripe.com`, Atlassian's
  `https://mcp.atlassian.com/v2/mcp`)
  on the authorize, token and refresh requests, and first checks the
  pinned endpoints against the server's metadata at
  `/.well-known/oauth-protected-resource/mcp` (Stripe's at
  `/.well-known/oauth-protected-resource`, its authorization server's
  on `access.stripe.com`; Atlassian's at
  `/.well-known/oauth-protected-resource/v2/mcp`, its authorization
  server's on `auth.atlassian.com`)
  ([login](login.md#browser), [decisions](decisions.md#endpoints-pinned-checked-against-the-server)).
  Its `scope` is what the server's `401` challenge asks: `read write`
  for Linear, `default` for Notion, `mcp operator` for Intercom,
  `openid email` and five `https://uri.paypal.com/services/…` scopes
  (invoicing, reporting search, PayPal attributes, checkout payment
  resources, disputes) for PayPal,
  `user:read account:read` for Cloudflare, whose server adds `offline_access` (its refresh token)
  to every request itself and, for a request asking only the
  challenge's scopes, offers its least-access preset on its consent
  page, where the user can pick broader permissions. A call needing
  more gets Cloudflare's `insufficient_scope` step-up: as an HTTP
  `403` for most clients, answered by the broker's refusal naming
  `devsandbox login` ([broker](broker.md#the-call)); as a tool result
  for Codex, which then logs in again from the sandbox, captured by
  the host with the scope its URL asks.
  Sentry's challenge names none, so
  its `scope` is the metadata's `scopes_supported`, space-separated, as
  the MCP authorization spec falls back to (`org:read project:write
  team:write event:write alerts:write dashboard:read dashboard:write
  saved_query:read saved_query:write`), Stripe's names none either,
  so its `scope` is `mcp`, its metadata's one, and Atlassian's names
  none, so its `scope` is its metadata's 42, `offline_access` (its
  refresh token) among them. Sentry's remote server takes
  OAuth only, so its claim has no `paste`. Atlassian's takes a
  personal API token only as Basic auth (`email:token`), which the
  claim's bearer slot doesn't send, and a service account API key as
  a bearer, which would fit but needs an org admin to enable API-token
  auth, so its claim has no `paste` either
  ([status](../../status.md#parked)). PayPal's remote server takes
  an app's client-credentials access token, which lasts hours and has
  no refresh, so its claim has no `paste` either. Linear also takes a
  `paste` of a
  personal API key (`lin_api_…`), Cloudflare one of a Cloudflare API
  token (a user or an account token, which Cloudflare's docs name for
  its server), and Intercom one of an Intercom access token (a
  Developer Hub app's, which Intercom's docs name for its server), and
  Stripe one of a Stripe agent API key (a secret key created for an AI
  agent, the only key Stripe's docs name for its server), sent
  as the same bearer, for a key narrower than an
  OAuth grant; no `tokens.accept` holds a paste to a prefix, since
  `accept` applies to every login's token and the OAuth one has no
  prefix to name. The claim's `note`, shown before the
  login, says the login reaches every agent in every sandbox with no MCP
  config.
- **Refusal**: `mcp`, a JSON-RPC error with `"id": null`.

A feature's own claim on any of these hosts is refused (*How a feature wires a
built-in*); `access."mcp:linear".enabled = false` keeps one off a
sandbox. `builtin::tests` holds each claim's shape and version, and
checks its pinned endpoints against the live server's metadata when it
is reachable, the canary for a server that moved them.

### Codex

Read from Codex's source (`rust-v0.178.0`) and checked against a local
TLS server standing in for `mcp.linear.app`. Codex's MCP client routes
through `HTTPS_PROXY` and trusts the system bundle `run` installs the
member CA in (`commands::run::claims::install_trust`), so it needs
nothing beyond what every intercept instance gets;
`CODEX_CA_CERTIFICATE`, else `SSL_CERT_FILE`, applies to it as to its
model calls (*How a feature wires a built-in*).

- **Bare use**: a call answered `200` needs no login in Codex, so the
  host's token reaches its tool calls. `codex mcp list` still shows the
  server `Not logged in`: Codex derives that status from its own store
  and the server's OAuth metadata, which always passes, whatever its
  `GET /mcp` answers.
- **Captured login**: `codex mcp login <server>` never registers when the
  server's metadata takes client metadata documents, as Linear's,
  Notion's, Sentry's, Cloudflare's and PayPal's do: its authorize URL names Codex's CIMD client id
  (`https://chatgpt.com/oauth/codex/client.json`), which the broker
  accepts as the agent's client ([brokered login](broker.md#brokered-login)).
  Intercom's metadata takes none, so there Codex registers, answered
  with a phantom client as any agent's registration is. Its callback is a loopback `127.0.0.1:<port>/callback`; its refresh
  sends that client id and `resource`, answered by the broker. It keeps
  the phantoms in the keyring or `~/.codex/.credentials.json`.
- **Logout**: `codex mcp logout` deletes its own store and revokes
  nothing, so the broker's revocation refusal never comes into play.

## `anthropic`

Claude Code's provider (`src/credentials/builtin/anthropic.json`).

- **Hosts**: `api.anthropic.com`, the model host; `platform.claude.com`
  (token, revoke, the Console authorize page, the paste callback),
  `claude.com` (the claude.ai login's authorize page) and `claude.ai`
  (a flagged authorize page, the client metadata), all `auth`. A login
  from the sandbox is brokered: its code exchange to
  `platform.claude.com/v1/oauth/token` goes through the broker with the
  host's verifier and the home's confirmation
  ([brokered login](broker.md#brokered-login)). Claude Code's refresh
  there with the instance's refresh phantom is answered by the broker
  with the same phantoms, the home renewing the real token behind them
  ([refresh](broker.md#refresh)). Any other refresh is refused as
  `invalid_grant` naming `devsandbox login <secret>` (the secret a login
  from the instance would write, `anthropic` when none exists), and
  another claim's or instance's phantom as a `leak` naming nothing to
  do. Every other
  request there, another grant included, is refused in OAuth's shape
  naming `devsandbox login anthropic`; a malformed exchange or refresh
  body names only the field. The revoke endpoint is on
  `platform.claude.com`, so it is refused as an auth host and needs no
  `never` row.
- **Pass**: `GET platform.claude.com/v1/oauth/hello`, forwarded
  uninjected. Claude Code's interactive first start probes it and
  `api.anthropic.com/api/hello` (scoped in `client.read`) and exits
  with "Unable to connect to Anthropic services" unless both answer
  `200`. Once its onboarding state is saved (`hasCompletedOnboarding` in
  `<CLAUDE_CONFIG_DIR>/.claude.json`), it skips the probe.
- **Slot and tokens**: `Authorization: Bearer {token}`, OAuth only: no
  `x-api-key` slot, and `tokens.accept` is `sk-ant-oat`. The phantom's
  prefix is `sk-ant-oat01-dsbx_`: Claude Code takes a token as OAuth by
  its `sk-ant-oat` prefix, so a phantom looks like a real token and a
  token-shape scan must exclude the phantom table
  ([decisions](decisions.md#built-in-provider-claims)).
- **Login**: `devsandbox login anthropic` (or another name with `--kind
  anthropic`, or `--feature` of a feature wiring it) on the home: a paste
  of the token `claude setup-token` prints (`user:inference`, a year, no
  refresh), with no approval question, the claim's version recorded
  approved. The claim's `note`, shown before the paste and on a login
  request's confirmation, says so: pasted, only that token lasts and a
  `claude /login` access token expires within hours, a login Claude Code
  runs in a sandbox is brokered and renewed by the home, and a Claude
  subscription token's terms allow
  it only in Claude Code (using it from another agent is the user's call;
  Team and Enterprise plans are under commercial terms). The paste must
  start with `sk-ant-oat`; a phantom pasted back (its `sk-ant-oat01-dsbx_`
  prefix) is refused as a sandbox's placeholder. No `check` route: the
  token is stored unchecked.
- **Note** (`Pinned::note`, built-ins only): what `devsandbox login` and
  a login request's confirmation say about the provider's tokens. Not pinned: it stays out of the canonical
  form, so a wording edit keeps the version.
- **Refusal**: `anthropic`, Anthropic's error object.
- **Brokered**: Claude Code's production client id
  `9d1c250a-e61b-44d9-88ed-5944d1962f5e`; `authorize` on `claude.com`
  (`/cai/oauth/authorize`), `platform.claude.com` and `claude.ai`
  (`/oauth/authorize`); `redirectUri`
  `https://platform.claude.com/oauth/code/callback`; `token`
  `https://platform.claude.com/v1/oauth/token`, a `json` body;
  `account` `account.email_address` and `organization.name`; `hold`
  300. The open path rewrites a URL on its `authorize` endpoints to the
  host's challenge and the paste `redirectUri`, or refuses it, and the
  broker makes the code exchange with the host's verifier, holding the
  tokens up to 5 minutes for the home's confirmation, then answers
  Claude Code with the instance's phantom and a refresh phantom, whose
  refresh grants it answers itself
  ([brokered login](broker.md#brokered-login)). The confirmation shows
  the login's email and organization name as its account.
- **Scopes** (all on `api.anthropic.com`):
  - `model`: `POST /v1/messages` (a turn needs only this one),
    `POST /v1/messages/count_tokens`;
  - `models.read`: `GET /v1/models`, `GET /v1/models/{model}`;
  - `account.read`: `GET /api/oauth/profile`,
    `/api/oauth/claude_cli/roles`, `/api/oauth/account`,
    `/api/oauth/account/settings`, `/api/oauth/usage`;
  - `client.read`: `GET /api/hello`, `/api/claude_cli/bootstrap`,
    `/api/claude_code/settings`, `/api/claude_code/policy_limits`,
    `/api/claude_code_penguin_mode`.
  Every scoped route is one the client was seen to call or names in its
  binary.
- **Never**: `POST /api/oauth/claude_cli/create_api_key`, which returns
  a real API key for a Console login and is on the model host.
- **Other: deny**. Everything else on `api.anthropic.com` is refused in
  Anthropic's shape: the feature-flag and telemetry posts
  (`/api/eval/{key}`, `/api/event_logging/v2/batch`,
  `/api/claude_code/metrics`), the MCP connector directory
  (`/v1/mcp_servers`, `/api/directory/*`, `/api/artifacts/mcp`), the
  voice WebSocket (`/api/ws/speech_to_text/voice_stream`) and the
  Remote Control, bridge and cloud session families (`/v1/code/*`,
  `/v1/environments/*`, `/v1/sessions*`). Run offline against a proxy
  answering only `POST /v1/messages`, `POST /v1/oauth/token` and every
  `/hello` with `200`, and every other route with a `404`
  (`not_found_error`), Claude Code completes a turn in `-p` and the TUI;
  that run had file credentials (the fixture's `seen`). A pasted token
  alone covers `-p` and any config dir that finished onboarding: on a
  fresh config dir the TUI shows its theme picker and "Select login
  method" even with `CLAUDE_CODE_OAUTH_TOKEN` set, so it needs a
  brokered `/login` or a feature seeding its onboarding state
  (`hasCompletedOnboarding` in `<CLAUDE_CONFIG_DIR>/.claude.json`, which
  also skips the `/hello` probes). A second run, against a broker
  refusing under `other: deny` (`403` `permission_error`) with Claude
  Code's traffic-reducing env vars unset, had `/api/eval/*`,
  `/api/event_logging/v2/batch` and `/api/directory/*` refused, and a
  turn completed in `-p` and the TUI.
- **Not the claim's**: `downloads.claude.ai` (updates, plugins, the
  model catalog), `mcp-proxy.anthropic.com`, the Datadog intakes,
  `raw.githubusercontent.com` and `api.github.com` go out as any other
  egress of the sandbox.

`broker::anthropic_claim` holds the claim to the calls Claude Code makes
(the fixture lists those an offline run captured and those found only
in its binary, each with the verdict it must get): every scoped one is
injected, every unnamed one refused under `other: deny`,
`create_api_key` refused as `never`, every auth host call refused in
OAuth's shape but the token endpoint, brokered as the login's exchange
(a refresh grant to it is the broker's to answer, after the body is
read), the
hello probe forwarded uninjected without the phantom
and refused as a leak with it, a call a turn needs is scoped or passed,
every scoped or passed route is one some fixture call needs, and no
scoped route is shadowed by another scope's.

## `chatgpt`

Codex's provider with a ChatGPT login (`src/credentials/builtin/chatgpt.json`).
Its routes are read from Codex's source (`rust-v0.174.0`), not from a run.

- **Hosts**: `chatgpt.com`, the model host (the model API under
  `/backend-api/codex`, the account API under `/backend-api/wham`);
  `auth.openai.com` (authorize, token, device, revoke), `auth`. Codex's
  device login (`codex login --device-auth`) is brokered: its user
  code, its poll and its code exchange go through the broker, the
  sandbox holding only phantoms of the handle, code and verifier, and
  the login is confirmed on the home ([device
  login](broker.md#device-login)). Every other request there is refused
  in OAuth's shape, phantom or not, naming the claim's
  `browserRefused.hint` (log in with `codex login --device-auth`): the
  device sign-in page and callback, and the revoke. At the token
  endpoint the browser login's code exchange is refused for its
  `redirect_uri` (not the device callback), its API-key token exchange
  (`requested_token=openai-api-key`, which mints a real key) as another
  grant, and a refresh that isn't JSON. Codex's refresh (JSON, with its
  `refresh_reason`, when its access token's `exp` is within 5 minutes,
  after a 401, or forced) is answered by the broker
  ([refresh](broker.md#refresh)). Codex revokes on
  `codex logout` and before every `codex login`, best-effort: a refused
  revoke is logged and the login goes on, so the revoke endpoint needs
  no `never` row and no answer of its own. Codex prints a code
  exchange's `error_description`; it reads no body of a refused device
  user-code or poll.
- **Slot and tokens**: `Authorization: Bearer {token}`. Codex also sends
  `chatgpt-account-id`, passed as sent. No `tokens`: nothing is
  pasted. The phantom's prefix is
  `dsbx_chatgpt_`, base64url's alphabet, so it can be a JWT phantom's
  signature segment ([decisions](decisions.md#jwt-phantoms)); Codex never
  decodes the signature, so its length doesn't matter.
- **Login**: `devsandbox login chatgpt` (or another name with `--kind
  chatgpt`, or `--feature` of a feature wiring it) on the home: the
  claim's one login, `openai-device` with `page`
  `https://auth.openai.com/codex/device` (the page Codex prints), is
  OpenAI's device login as `codex login --device-auth` runs it, against
  the claim's `brokered` endpoints ([login](login.md#openais-device-login)),
  stored as a brokered login's record is: `json`, its id token's claims
  kept, renewed by the home. No approval question, the claim's version
  recorded approved; the claim's `note` says the login is that device
  sign-in and a login Codex runs in a sandbox is brokered. Or Codex's own
  device login in a sandbox, brokered. No `check` route: the token is
  stored unchecked. With that login on the home, a Codex instance `run`
  afterwards starts logged in: the codex feature's `auth.json` phantom
  file is filled from it (*How a feature wires a built-in*), so Codex
  neither logs in again nor asks the home to replace the login.
- **Brokered**: Codex's client id `app_EMoamEEZ73f0CkXaXp7hrann`; no
  browser login; `device` with `usercode`
  `https://auth.openai.com/api/accounts/deviceauth/usercode`, `poll`
  `https://auth.openai.com/api/accounts/deviceauth/token` and
  `redirectUri` `https://auth.openai.com/deviceauth/callback`; `token`
  `https://auth.openai.com/oauth/token`, a `form` body, `refreshBody`
  `json` (Codex's code exchange is a form, its refresh JSON); no `account`
  fields, `accountClaims` `email` and `https://api.openai.com/auth` →
  `chatgpt_account_id` (the confirmation shows the login's email and
  ChatGPT account); `accountId` that same `chatgpt_account_id` path, the
  `{accountId}` of a phantom file; `hold` 300, past Codex's exchange, which sets no
  response timeout. The login request holds the tokens; confirmed,
  Codex gets JWT phantoms of its access and id tokens (their claims,
  `exp` and `https://api.openai.com/auth`, are the real ones'; the
  markers are the instance's phantom and its id phantom) and a refresh
  phantom, and writes them to its `auth.json`
  ([brokered login](broker.md#brokered-login)). The record is stored
  in the `json` encoding, renewed as Codex would renew it. Codex's
  refresh with the refresh phantom gets fresh JWT phantoms of the
  current real access token and of the kept id claims (updated from the
  `id_token` of each renewal), the same refresh phantom and the real
  token's remaining life: Codex refreshes again only when that real
  token nears its end, which is when the home renews it. Codex reads
  every field of a refresh answer as optional and keeps what it had for
  one missing; an `id_token` there must parse, which a JWT phantom does.
- **Browser login refused** (`browserRefused`): Codex's browser login
  (`codex login`) opens `https://auth.openai.com/oauth/authorize` with
  the sandbox's own challenge and a `redirect_uri` on its
  `127.0.0.1:1455` (or `1457`); opened as is, the opener would forward
  that callback into the instance, handing it a code it can redeem. The
  opener refuses that URL, naming `codex login --device-auth`
  ([decisions](decisions.md#device-login-only-from-a-sandbox)).
- **Refusal**: `json` at `error.message`, which Codex prints for a
  refused request (`unexpected status 403 Forbidden: <error.message>`).
- **Scopes** (all on `chatgpt.com`):
  - `model`: `POST /backend-api/codex/responses` (a turn over SSE,
    once the WebSocket fell back), `GET /backend-api/codex/responses`
    (the WebSocket handshake), the claim's one `websocket` route;
  - `models.read`: `GET /backend-api/codex/models`;
  - `account.read`: `GET /backend-api/wham/accounts/check` (Codex's
    workspace routing: refused, the TUI exits at start and a turn never
    reaches `/responses`), `/backend-api/wham/usage`,
    `/backend-api/wham/rate-limit-reset-credits`;
  - `client.read`: `GET /backend-api/wham/settings/user` (read every
    turn).
  Every scoped route is one a session calls.
- **WebSocket**: Codex opens `wss://chatgpt.com/backend-api/codex/responses`
  at start (a prewarm) and keeps it across turns, offering
  `permessage-deflate`, with `OpenAI-Beta: responses_websockets=2026-02-06`,
  the `Authorization` phantom and `chatgpt-account-id`. The broker injects
  the handshake and relays the session ([broker](broker.md#websockets)):
  Codex's frames are JSON text and carry no credential. A `401` on the
  handshake makes Codex refresh and connect again, a `426` switches it to
  SSE for the session, and any other refusal fails the turn. It sends no
  ping of its own (it answers the server's), fails a turn whose stream
  is silent for 5 minutes, and connects again at its next turn when its
  socket closed between turns, so the broker's 5-minute idle bound costs
  it one handshake, and its 1-hour session bound one too, or a retried
  model response when it falls mid-turn.
- **Never**: `POST /backend-api/accounts/switch-workspace-token` (a real
  access token for another workspace), `POST
  /backend-api/wham/remote/control/server/enroll` and `/refresh` (a
  remote control token).
- **Other: deny**. Everything else on `chatgpt.com` is refused: what a
  session also calls, each best-effort in Codex (the analytics events,
  the apps MCP server `/backend-api/ps/mcp`, the installed plugins, the
  security setup notice, a plugin's entitlement check
  `/backend-api/accounts/verified_access`); the image tool, on by
  default for paid plans, whose `POST /backend-api/codex/images/generations`
  and `/edits` the model calls; the business, edu and enterprise plans'
  config bundle (`/backend-api/wham/config/bundle`), fetched at start;
  and what only a user action or a non-default feature calls
  (connectors, plugin installs, cloud tasks, voice, memories, the git
  sites).
- **Not the claim's**: `ab.chatgpt.com` (metrics), Sentry's intake
  (feedback), `api.github.com` and `formulae.brew.sh` (the update check)
  go out as any other egress of the sandbox.

`broker::chatgpt_claim` holds the claim to the calls Codex makes (the
fixture lists those a session, a login and a logout make, and those only
a user action, a non-default feature or another plan does, each with the
verdict it must get): every scoped one is injected, every unnamed one
refused under `other: deny`, every `never` one refused as `never`, every
auth host call refused in OAuth's shape naming the hint but the device
login's user code and poll and the token endpoint, each decided as the
brokered login's call for its endpoint (Codex's JSON refresh passing
the broker's check of its body too), a call the start
or a turn needs is scoped, the WebSocket handshake (an `upgrade` call)
read only by an upgradable head read, on a `websocket` route and
injected, every scoped, `never` and `websocket` route one some fixture
call is, and no scoped route shadowed by another scope's.
