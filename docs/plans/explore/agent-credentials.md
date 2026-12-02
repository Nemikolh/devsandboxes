# Agent credentials

Status: explored, not agreed. Any coding agent: Claude Code, Codex and
zidane first, MCP clients through the same mechanism. Needs
[credential-broker](../active/credential-broker.md) (intercept mode,
permission requests, `CRED` over the fleet); its GitHub side is
[github-and-sentry-access](../active/github-and-sentry-access.md). Design
and diagrams: [Credentials and access](../../../site/src/content/architecture/secrets.mdx),
*zidane and other agents* (to be rewritten with this plan).

## Goal

- An agent is logged in with nothing redeemable in the sandbox: no model
  key, no OAuth access or refresh token, no authorization code it could
  exchange itself.
- The user logs in the way their tool normally does (`/login` in Claude
  Code, `codex login --device-auth`, zidane's own login, an MCP client's
  OAuth), and devsandbox needs no login code per tool: a provider is claim
  data.
- Whatever the agent does with other credentials (gh, git, sentry, MCP
  servers) is bounded by its instance, like anything else in the sandbox.
- When it hits the edge of its scope it can tell, wait, and carry on.

`devsandbox login <credential>` on the home stays: the strict path, where
not even the login's front channel touches the sandbox.

## The agents

Seen in public docs and client code; each is a spike item before its
claim is written.

| | Claude Code | Codex | zidane |
|---|---|---|---|
| model upstream | `api.anthropic.com` | `chatgpt.com/backend-api/codex` (ChatGPT login), `api.openai.com` (key) | both, per provider |
| login | browser OAuth, code pasted back; `setup-token` (long-lived, no refresh) | browser OAuth (callback on `localhost:1455`) or `--device-auth` | browser OAuth per provider |
| token endpoints | `platform.claude.com/v1/oauth/token` (moved from `console.anthropic.com`; `auth.claude.com` documented) | `auth.openai.com/oauth/token`, rotating refresh tokens | Anthropic's and OpenAI's |
| where it keeps tokens | `$CLAUDE_CONFIG_DIR/.credentials.json`, or `CLAUDE_CODE_OAUTH_TOKEN` | `$CODEX_HOME/auth.json` (`id_token`, `access_token`, `refresh_token`, `account_id`) | `credentials.json` in its config dir |
| decodes its tokens | no | `chatgpt_account_id` from the JWT, `ChatGPT-Account-Id` header | ChatGPT's, as Codex |
| routes that mint a real secret | `api/oauth/claude_cli/create_api_key` | the token exchange for an API key (`requested_token=openai-api-key`) | none seen |
| transport | SSE | a WebSocket per response, HTTP fallback | SSE |

Base-URL mode (`ANTHROPIC_BASE_URL`) turns off Claude Code's first-party
features (Remote Control among them), so every agent's model provider is
claimed in intercept mode: the destination stays the provider's host.

## Brokered login

The tool runs its own login. devsandbox holds the parts that make it
redeemable.

1. **The front channel goes through the host.** The tool opens the
   authorize URL with `xdg-open` (the helper's opener, `open::decide`,
   to the host, `serve::opens::route`). For a URL on a provider claim's
   authorize endpoint, the host records the instance, the sandbox's
   `code_challenge` and `state`, makes a verifier of its own and opens
   the URL with its challenge in place of the sandbox's. The code the
   provider issues is bound to the host's verifier: whoever reads it in
   the sandbox (a pasted code, a callback) can't redeem it.
