# Agent credentials

Status: agreed, steps 1, 2 and 3 shipped (*Rollout*). Any coding agent: Claude Code, Codex and
zidane first, MCP clients through the same mechanism. Needs
[credential-broker](credential-broker.md) (intercept mode,
permission requests, `CRED` over the fleet); its GitHub side is
[github-and-sentry-access](github-and-sentry-access.md). Design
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

Spiked against Claude Code 2.1.336 (run offline against a fake proxy)
and Codex `rust-v0.173.0` (its source); zidane's column is from its own
code, not spiked.

| | Claude Code | Codex | zidane |
|---|---|---|---|
| model upstream | `api.anthropic.com` (a turn needs only `POST /v1/messages`) | `chatgpt.com/backend-api/codex` (ChatGPT login), `api.openai.com` (key) | both, per provider |
| login | browser OAuth: opens a URL redirecting to `localhost:<random>/callback`, prints a paste one (`platform.claude.com/oauth/code/callback`, pasted back as `code#state`), both with one challenge and `state`; `setup-token` (`user:inference`, 1 year, no refresh) | browser OAuth (callback on `127.0.0.1:1455`, falling back to 1457, `state` checked) or `--device-auth` (`device_auth_id` and `user_code`; the poll returns a code and a server-generated `code_verifier`) | browser OAuth per provider |
| authorize endpoints | `claude.com/cai/oauth/authorize`, `platform.claude.com/oauth/authorize`, `claude.ai/oauth/authorize` behind a flag | `auth.openai.com/oauth/authorize` | Anthropic's and OpenAI's |
| token endpoints | `platform.claude.com/v1/oauth/token`, JSON bodies; revoke at `platform.claude.com/v1/oauth/token/revoke` | `auth.openai.com/oauth/token` (code exchange form, refresh JSON), rotating refresh tokens; revoke at `auth.openai.com/oauth/revoke` | Anthropic's and OpenAI's |
| where it keeps tokens | `.credentials.json` (key `claudeAiOauth`, `mcpOAuth` beside it) in `CLAUDE_SECURESTORAGE_CONFIG_DIR` > `CLAUDE_CONFIG_DIR` > `~/.claude`, or `CLAUDE_CODE_OAUTH_TOKEN` | `$CODEX_HOME/auth.json` (`tokens.{id_token, access_token, refresh_token, account_id, oauth_provenance}`, `OPENAI_API_KEY`, `last_refresh`) | `credentials.json` in its config dir |
| decodes its tokens | no (only the `sk-ant-oat` prefix) | both JWTs, unsigned: `exp` and the `https://api.openai.com/auth` claims (an unparsable `id_token` fails `auth.json`); `chatgpt-account-id` header from `account_id` | ChatGPT's, as Codex |
| routes that mint a real secret | `api.anthropic.com/api/oauth/claude_cli/create_api_key` (Console logins only) | the token exchange for an API key (`requested_token=openai-api-key`, browser login, kept as `OPENAI_API_KEY`); `chatgpt.com/backend-api/accounts/switch-workspace-token` (a real access token); the device poll's `code_verifier` | none seen |
| transport | SSE | one WebSocket per session, SSE only after a `426` on the upgrade; zstd request bodies | SSE |
| proxy and CA | `HTTPS_PROXY` and `https_proxy` (lowercase wins), `NODE_EXTRA_CA_CERTS`; no pinning | the `HTTPS_PROXY` family (HTTP and WebSocket), `CODEX_CA_CERTIFICATE` (else `SSL_CERT_FILE`); no pinning | not spiked |

Claude Code's login, re-spiked offline (2.1.336): the opened URL
(through `$BROWSER`) and the printed one (a short link,
`claude.ai/oauth/authorize?z-<challenge>`) carry one challenge and
`state`; it always takes a paste beside the callback, and never checks a
pasted `state`. The exchange is a JSON `POST /v1/oauth/token`
(`grant_type`, `code`, `redirect_uri` (the paste callback for a pasted
code), `client_id`, `code_verifier`, its own `state`, and `expires_in`
for `setup-token`), given up after 30 s; it prints none of an error's
`error_description`. The token response names the account
(`account.email_address`, `organization.name`). A refresh is a JSON
`refresh_token` grant 5 minutes before expiry; `CLAUDE_CODE_OAUTH_TOKEN`
beats `.credentials.json`, so an env-wired Claude Code never refreshes.

