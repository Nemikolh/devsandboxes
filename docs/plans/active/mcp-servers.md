# MCP servers

Status: in progress, rollout steps 1-5 built and checked live; next,
step 6 (*Rollout*). Native claims for hosted MCP servers from a
list devsandbox ships (Linear, Notion, Slack, Sentry, …), so an agent's
MCP OAuth token lives on the host and the broker spends it. Reverses the
rejection of MCP tokens at home in
[Claims in feature metadata](../../architecture/credentials/decisions.md#claims-in-feature-metadata).
Builds on the [broker](../../architecture/credentials/broker.md)'s
intercept mode, the [login](../../architecture/credentials/login.md)
flows and the native claims of [npm-registry](npm-registry.md).

## Goal

- An agent in a sandbox (Claude Code, Codex, zidane, `mcp-remote`, any
  MCP client) uses a listed server with its token on the host only. The
  agent's MCP config names the vendor's own URL, unchanged: no agent,
  feature or checked-in `.mcp.json` needs devsandbox-specific config.
- One host login per server and profile (`devsandbox login mcp:linear`)
  reaches every sandbox the profile grants, with no rebuild.
- With no host login, an agent's MCP use is as today (its own OAuth, its
  token in the sandbox).
- Not in the first rollout: a server off the list, by URL (*Rollout*,
  last step). Out of scope: stdio servers' own vendor-API tokens (an
  `@notionhq/notion-mcp-server` with `NOTION_TOKEN` calls
  `api.notion.com`: an API claim, the `github` / `sentry` model);
  Claude's connectors through `mcp-proxy.anthropic.com` and Codex's
  apps MCP server, which ride the model logins
  ([providers](../../architecture/credentials/providers.md)).

Today every agent keeps these logins in the sandbox, each in its own
store: zidane in its config dir, Claude Code in `~/.claude`, Codex in
`~/.codex`, `mcp-remote` in `~/.mcp-auth`. Most are workspace-wide
tokens (Linear, Notion, Slack, Atlassian), at least as wide as gh's.

## Why the rejection doesn't hold for a list

The rejection's reasons, against built-in claims, one per server:

- a credential name or kind can't hold `:`
  (`credentials::check_name`, `claim::check_kind`): both accept one
  namespace, `mcp:`, so the kinds are `mcp:<server>` (`mcp:linear`,
  `mcp:notion`) and `devsandbox login mcp:linear` names one. Names
  are keys in the home's files only, never a path or an env var;
- one claim per kind allows one server per instance
  (`credentials::instance::select`): one kind per server;
- upstreams from a login rework the claim contract: each server's hosts,
  resource paths and auth endpoints are pinned in its built-in JSON
  (`src/credentials/builtin/`), versioned by `Claim::version` like
  `anthropic.json`; nothing comes from the login;
- "a leaked MCP token is that server's account, leakage the user
  accepts": the user doesn't, and the tokens are workspace-wide.

## Every agent: answer before the 401

Every MCP client found starts OAuth only on a `401` from the server: the
TypeScript SDK's `StreamableHTTPClientTransport`, Claude Code (or an
explicit `/mcp` login), Codex (an explicit `codex mcp login`). None does
it on a `200` to `initialize`. So the broker intercepts the server's
host and puts the host's token on a request that carries none. The
server answers, and the agent takes the server as one that needs no
login, stores nothing and needs no change.

That needs each agent to route the host through `HTTPS_PROXY` and trust
the member CA. devsandbox already does both for every intercept
instance: `credentials::instance::intercept_env` (`HTTPS_PROXY`,
`NODE_USE_ENV_PROXY`, `NODE_EXTRA_CA_CERTS`, …) and
`commands::run::claims::install_trust` (the system store). What each
agent does with them, for MCP traffic, is to be checked per agent
(*Rollout*, step 4):

- Claude Code documents the proxy and CA variables for MCP sign-in;
  tool calls after it, unconfirmed;