2. **The exchange goes through the broker.** The tool posts the code and
   its own verifier to the token endpoint, intercepted. The broker finds
   the flow by `S256(verifier)` among the instance's recorded challenges
   (another instance's flow reads as none), swaps in the host's verifier,
   and forwards. A code exchange matching no recorded flow is refused: a
   code from the attacker's own browser, its own PKCE pair, never reaches
   the store. So is a URL opened outside the opener (copied by hand): the
   refusal says to open it through the tool's link, or to use `devsandbox
   login`.
3. **The home confirms before it stores.** The tokens are held, not
   stored, until the user confirms on the home (or an approver, step 4b):
   a permission request of its own kind showing the instance, the target
   credential and the account the tokens belong to (read from the
   `id_token`, or a profile call the home makes itself). An existing
   entry is never overwritten without this; a new credential's name is
   picked there. Answered only by "once", never by a rule, signed policy
   or a container. One pending login per credential: a second instance's
   joins it or waits.
4. **The tool gets phantoms.** The broker answers the exchange with the
   token response rewritten: `access_token`, `refresh_token` and
   `id_token` become phantoms of the instance (*Phantoms*), `expires_in`
   kept. The tool writes them where it always does.
5. **Device flow** is the same with the device code: the broker rewrites
   the device authorization response so `device_code` is a phantom, the
   user code shown as is, and swaps it back on each poll. The sandbox
   never holds a device code it could poll with.
6. **Refresh** is answered by the broker, never forwarded: a refresh
   grant carrying the instance's phantom refresh token gets fresh
   phantoms (a JWT phantom with a fresh `iat`/`exp`), and the home
   renews the real token behind them, as for every credential
   (credential-broker, *Lifetimes*). A rotating refresh token has one
   holder: the home.

What the sandbox holds at every point: its `code_challenge` and
verifier (useless without the host's), a code or device code it can't
redeem, then phantoms.

**Fail closed.** A provider claim lists its auth hosts (authorize, token,
device, registration, revoke, as hosts, not paths). An instance with
that provider granted gets every connection to them intercepted; a
request there that the claim doesn't name (an endpoint that moved, a new
grant type) is refused rather than forwarded. A token-shaped value (the
provider's prefixes, its issuer's JWTs) in a response the broker didn't
rewrite, or in a tool's token file `devsbd` watches, is a leak: logged,
the credential flagged, the instance told. A client that ignores the
proxy env still reaches the provider directly: the guarantee is that no
redeemable secret is in the sandbox to send, not that nothing leaves.

**Deny by default.** A provider claim's scope table allows the model
routes, the token endpoint's brokered grants, and the reads its client
needs to start (account, usage, models); everything else on its hosts is
denied. Routes that mint a credential (`create_api_key`, the API-key
token exchange) or revoke one (a revoke endpoint the broker would sign
with the real token) are `never`: a logout revokes the instance's
phantoms locally.

## Provider claims belong to devsandbox

Two agents in one sandbox (Claude Code and zidane) would both claim
`api.anthropic.com` in intercept mode, which `run` refuses. So the
provider claims (`anthropic`, `chatgpt`, `mcp:<server>`) ship in
devsandbox, and an agent feature names the one it uses with its own
wiring: the env var or token file the phantoms go to, its format, the
phantom prefix. Several agent features share one provider claim, one
wiring each; "one feature per instance claims a credential"
(credential-broker, `credentials.toml`) becomes one claim, many wirings.

- A built-in claim is the home's own code, so its version (still the
  hash of its pinned part, `Claim::version`) needs no separate approval;
  a release that changes it changes the version, and instances pin the
  one they ran with, as today.
- A provider is opt-in per credential at the home: a credential is
  granted to profiles, and an `anthropic` credential from a consumer plan
  carries a note at `devsandbox login` and at the confirmation that its
  terms allow it only in Claude Code. Using it from another agent is the
  user's call, never a default.
- `devsandbox login` on a provider claim runs the same claim data on the
  host (`Login::Browser`, `Login::Device`) for the strict path, or takes a
  paste (Claude Code's `setup-token`, a static credential with no
  refresh).

## Phantoms

Tokens arrive mid-life, so phantoms do too: per instance, per credential,
one phantom per token kind (access, refresh, id, device code), minted at
the exchange, kept on the instance with the rest (credential-broker,
*Phantoms*) and dropped at `rm`, a re-login replacing them. A JWT-shaped
phantom copies the real token's non-secret claims (the account id, plan,
`iss`, `aud`) unsigned, with its own `iat`/`exp`, and is known by the
table like any phantom. Each instance's agent config dir is its own (a
`${devcontainerId}` volume), so no instance reads another's phantoms:
`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, zidane's config and state dirs.

## Streams and transports

- Responses (SSE) pass through unbuffered; a hop home adds to the first
  byte only. A stream cut mid-response ends with an error event in the
  provider's shape and its transient type (Anthropic's
  `overloaded_error`), never a hang. A home upgrade cuts every in-flight
  turn until the broker keeps open streams across a handoff
  (credential-broker, *Open questions*): that handoff comes before model
  traffic is brokered by default.