Unverified: Anthropic's server-side token prefixes (`sk-ant-oat01-`,
`sk-ant-ort01-`) and lifetimes, so leak detection matches `sk-ant-`;
Codex's TLS backend without a CA env.

Base-URL mode (`ANTHROPIC_BASE_URL` on any host but `api.anthropic.com`)
turns off Claude Code's first-party features (Remote Control among
them), and its OAuth URLs can't be pointed outside Anthropic's own
(`CLAUDE_CODE_CUSTOM_OAUTH_URL` takes an allowlist), so every agent's
model provider is claimed in intercept mode: the destination stays the
provider's host.

## Brokered login

The tool runs its own login. devsandbox holds the parts that make it
redeemable.

1. **The front channel goes through the host.** The tool opens the
   authorize URL with `$BROWSER` or `xdg-open` (the helper's opener,
   `open::decide`, to the host, `serve::opens::route`). For a URL on a
   provider claim's authorize endpoint, the host records the instance,
   the sandbox's `code_challenge` and `state`, makes a verifier of its
   own and opens the URL with its challenge in place of the sandbox's.
   The code the provider issues is bound to the host's verifier: whoever
   reads it in the sandbox (a pasted code, a callback) can't redeem it.
   Claude Code's opened URL redirects to `localhost:<random>/callback`,
   which the host's browser can't reach, so the rewrite also replaces
   its `redirect_uri` with the paste callback
   (`platform.claude.com/oauth/code/callback`); with no callback, Claude
   Code falls back to the paste flow and exchanges with that one.
2. **The exchange goes through the broker.** The tool posts the code and
   its own verifier to the token endpoint, intercepted. The broker finds
   the flow by `S256(verifier)` among the instance's recorded challenges
   (another instance's flow reads as none), swaps in the host's verifier,
   and forwards. A code exchange matching no recorded flow is refused: a
   code from the attacker's own browser, its own PKCE pair, never reaches
   the store. A URL opened outside the opener (copied by hand) isn't
   caught that way: Claude Code's printed URL carries the same challenge
   as the opened one, so its exchange matches the recorded flow and the
   provider answers the swapped verifier with `invalid_grant`. Nothing
   before the exchange tells the two apart (same challenge, and Claude
   Code sends its own `state`), so that `invalid_grant` on a recorded
   flow is the signal: the home says why (a desktop notice and the
   `access.log` reason: a link copied by hand can't be brokered, or the
   code expired; log in from the page devsandbox opens, or `devsandbox
   login`), and so does `error_description`, since Claude Code prints
   none of it. Until this step the host opened Claude Code's URL as is
   and forwarded its localhost callback, so the sandbox held a code and
   verifier it could redeem directly: an authorize URL on a claim's
   endpoint is now rewritten or refused, never opened as is.
3. **The home confirms before it stores.** The tokens are held, not
   stored, until the user confirms on the home (or an approver, step 4b):
   a permission request of its own kind showing the instance, the target
   credential and the account the tokens belong to (read from the
   token response's account fields or its `id_token`'s claims, the
   provider's answer to the home). An existing
   entry is never overwritten without this; a new credential's name is
   picked there (`access.<kind>.credential`, else the kind, by default).
   Answered only by "once", never by a rule, signed policy
   or a container. One pending login per credential: a second one is
   refused, naming it. The exchange is held up to the claim's login
   hold, past the client's own timeout (Claude Code's 30 s): a later
   "once" still stores, so an env-wired agent works without logging in
   again. The held tokens are memory only: a login request is never
   written to `asks.json`, and a drain releases it, tokens dropped.
4. **The tool gets phantoms.** The broker answers the exchange with the
   token response rewritten: `access_token` and `refresh_token` become
   phantoms of the instance (*Phantoms*), `expires_in` kept; a JWT
   `id_token` becomes a JWT phantom, any other is dropped. The tool
   writes them where it always does.
5. **Device flow**: OpenAI's has no `device_code`. The broker rewrites
   the user-code response so `device_auth_id` is a phantom, the user
   code shown as is, and swaps it back on each poll. A successful poll
   returns an authorization code and a server-generated `code_verifier`;
   the broker rewrites both to phantoms and swaps them back on the
   exchange. The host can't hold a verifier of its own there. The
   sandbox never holds a handle it could poll with, nor a code and
   verifier it could redeem.
6. **Refresh** is answered by the broker, never forwarded: a refresh
   grant carrying the instance's phantom refresh token gets fresh
   phantoms (a JWT phantom with a fresh `iat`/`exp`), and the home
   renews the real token behind them, as for every credential
   (credential-broker, *Lifetimes*). A rotating refresh token has one
   holder: the home.

What the sandbox holds at every point: its `code_challenge` and
verifier (useless without the host's), a code or device handle it can't
redeem, then phantoms.

**Fail closed.** A provider claim lists its auth hosts (authorize, token,
device, registration, revoke, as hosts, not paths). An instance with
that provider granted gets every connection to them intercepted; a
request there that the claim doesn't name (an endpoint that moved, a new
grant type) is refused rather than forwarded, in OAuth's
`{error, error_description}` shape. A token-shaped value (the
provider's prefixes, its issuer's JWTs) in a response the broker didn't
rewrite, or in a tool's token file `devsbd` watches, is a leak: logged,
the credential flagged, the instance told. A client that ignores the
proxy env still reaches the provider directly: the guarantee is that no
redeemable secret is in the sandbox to send, not that nothing leaves.

**Deny by default.** A provider claim's scope table allows the model
routes, the token endpoint's brokered grants, and the reads its client
needs to start (account, usage, models); everything else on its hosts is
denied. Routes that mint a credential (`create_api_key` on the model
host, the API-key token exchange, `switch-workspace-token`) or revoke
one (a revoke endpoint the broker would sign with the real token) are
`never`: a logout revokes the instance's phantoms locally. A call to a
model host carrying no phantom stays uninjected: a user's own key
passes.

## Provider claims belong to devsandbox

Two agents in one sandbox (Claude Code and zidane) would both claim
`api.anthropic.com` in intercept mode, which `run` refuses. So the
provider claims (`anthropic`, `chatgpt`, `mcp:<server>`) ship in
devsandbox, and an agent feature wires the one it uses through
`customizations.devsandbox.credentials.<builtin-kind>`, with
wiring-only fields: the env var or token file the phantoms go to, the
CA env. A pinned field there is refused, and so is a feature's own
claim on a built-in's kind or host, at parse. The built-in claim owns
the phantom prefix: one phantom per credential per instance, so
wirings can't each pick one. Several agent features share one provider
claim, one wiring each; "one feature per instance claims a credential"
(credential-broker, `credentials.toml`) becomes one claim, many wirings.
The claim contract's living doc is
`docs/architecture/credentials/providers.md`.

- A built-in claim is the home's own code, so its version (still the
  hash of its pinned part, `Claim::version`) is recorded approved in
  `credentials.toml` at `run` and `login`, with no prompt; a release
  that changes it changes the version, and instances pin the one they
  ran with, as today.