- Codex: honors `HTTPS_PROXY` and the system store, checked
  ([providers](../../architecture/credentials/providers.md#codex));
- zidane (Bun) and `mcp-remote` (Node, through `NODE_USE_ENV_PROXY`):
  unconfirmed.

A client that ignores the proxy goes direct, gets the `401` and logs in
in the sandbox: the limit of
[Credentials, not the network](../../architecture/credentials/decisions.md#credentials-not-the-network).

### Injection without a phantom

Today the phantom is the only trigger (broker.md *Policy*, step 4;
`broker::policy::decide`): a call with no phantom goes upstream
uninjected. A pinned claim field (name to pick, `inject.bare`) makes a
call on the claim's resource paths with no `Authorization` count as
carrying the instance's phantom; the instance is known from the
connection (`Service::open_intercept`), not the token. A phantom is
still minted, as for every claim (`instance::plan`), and written
nowhere unless a feature wires it.

- Why it's safe: the phantom sits in the sandbox's env or files,
  readable by every process there, so a bare call gains nothing a
  process in the sandbox can't already get. A browser's call is still
  refused (`broker::guard::refuse_browser`).
- Rejected: a phantom in each agent's MCP config (Claude Code's
  `headers`, Codex's `bearer_token_env_var`), since it is per agent
  and a repo's checked-in `.mcp.json` doesn't have it. Also rejected: a
  devsandbox MCP gateway on a loopback URL, which rewrites every
  agent's config.

### Foreign tokens are replaced while granted

A call carrying a token that isn't the phantom is the user's own today
(forwarded uninjected). On these claims, while a credential is granted
to the instance, a call on the resource paths carrying any other bearer
gets the host's in its place; another claim's or instance's phantom
stays a `leak`. With no credential granted, the user's own token goes
as today.

- Why: such a token is an agent's login from the sandbox before the
  host login, and replacing it is what moves that agent onto the host's
  credential without touching its store. It matches refusing the auth
  routes while granted: the host login is the one the user chose.
- Rejected: forwarding it as the user's own, which keeps the sandbox
  login in use and refreshed there until the user finds and deletes it.

A replaced token still sits in its agent's store, readable by anything
in the sandbox, and its refresh token stays valid at the vendor until it
expires or the user revokes the grant; deleting the file doesn't revoke
it. So `run` (and `start`, `rebuild`) warns, per server with a granted
credential, where to revoke it: the broker records each server it
replaced a token for, per instance incarnation, so it sees every
agent's, whatever its store (built: `credentials::replaced`).

### Auth on the resource host

Linear, Notion, Sentry, Cloudflare, Intercom and PayPal serve
`/authorize`, `/token`, `/register` and the `/.well-known/` metadata on
the MCP host itself, while `auth` is per upstream host today
([claims](../../architecture/credentials/claims.md), *Fields*). These
claims need auth routes on a resource host, the mechanism
[npm-registry](npm-registry.md) plans (*Minting and login*),
built here first and reused by npm.
The routes are refused while a credential is granted and passed without
one, so the in-sandbox login of *Goal* keeps working. The `GET`s of the
protected-resource and authorization-server metadata always pass.

### No credential, broken, refused

As npm's native claim (*Native claims*):

- no credential: relayed as is, the `401` included, so the agent's own
  OAuth runs as today;
- broken (version unrecorded, config unreadable, …): an upstream `401`
  becomes the broker's refusal naming the fix;
- injected and answered `401` (a revoked grant, Notion's `invalid_grant`
  on a refresh): `Renewer::after_401`, then a refusal naming
  `devsandbox login mcp:<server>`, never the bare `401`, which would
  start an in-sandbox login into refused auth routes;
- `403` with `insufficient_scope`: a refusal naming the login with the
  scope the server asked for.

Refusals use the `mcp` shape, unused today (`claim::Refusal::Mcp`,
`broker::refusal::Refusal::body`). Its `"id": null` stays: on a
non-2xx answer an MCP client (the TypeScript SDK's transport) reports
the HTTP status and body text rather than matching a JSON-RPC id, so
the broker never reads a request's body for it (checked per client in
step 4).

## Login on the host

`devsandbox login mcp:<server> [--profile p]`, following the MCP
authorization spec (revision 2026-07-28): protected resource metadata
(RFC 9728), authorization server metadata (RFC 8414), registration
(pre-registered, then Client ID Metadata Documents, then dynamic client
registration, RFC 7591, deprecated but common), PKCE S256, `resource`
(RFC 8707) on the authorize and token requests, and `iss` checked on
the callback (RFC 9207). devsandbox's `browser` login
(`credentials::oauth::browser::login`: auth code, PKCE, loopback
redirect) covers the flow. It lacks:

- `resource`, pinned per server, on authorize, token and refresh
  requests;
- registration: dynamic registration, once per login with the
  listener's exact loopback redirect, since servers such as Cloudflare's
  `workers-oauth-provider` match redirect URIs exactly. The registered
  `client_id` (and secret) is stored with the credential and reused for
  refresh. A client metadata document on `devsandboxes.com` waits for a
  server that needs it (step 7): every first-tier server takes dynamic
  registration, and the document's loopback redirect rules are unclear;
- endpoints pinned, not discovered: the login fetches the live metadata
  only to check it still names the pinned endpoints, and fails naming a
  devsandbox upgrade when a server has moved;
Servers that take a static bearer (Linear API key, GitHub PAT, Stripe
and Cloudflare keys, Atlassian service key) list `paste` in their
claim's `login`, as `anthropic` does, for users who want a narrower key
than an OAuth grant: nothing to build.

Refresh is the existing `Renewer` (`credentials::oauth::refresh`). Its
one refresher per credential, under the store's lock, is what Notion's
rotation needs: replaying an old refresh token there can revoke the
grant.

## A login started in the sandbox, captured by the host

An agent's own MCP login from the sandbox (zidane's, Claude Code's)
becomes the host's credential, as Claude Code's `anthropic` login
already does ([Brokered login](../../architecture/credentials/decisions.md#brokered-login)),
so it is a second way to log in, beside `devsandbox login mcp:<server>`.
The broker swaps the agent's client for devsandbox's, so the vendor
only ever sees devsandbox's:

1. The agent's `POST /register` (an auth route) is answered by the
   broker: a **phantom client** (`client_id` minted for the instance,
   no secret), its `redirect_uris` loopback only. Nothing reaches the
   server.
2. The authorize URL the agent opens names the agent's client. The
   opener's rewrite (`broker::logins::rewrite`) registers devsandbox's
   own client at the server, from the host, for the agent's loopback
   redirect, then puts that `client_id`, the host's `code_challenge`
   and the claim's `resource` in the URL. The redirect stays the
   agent's loopback: the opener forwards it into the container
   (`open::forward_loopbacks`), and the code it delivers is useless
   without the host's verifier. The URL must name the instance's
   phantom client or a client metadata document (CIMD) client id, the
   agent's public identity (Codex's, which never registers); either is
   replaced by devsandbox's client, and any other `client_id` is
   refused.
3. The agent's code exchange goes through the broker, which puts in the
   real client (and secret), the host's verifier and `resource`, and
   stores the tokens at home as `devsandbox login` would: devsandbox's
   client, granted to the instance's profile, confirmed on the host
   first. The agent gets phantoms; its calls are then phantom calls and
   its refreshes are answered by the broker.
4. An agent's revocation (its logout: RFC 7009, which Linear and Notion
   serve on `/token`) is refused by the broker, never forwarded: an
   agent's logout never revokes the host's login.

## The list

From vendors' docs and live metadata, December 2026. "?" means
unconfirmed.

| kind | resource | auth server | registration | static bearer |
|---|---|---|---|---|
| `mcp:linear` | `mcp.linear.app` `/mcp` (`/mcp/readonly`) | same host | DCR, CIMD | API key |
| `mcp:notion` | `mcp.notion.com` `/mcp` | same host | DCR, CIMD | ? |
| `mcp:sentry` | `mcp.sentry.dev` `/mcp`, `/mcp/{org}[/{project}]` | same host | DCR, CIMD | ? |
| `mcp:atlassian` | `mcp.atlassian.com` `/v2/mcp` | `auth.atlassian.com` | DCR | service key, API token (Basic) |
| `mcp:cloudflare` | `mcp.cloudflare.com` `/mcp` (the per-product `*.mcp.cloudflare.com` servers parked) | same host | DCR, CIMD | API token |
| `mcp:stripe` | `mcp.stripe.com` `/` (`POST`, `GET`; `/mcp` a `404`) | `access.stripe.com` `/mcp/oauth2/` (auth routes, not `auth`; its own revocation endpoint) | DCR | agent API key (secret and non-agent restricted keys refused from 2027-01-11) |
| `mcp:intercom`, `mcp:intercom-eu` | `mcp.intercom.com`, `mcp.eu.intercom.com` `/mcp`, `/sse` (each its own OAuth server, so one kind per region; no AU server) | same host | DCR | access token |
| `mcp:paypal` | `mcp.paypal.com` `/mcp`, `/sse` (`/http` gone, a `404`; `mcp.sandbox.paypal.com` its own OAuth server) | same host | DCR, CIMD | client-credentials bearer? |
| `mcp:slack` | `mcp.slack.com` `/mcp` | `slack.com` | registered app, confidential | ? |
| `mcp:github` | `api.githubcopilot.com` `/mcp/` | `github.com/login/oauth` | registered app | PAT |
| `mcp:asana` | `mcp.asana.com` `/v2/mcp` | `app.asana.com` | registered app, confidential | ? |
| `mcp:figma` | `mcp.figma.com` `/mcp` | `api.figma.com` | catalog only? | ? |
| `mcp:vercel` | `mcp.vercel.com` | `vercel.com` | CIMD or reviewed client | none |

What shapes the claims:

- Sentry, GitHub and Atlassian publish their resource metadata only
  path-scoped (`/.well-known/oauth-protected-resource/<path>`).
- A Linear token covers one workspace, and Sentry's paths pin an org or
  a project, so two workspaces are two credentials, picked by
  `access."mcp:<server>".credential` as npm's `access.npm.credential`.
- Slack, Asana and GitHub need a registered app, and Slack's and Asana's
  are confidential clients. A secret shipped in an open-source binary
  isn't one, so there the user brings an app (`--client-id`,
  `--client-secret`, as for `github`), or pastes a token where the
  server takes one.
- Atlassian's `/v1` endpoints move to v2 tools on 2027-03-01; only `/v2`
  is pinned.
- `mcp:github` is its own kind, not the `github` claim, whose repo
  fences can't read a JSON-RPC body.

## Which sandboxes

Native, as npm's: `run` wires the claims with no feature, under npm's
skip conditions (*When `run` wires it*: not unix, no helper, a proxy
from any layer, …) but without its image condition, since MCP clients
aren't tied to an image fact. Every listed server's host is wired in
every such sandbox, credential or not. Grants follow the profile
(`Entry::profiles`); `access."mcp:<server>".enabled = false` opts a
sandbox out.

- Why: a login after `run` then needs no rebuild or `start`. The cost,
  every call to a listed host going through the broker, is small: MCP
  calls are an agent's tool calls, not bulk traffic.
- Rejected: wiring only the servers the home holds a credential for,
  which needs a `start` after each login.

## Policy

In the first rollout, the resource paths only: streamable HTTP's `POST`,
`GET` and `DELETE`, and the legacy SSE paths where a listed server
still serves them. `other: deny`. No per-tool fence: the tools are the
server's API and the token is the user's. Later, one of these:

- a per-tool policy read from JSON-RPC `tools/call`
  (`access."mcp:<server>".tools`);
- presence asks on writes;
- a vendor's read-only resource (Linear's `/mcp/readonly`, GitHub's
  `/readonly`) chosen with a pinned `rewrite`.

The broker streams SSE (`broker::redact::Redactor` holds only a
possible-secret tail), but `broker::upstream::IDLE` (300 s) cuts a
silent stream. Streamable HTTP's `GET` notification stream can idle
longer: either clients reconnect (to check per client), or MCP claims
get a longer bound. The broker's HTTP/1.1-only limit doesn't matter
here.

## Rollout (proposed)

1. Claim contract and broker: bare injection, foreign tokens replaced
   while granted, auth routes on a resource host, an injected call's
   `insufficient_scope` answered by a refusal.
2. Login: `mcp:` names, `resource` in the browser login and refresh,
   dynamic registration with the registration stored, the pinned
   endpoints checked against the server's metadata.
3. Native wiring: the `builtin::NATIVE` npm-registry's step 1
   describes, shipped here; npm, later, reuses it and the auth routes.
4. `mcp:linear` and `mcp:notion`, each checked against Claude Code,
   zidane and `mcp-remote`: recorded calls per agent as in
   `tests/fixtures/agents/`, plus docker tests with each agent's proxy
   and CA use; the broker's record of replaced tokens and `run`'s
   warning. Then Codex, once both work: its MCP client honors
   `HTTPS_PROXY` and the system store, so it needs no wiring of its
   own; its CIMD client is accepted in the captured login. Checked live:
   a host login lists Linear's tools in Codex, `codex mcp login` is
   captured as the host's and `codex mcp logout` leaves it.
5. A login started in the sandbox, captured by the host (above),
   turned on for `mcp:linear` and `mcp:notion`.
6. The rest of the dynamic-registration servers.
7. The registered-app servers (Slack, GitHub, Asana, Figma, Vercel),
   with a user-supplied app or a pasted token, and the client metadata
   document for servers that take only that.
8. A server off the list, by URL: config-supplied upstreams, the same
   change npm-registry's step 11 needs.

On shipping, the rejection in *Claims in feature metadata* is rewritten
and the status limitation on MCP logins goes.

## Parked

- A devsandbox-registered app for the registered-app servers, its code
  exchange behind a devsandbox service: spares users their own app, but
  puts a service in the path.
- Reading the agents' own stores at `run` to warn before any call:
  each agent keys its store its own way (zidane's
  `<config dir>/mcp-credentials.json` by its own server names, not
  hosts), so it is per-agent parsing that breaks with their releases,
  while the broker's record already catches every agent's old login on
  its first call.
