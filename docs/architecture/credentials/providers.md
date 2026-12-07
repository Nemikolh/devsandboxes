# Provider claims

The credential claims devsandbox ships for model access, one per
provider, and what each one lets an agent reach. The generic claim
schema, and how the broker decides a call against it, are in
[broker](broker.md) (*Policy*, *Intercept mode*, *Refusals*) and the claim
contract ([github-and-sentry-access](../../plans/active/github-and-sentry-access.md#the-claim-contract)).
Why these ship in devsandbox and not in agent features:
[decisions](decisions.md#built-in-provider-claims).

Code: `src/credentials/builtin.rs` (`all`, `by_kind`, `is_builtin`),
`src/credentials/builtin/` (one JSON file per claim),
`src/broker/anthropic_claim.rs` (the route check, test-only),
`tests/fixtures/agents/claude-code-calls.json`.

## The registry

Each built-in claim is a JSON file under `src/credentials/builtin/`,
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

## The fields a built-in uses

- `mode: intercept`: the destination stays the provider's host, so
  the agent's first-party features keep working.
- `upstreams`: the model host, then the provider's auth hosts marked
  `auth` (authorize, token, revoke, device, registration hosts), each
  refused every request ([broker](broker.md#policy), step 2) but the
  probes its `pass` lists, forwarded uninjected when sent with no query
  and no body.
- `inject`: the one slot the provider's OAuth access token goes in.
- `tokens.accept`: the prefixes a pasted token must have.
- `login`: how `devsandbox login` gets the token.
- `refusal`: the provider's API error shape, so the agent prints the
  reason as it prints the provider's errors.
- `scopes`: the model routes and the reads the client makes to start;
  `never`: routes that mint a credential; `other: deny`: every route
  the table doesn't name is refused, never asked.
- `phantom.prefix`: the prefix the client reads the token's mode from,
  pinned: every feature wiring the claim shares its one phantom.
- `brokered` (`Pinned::brokered`, built-ins only, refused on a
  feature's claim): the data the brokered login reads, the client's own
  OAuth flow: its `clientId`, its `authorize` URLs, its `redirectUri`
  (the paste callback), its `token` endpoint and that endpoint's `body`
  encoding (`json` or `form`), the `account` fields of the token
  response naming whose the tokens are, and the `hold` in seconds. Every
  URL is https, with no query or fragment, on one of the claim's `auth`
  upstreams.

## How a feature wires a built-in

A feature names a built-in's kind under
`customizations.devsandbox.credentials` with wiring fields only
(`claim::parse` takes the built-in's pinned part and the feature's
wiring): `phantom.env` and `phantom.files` (no `prefix`) and `ca`.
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

A token-file wiring (zidane's `credentials.json` in its config dir) is
written only where the file is the instance's own: outside any mount, or
under a per-instance mount, a volume or bind dir named with
`${devcontainerId}` or `${instance}`. A tool keeping its config dir on a
mount shared between instances gets no phantom file there (skipped with
a warning), so the feature mounting it keys that mount per instance
([images and features](../instances/images-and-features.md#credential-claims),
*Phantom files*).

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
  `invalid_grant` naming `devsandbox login <credential>` (the credential
  the instance resolves to, else `anthropic`), and another claim's or
  instance's phantom as a `leak` naming nothing to do. Every other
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