- Codex streams each response over a WebSocket and falls back to HTTP
  when the upgrade is refused; some refusal shapes make it retry first.
  The broker refuses `Upgrade` today: the spike decides between a fast
  `426` and brokering the WebSocket.

## Metering

The claim says where a provider's responses report usage; the broker
counts per instance and profile against budgets and a model allowlist
(per profile; at the home a remote instance's budgets bind per member and
profile). Over budget is an `ask` of its own kind, one per instance or
profile period (a dispatcher's children join it), answered only by a new
cap, never by "always", a rule or signed policy.

## A principal acting with everything else

- Its gh, git and sentry calls carry its instance's identity: the repo
  fence, the scopes, the profile's grants. An agent's GitHub client that
  reads `GH_TOKEN` carries gh's phantom through intercept mode like gh.
- **Nothing shared writable that runs or steers**: an agent's binary,
  skills and extensions come from its feature or read-only mounts
  (updated on the host); only per-instance state is writable, its
  settings and MCP tool cache included.
- **No config root in a sandbox**, even read-only (credential-broker,
  *What a sandbox mounts*). A sandbox that needs the config gets its files
  read-only, one bind each.
- **Your checkout is outside this**: the first instance binds it rw,
  `.git/` included, so a steered agent can plant what the host then runs
  as you (`core.fsmonitor`, hooks, `filter.*`, `.envrc`, project
  extensions). git-gateway's `checkout = "clone"` avoids the bind; review
  a clone's work through its local remote, not with host git or an editor
  in the clone.
- **No secret asked in the sandbox**: an agent's secret prompts (zidane's
  `secret` question) are the natural reaction to a refusal. Refusals name
  what to do instead (log in through the tool, a claim, a config grant),
  and the skill says never to ask for a secret.
- **Dispatcher children** inherit the dispatcher's profile
  ([profiles](../../architecture/instances/profiles.md)) but have their
  own sandbox's fence and `access.*`; a dispatcher's reach is the union
  over its `spawn` list
  ([dispatchers](../../architecture/automations/dispatchers.md)).
- **`presence` routes** ask a human even where the scope allows them,
  git pushes to a `presence` ref form too
  ([git-gateway](../active/git-gateway.md)).
- **MCP servers over HTTP**: one generic `mcp` claim per server the config
  grants (`access."mcp:linear"`), its URL bound by the config, never by
  the sandbox. The home resolves the server's OAuth metadata itself from
  that URL, so the token and registration endpoints it intercepts are the
  server's, not whatever a discovery answer in the sandbox names. Dynamic
  client registration goes through the broker like the exchange: a
  `client_secret` in the answer becomes a phantom. The brokered login is
  the one above. A server fronting a fenced credential (GitHub's, Sentry's)
  is refused as `mcp:`: it comes only through that tool's claim. Paths
  match whole segments under the bound prefix and are refused, not
  normalized, unless plain (upstream edges decode and resolve
  dot-segments). `tools/call`, `resources/read` and `prompts/get` are
  scoped per tool; the other methods pass.
- **Scoped bodies** (`model`, `tools/call`) are parsed strictly
  (credential-broker, *The broker*); a model body, up to Anthropic's 128
  MB, is read by a streaming scan of top-level keys while it's forwarded.

## A client of permission requests

The agent is the one most likely to hit an `ask` or a deny, and must not
read it as a crash.

