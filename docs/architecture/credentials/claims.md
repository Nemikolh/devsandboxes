# The claim contract

What a credential claim says and the rules every claim obeys: a
feature's, under `customizations.devsandbox.credentials` in its
`devcontainer-feature.json` (devcontainer tools ignore unknown
customizations, so the feature stays a plain feature elsewhere), and a
built-in's, a JSON file in the same format
([providers](providers.md#the-registry)). Read this before adding a
claim field or changing what one means. What a claim turns into on an
instance is in [images and features](../instances/images-and-features.md#credential-claims),
how the broker decides a call against it in [broker](broker.md), how the
home approves its versions in the
[credentials CLI](../../reference/credentials-cli.md#access-approve).
Why claims live in feature metadata:
[decisions](decisions.md#claims-in-feature-metadata).

Code: `src/credentials/claim.rs` (`parse`, `parse_all`,
`parse_builtin`, `Claim`, `Pinned`, `Wiring`, `Claim::canonical`,
`Claim::version`, `from_canonical`), `src/features.rs`
(`FeatureMetadata::credentials`).

## How a claim reaches an instance

| | its pinned part | who wires it (env, files, `ca`) | what selects it at `run` | approval |
|---|---|---|---|---|
| feature claim (`github`, `sentry`) | the feature's `customizations.devsandbox.credentials.<kind>` (`claim::from_customizations`) | the feature | the feature in the config | the user approves each version |
| built-in claim (`anthropic`, `chatgpt`) | devsandbox (`credentials::builtin`) | a feature naming the kind (`claim::parse`) | a feature naming it; with none, nothing is wired | none (`home::record_builtin`) |
| native claim | devsandbox, a built-in listed in `builtin::NATIVE` (`mcp:linear`, `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`, `mcp:stripe`, `mcp:atlassian`) | nothing of its own, plus any feature naming the kind | `run` itself, credential or not, unless a skip condition holds (`commands::run::native::skip`) or `access.<kind>.enabled` says otherwise | none, as a built-in |

A native claim's wiring is labeled `instance::NATIVE_WIRING` in
`Selected::wirings` and `InstanceClaim::features`, and the instance
records it as `InstanceClaim::native`. Why:
[decisions](decisions.md#native-claims).

## Fields

`credentials` is an object keyed by the credential's kind (`sentry`,
`github`), the kind a config's `access.<kind>` and the home's
credentials name ([credentials CLI](../../reference/credentials-cli.md#names-and-kinds)).
A kind in the `mcp:` namespace (`claim::MCP_NAMESPACE`) is a built-in
MCP claim's: `parse_claim` refuses a feature's own claim of that kind;
a feature wiring a built-in one is as any built-in's.
Each claim splits in two: the pinned part, which the home approves and
binds the secret to (`Pinned`), and the wiring, which devsandbox sets up
in the container and the container could ignore anyway (`Wiring`).

| field | part | says |
|---|---|---|
| `upstreams` | pinned | the hosts the credential is for; one may be `private` (on the LAN, [broker](broker.md#the-call)); on an `intercept` claim, `auth` ones (a provider's login and token hosts, never a `git` host) are refused every request but the `GET`/`HEAD` routes their `pass` lists (the auth-host check of [broker](broker.md#policy)); on a built-in's other upstreams, `authRoutes` lists the HTTP routes of the claim's OAuth endpoints on that host, a resource host serving its own OAuth or an authorization server's own host (`POST /token`, `GET /authorize`, `{var}` allowed), refused while a credential is granted and passed uninjected without one ([broker](broker.md#policy)) |
| `mode` | pinned | `base-url` (plain HTTP to a loopback listener) or `intercept` (`HTTPS_PROXY` and the member CA) |
| `inject` | pinned | where the token goes: a header with its `format`, basic auth with a username, or a query parameter; at most two slots, the one holding the phantom taken |
| `phantom` | wiring, but `prefix` | env vars and files from templates in the remote user's home that hold the phantom; `prefix`, pinned, when the client reads its mode from the token's |
| `git` | wiring | the git hosts and the gitconfig devsandbox writes for them ([git](git.md#settings)) |
| `baseUrl` | wiring | `base-url` mode only: the env var that takes the loopback URL of the first upstream |
| `ca` | wiring | a CA env var the tool reads that devsandbox doesn't set by default |
| `rewrite` | pinned | `base-url` mode: per route, the response fields holding an absolute upstream URL, replaced with the loopback ([broker](broker.md#the-call)) |
| `login` | pinned | how `devsandbox login` gets the secret: `paste`, `device`, `browser`, `openai-device` (built-ins only), `github-app-manifest` (refused) ([login](login.md)) |
| `check` | pinned | a route the broker calls with no sandbox input to tell a broken credential from a refused call ([broker](broker.md#the-call)) |
| `checkShows` | pinned | the field of `check`'s answer `devsandbox login` prints as the account |
| `mint` | pinned | the name of a minting adapter (`github-app`, `oauth-refresh`); parsed and pinned only, so it changes the version and nothing else: no code mints from it |
| `tokens` | pinned | the token kinds it can act as (`as`), the prefixes a login accepts (`accept`) and those accepted only from a broad credential (`broad`), the response header reporting a pasted token's expiry (`expiry`) |
| `scopes` | pinned | named scopes over routes and GraphQL mutations, each with the permissions it needs (`pr.write`) |
| `never` | pinned | routes no ask or rule opens |
| `other` | pinned | what a route in no scope gets: `ask` (the default) or `deny` ([decisions](decisions.md#deny-by-default)) |
| `presence` | pinned | routes and ref forms always asked of a person, each with the field naming its target ([broker](broker.md#presence)) |
| `hold` | pinned | how long an `ask` holds the call, 1 to 3600 seconds ([broker](broker.md#permission-requests)) |
| `refusal` | pinned | the upstream's error shape the broker's refusals take ([broker](broker.md#refusals)) |
| `fence` | pinned | per route or mutation, every input naming a repo or an object; a claim with any is repo-fenced ([broker](broker.md#the-repo-fence)) |
| `orgs` | pinned | the path variable naming the account's organization, how it resolves to an id, and the list routes cut to the fence ([broker](broker.md#the-org-fence)) |
| `lfs` | pinned | `intercept` with `git`: the LFS hosts and the scope uploads need ([git](git.md#lfs)) |
| `note` | pinned | built-ins only: one line `devsandbox login` says about the provider |
| `revoke` | pinned | built-ins only: one line naming the provider, then where in its settings a login is revoked (`Linear: Settings → …`), named by the warning about a token the broker replaced ([broker](broker.md#replaced-tokens)); out of the version, as `note` |
| `brokered`, `browserRefused` | pinned | built-ins only: the client's own OAuth flow the broker brokers, its client pinned (`clientId`, on `auth` upstreams) or registered per login (`register`, on an upstream's `authRoutes`), and the browser login it refuses ([providers](providers.md#the-fields-a-built-in-uses)) |
| `websocket` | pinned | `intercept` mode: the `GET` routes a client may switch to a WebSocket ([broker](broker.md#websockets)) |
| `bare` | pinned | built-ins only, `intercept` mode with exactly one `header` slot: the `GET`, `POST` and `DELETE` routes (none of them `never`) where a call sending no slot counts as carrying the instance's phantom, the header added, and one sending the slot with anything but the phantom has its value replaced when the call is injected ([broker](broker.md#policy)) |

## Rules

- **Data only**: a claim names hosts, routes, templates and shapes; it
  can't run anything on the home or a member.
- **Strict**: an unknown field is refused, as a field the home couldn't
  see in the pinned part would be one no approval covered.
- **Coherent**: a `phantom`, `tokens` or `login` needs an `inject` slot;
  a phantom file's template holds `{phantom}` or, for a built-in's
  brokered login, `{accessToken}` (`{baseUrl}` only in `base-url` mode),
  and a header slot's `format` holds `{token}` once; `tokens` names at
  least one of its parts, each prefix up to 32 letters, digits, `_` and
  `-`; `base-url` mode needs `baseUrl` and `intercept` refuses it;
  `bare` needs exactly one `header` slot; `authRoutes` sit only on a
  non-`auth` upstream of an `intercept` claim, with no query and no
  `{repo}`, none of them a `bare` route, a `never` route or a scope's.
- **Routes**: `METHOD /path`, `graphql query` (every query) or `graphql
  mutation <name>` (one top-level mutation field); a claim with GraphQL
  routes lists no HTTP route on `/graphql`. A route is in one scope or in
  `never`, never two; a scope's name is lowercase dot-separated words,
  and `other` is no scope's name. How paths match, `{var}` and `{repo}`
  included: [broker](broker.md#route-matching).
- **Order means nothing**: lists are sorted at parse, so a claim's
  version changes with its meaning, never with its layout.
- **One claim per kind** on an instance: a second feature claiming a kind
  is refused at `run`, but for a built-in's, which any number of
  features wire ([providers](providers.md#how-a-feature-wires-a-built-in)),
  devsandbox's native wiring among them.

## Versions

A claim's version is the SHA-256 of its canonical pinned part (the kind
and `Pinned`, as `Claim::canonical` writes it), the same for an OCI or a
local feature; never the feature artifact's digest, which a local
feature lacks and the feature cache doesn't keep, and which changes with
a tool release that leaves the claim alone. The home keeps each version
it approved in `credentials.toml` and the broker decides a call against
the home's copy (`from_canonical`), selected by the version the instance
ran with, so a feature's later tag can't point the token at another
host, attribute a route to another repo or widen a scope without a new
approval, and approving a new version never breaks a running instance.
How a version gets approved, listed and revoked:
[credentials CLI](../../reference/credentials-cli.md#access-approve). A
pending version is answered there or in the Inbox, where the daemon
mirrors each as an ask thread to approve or drop
([inbox model](../inbox/model.md#threads)).