- `anthropic` is OAuth only (`setup-token` or a login, sent as
  `Bearer`): no `sk-ant-api` keys.
- A provider is opt-in per credential at the home: a credential is
  granted to profiles, and an `anthropic` credential from a consumer plan
  carries a note at `devsandbox login` and at the confirmation that its
  terms allow it only in Claude Code. Using it from another agent is the
  user's call, never a default.
- `devsandbox login` on a provider claim runs the same claim data on the
  host (`Login::Browser`, `Login::Device`) for the strict path, or takes a
  paste (Claude Code's `setup-token`, a static credential with no
  refresh). OpenAI's device login (a non-RFC device flow) gets a
  dedicated `Login` variant (`openai-device`): an accepted exception to
  "a provider is claim data".

## Phantoms

Tokens arrive mid-life, so phantoms do too: per instance, per credential,
one phantom per token kind (access, refresh, id, device handle, device
code and verifier), minted at
the exchange, kept on the instance with the rest (credential-broker,
*Phantoms*) and dropped at `rm`, a re-login replacing them. A JWT-shaped
phantom copies the real token's header and claims unsigned, with its
own `iat`/`exp`, and is known by its signature segment, the instance's
plain phantom. Each instance's agent config dir is its own (a
per-instance volume or bind dir), so no instance reads another's phantoms:
`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, zidane's config and state dirs.
Phantom files may be written under those per-instance mounts.

## Streams and transports

- Responses (SSE) pass through unbuffered; a hop home adds to the first
  byte only. A stream cut mid-response ends with an error event in the
  provider's shape and its transient type (Anthropic's
  `overloaded_error`), never a hang. A home upgrade keeps in-flight turns
  through the drain handoff's lame duck, but under a managed daemon
  ([status](../../status.md)).
- Codex opens one WebSocket per session (prewarmed at start, reused
  across turns); a `426` on the upgrade switches it to SSE for the rest
  of the session. A refused connection makes a turn retry forever;
  other failures fall back after about five retries. Its request bodies
  are zstd-compressed. The broker takes the WebSocket on the routes a
  claim opts in (credentials decisions *Brokered WebSockets*).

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
  ([git-gateway](git-gateway.md)).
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
| brokered login: the host's PKCE verifier, a phantom device handle, the home's confirmation | chosen: nothing redeemable in the sandbox, no per-tool login code |
| `devsandbox login` running the tool's OAuth client on the host | the strict path only: for Claude Code it presents Claude Code's client from another program |
| pasted long-lived tokens (`setup-token`) | kept for `devsandbox login`: no refresh, so a static credential |
| agent features own their provider claims | no: two agents in one sandbox collide on one intercepted upstream |
| base-URL mode for model APIs | no for Claude Code (first-party features off); intercept for every agent |
| exchange a JWT the home signs for short-lived model tokens (Anthropic's workload identity federation) | later: no static secret at home |
| an agent identity apart from the instance (SPIFFE per process) | later: the bridge can't tell processes apart in a container |

## Rollout

Broker steps in brackets.

1. **Built-in `anthropic`.** Shipped: the built-in claim registry and
   the `anthropic` claim (auth hosts fail closed, `pass` probes, model
   routes, deny by default, `never` routes), agent features wiring it,
   one claim many wirings at `run`, built-in versions recorded without
   a prompt, phantom files on per-instance mounts, `devsandbox login
   anthropic` with the pasted `setup-token`; every brokered grant
   refused. They live in credentials' providers, broker (*Policy*,
   *Intercept mode*) and login docs, images-and-features *Credential
   claims*, the credentials CLI reference, and the credentials
   decisions *Auth hosts fail closed*, *Deny by default*, *Built-in
   provider claims*, *Phantom files on per-instance mounts* and *Login
   order*. Still to do, outside this repo: the zidane feature wiring
   it, with per-instance config and state dirs.
2. **Brokered login**, for `anthropic`. Shipped: the opener's PKCE
   swap, `redirect_uri` rewrite and recorded flows, the exchange with
   the host's verifier, the login confirmation (a permission request
   kind of its own), the store from the exchange with the home's
   renewal in the claim's body encoding, phantoms minted mid-life and
   the token response rewritten. They live in the broker docs
   (*Brokered login*, *Permission requests*), credentials' providers
   and login docs, and the credentials decisions *Brokered login*,
   *Login requests* and *Auth hosts fail closed*.
3. **`chatgpt`, JWT phantoms and phantom refresh.** Shipped: refresh
   grants answered by the broker for `anthropic` and `chatgpt`, the home
   renewing the real token in the client's refresh encoding; JWT
   phantoms, the real token's claims with their own `iat`/`exp`, known
   by their signature segment; the `chatgpt` claim (Codex's routes, deny
   by default), whose client logs in from a sandbox by its device login
   only, the browser login refused toward `codex login --device-auth`;
   that device login brokered (phantom handle, code and verifier,
   confirmed on the home, answered with JWT phantoms); WebSockets
   brokered on the routes a claim opts in, relayed opaquely with idle
   and age bounds; `devsandbox login chatgpt` by OpenAI's device login
   (`openai-device`); Codex's `auth.json` filled from the home's login at
   `run`, so a new instance starts logged in. They live in the broker
   docs (*WebSockets*, *Brokered login*, *Device login*, *Refresh*),
   credentials' providers (*How a feature wires a built-in*,
   *`chatgpt`*) and login (*OpenAI's device login*) docs,
   images-and-features *Credential claims*, the credentials CLI
   reference, and the credentials decisions *Brokered login*, *Device
   login only from a sandbox*, *JWT phantoms*, *Brokered WebSockets*,
   *Built-in provider claims* and *Phantom files on per-instance
   mounts*. Still to do, outside this repo: the codex feature wiring
   `chatgpt`, with its per-instance `CODEX_HOME`.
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

## Open questions

- Per-instance settings drift from each other: should agents read their
  settings from a read-only host file apart from their writable state?