- **Held calls**: an `ask` holds the request (the claim's `hold`, below
  the client's own timeout); a retry joins the pending ask, and a late
  "once" is a one-shot grant for the next matching call.
- **A structured refusal** when it doesn't, in the upstream's own shape
  (`broker::refusal::Refusal`): a one-line message and a `devsandbox`
  object (`verdict`, `credential`, `scope`, `request`, `do`). An
  out-of-fence read is no refusal: the upstream's anonymous answer and
  `devsandbox-fence: outside`.
- **Waiting on purpose**: `devsbd access wait <request>` blocks until the
  answer (at most `control::MAX_WAIT`, looped by the client).
- **Model routes**: a held model call has no model to read its refusal,
  so a pending one is answered in the provider's retryable shape
  (Anthropic's `529 overloaded_error` with `Retry-After`, the object in
  the body).
- **The agent's side**, in its client code: recognize the object, show
  it, wait or pick another path. A skill teaches the same for tool calls.

## Ideas weighed

| idea | verdict |
|---|---|
| `devsandbox login` on the home only, the sandbox's own logins refused (the previous design) | kept as the strict path; as the only path it needs a login per tool in devsandbox and a host step users don't expect |
| capture the tokens of a login the tool runs, as is | no: the sandbox holds a redeemable code and verifier and has direct egress, so it can redeem first at any time it triggers a login (a refresh token for good), or plant its own account at the home for every instance of the profile |
| brokered login: the host's PKCE verifier, a phantom device code, the home's confirmation | chosen: nothing redeemable in the sandbox, no per-tool login code |
| `devsandbox login` running the tool's OAuth client on the host | the strict path only: for Claude Code it presents Claude Code's client from another program |
| pasted long-lived tokens (`setup-token`) | kept for `devsandbox login`: no refresh, so a static credential |
| agent features own their provider claims | no: two agents in one sandbox collide on one intercepted upstream |
| base-URL mode for model APIs | no for Claude Code (first-party features off); intercept for every agent |
| exchange a JWT the home signs for short-lived model tokens (Anthropic's workload identity federation) | later: no static secret at home |
| an agent identity apart from the instance (SPIFFE per process) | later: the bridge can't tell processes apart in a container |

## Rollout

Broker steps in brackets.

1. **Built-in provider claims.** `anthropic` and `chatgpt` in devsandbox
   (auth hosts, model routes, deny by default, `never` routes), agent
   features naming one with their wiring, one claim many wirings at
   `run`; per-instance agent config dirs in the claude-code, codex and
   zidane features; `devsandbox login` on them: a pasted `setup-token`
   for `anthropic`, the browser and device logins for `chatgpt`. Fail closed on
   the auth hosts, every brokered grant refused for now.
2. **Brokered login.** The opener's PKCE swap and recorded flows, the
   exchange with the host's verifier, the login confirmation (a new
   permission request kind), the store from the exchange, phantoms minted
   mid-life and the token response rewritten; the device flow's phantom
   device code.
3. **Phantom refresh and JWT phantoms.** Refresh grants answered by the
   broker; JWT-shaped phantoms for `chatgpt`; Codex's WebSocket spike.
4. **Leak detection.** Token shapes in unrewritten responses and in the
   tools' token files.
5. **Structured refusals in the agents**, `devsbd access wait`, the
   model route's `529` [4].
6. **MCP.** The `mcp` claim, metadata resolved by the home, brokered
   registration and login, per-tool scopes [3]; then each agent's MCP
   token files hold phantoms only.
7. **Metering**, budgets, model allowlist per profile [4].
8. **The live config**: the old shared tokens revoked and deleted from
   `shared-volumes` on every host.

Before 2 lands for model traffic: the broker's drain handoff
(credential-broker, *Open questions*).

## Open questions

- Claude Code's paste flow: does its pasted code carry `state` it checks
  against the URL it made (the host's rewrite leaves `state` alone, so it
  should pass)? Verified in the spike, per client.
- Codex's browser login redirects to `localhost:1455` in the host's
  browser, which isn't the container: device flow only, or a host-side
  callback forwarded into the instance?
- Per-instance settings drift from each other: should agents read their
  settings from a read-only host file apart from their writable state?
