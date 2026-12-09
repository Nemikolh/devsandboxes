# Credentials

Status: planned, nothing built (*Rollout*). What is left of
the credential work once the broker, gh, sentry, git's pass-through and
the agents' logins shipped; it replaces the credential-broker,
github-and-sentry-access, git-gateway and agent-credentials plans (git
history keeps them). [npm-registry](npm-registry.md) builds on step 1
for placed instances.

What's built is in the living docs: the [broker](../../architecture/credentials/broker.md)
(policy, the repo and org fences, permission requests and `presence`,
brokered logins), the [claim contract](../../architecture/credentials/claims.md),
[gh](../../architecture/credentials/gh.md), [sentry](../../architecture/credentials/sentry.md),
[git](../../architecture/credentials/git.md), the [provider claims](../../architecture/credentials/providers.md),
the [member CA](../../architecture/credentials/ca.md), the agent relay's
[key filtering](../../architecture/helper/ssh-agent.md#key-filtering),
and their [decisions](../../architecture/credentials/decisions.md)
(what the broker doesn't guard, network isolation and sandboxes that
are the host among it: [Credentials, not the network](../../architecture/credentials/decisions.md#credentials-not-the-network)).
Limits of what's built: [status](../../status.md#credentials).
Your checkout's own git (a guard on the bound `.git`, opt-in clones) is
[git-guard](git-guard.md).

## Goal

For a developer working locally, a supply-chain attack in a sandbox
can't destroy them:

- **No long-lived credential in a sandbox to steal**, on any machine:
  a placed sandbox gets phantoms like a local one.
- **Tag pushes and branch deletions asked** over git, as they already
  are over gh's API.
- **No reach past what the sandbox was given**: the repo, org and
  package fences hold for placed sandboxes too.

Some leakage and bounded damage are accepted: a public read out of the
fence, a push to a branch in the fence, a client that ignores the proxy
env reaching the internet with nothing redeemable. DX comes first: every restriction has an escape
hatch (a config grant, `ask`, an `always` answer, the user's own key
passing uninjected, a feature left out), and a
warning beats a refusal where the damage is bounded.

## Placed instances

Today an instance placed by another member gets no claims
(`commands::run::claims::brokered_here`): it keeps whatever the config
mounts, real tokens included. The placer is where the user is and holds
the credentials, the config the sandbox runs (the worker runs the
placer's copy, [fleet](../../architecture/daemon/fleet.md#moving-code))
and the checkout it came from. So the placer is the placed instance's
home, and a worker never holds a credential.

- **The placer records the placement** (`serve::fleet::placements::Entry`)
  when it forwards the run: a placement id it mints, the profile it
  resolved, and the folders' remotes recorded from its own checkouts at
  offer (`code::offer`, by `remotes::record`). The id goes to the worker
  with the run; the answer adds the instance's name, a failed run drops
  the entry, and so does an `rm` typed here.
- **At wiring**, `claims::wire` on the worker, for an instance under a
  `fleet/<peer>/` root (`worker_policy::fleet_root_of`), no longer skips
  the claims (`brokered_here`): it can't read a home, as its own isn't
  the user's. It sends that peer (`fleet::packages::placer`'s mapping)
  one `CRED` request, a new link channel like
  [`AGENT`](../../architecture/daemon/fleet.md#agent): the placement id
  and, per selected claim, its kind, its canonical pinned claim, the
  phantom `instance::plan` minted and the wiring's phantom file
  templates, plus the instance's LFS listener port when a claim has
  `lfs` (*LFS* below). The placer runs `check_credentials_at` as for a local
  `run`, against its home and the placement's profile: a claim is a
  built-in only when its kind and canonical form are one of its
  `credentials::builtin` (another claim on that kind is refused), and a
  feature claim's unapproved version is recorded pending and the run
  refused, naming `devsandbox access approve <credential>` on the placer
  (`Unapproved::Refuse`). It keeps every claim (kind, version, phantoms)
  on the placement and answers per claim **granted** (a credential
  resolves for the profile) or **none**, a granted one with its phantom
  files filled from its store (`instance::render_files` over
  `Held::Login`: Codex's `auth.json`, phantoms only), which the worker
  writes as its own. The worker wires every claim as a local instance's,
  granted or none (phantoms, proxy port, its own member CA), so a tool's
  own login in the sandbox is brokered and a later `devsandbox login` on
  the placer needs no rebuild, as locally; a claim with a phantom file
  filled from the login (`instance::needs_login`: Codex's `auth.json`)
  gets it at the next `rebuild`, as locally.

  The placer unreachable at wiring: every claim is wired as **none**,
  with the phantoms the worker's `instance::plan` minted and a warning,
  and the run goes on; once the link is up the worker sends the wiring
  request again, and the placer's answer replaces that state (a refusal
  there, an unapproved version, keeps it none and is told). A placed
  `rebuild` sends the request again with the instance's prior phantoms.
- **The worker keeps each claim's state** (granted or none) as the
  placer last sent it. The placer's daemon sends it again over `CRED`,
  with the sandbox's `access` table, which the worker reads in place of
  its copy's, when either changes: a `devsandbox login`, an `access revoke`, an
  edit to `credentials.toml` or the sandbox's `access` (their mtimes, on
  its host poll). Until it arrives, the worker acts on the old state.
- **Per call, TLS ends on the worker** under its member CA. Its broker
  reads the head strictly, runs the guards (`guard::refuse_browser`,
  `guard::check_host`) and sends over `CRED` (the placement id and the
  call's upstream, then the head and the body):
  - every request to a claim's `auth` upstream but its `pass` probes, and
    every `open` of a URL on a claim's brokered or refused authorize
    endpoint, which the worker sends to the placer instead of preparing
    it (`opens::Sender::prepare`): the placer records the flow
    (`logins::Flow`, a device login's `DeviceFlow`), opens the page where
    the user is (`opens::route`), and answers the exchange, the poll and
    the refresh grants, so a brokered login's flow, its exchange and the
    store all live on the placer, whatever the claim's state;
  - under a **granted** claim, a call that needs the credential or a
    fence only the placer holds (GitHub's repo fence, an org fence).

  Everything else the worker decides itself, from the instance's claims
  and its copy of the config, as a local instance's broker would: a call
  without the phantom, one the claim and config send without the
  credential whatever the home holds (npm-registry's unscoped and
  out-of-read-fence reads, `other: strip`), and under a **none** claim
  every call, as a local instance with no credential (npm's stripped and
  relayed, a feature claim's refused naming `devsandbox login <kind>` on
  the placer). They go from the worker, through its package cache, which
  fills from the placer's as today
  ([package cache](../../architecture/daemon/package-cache.md#filled-from-the-placing-member)),
  never over `CRED`. A call the worker wrongly keeps goes with no
  credential; one it wrongly sends is decided again by the placer.
  Base-URL claims stay skipped on placed instances (their loopback
  rewrites are the worker's); every shipped claim intercepts.
- **The placer decides and calls**: it finds the placement by the link's
  proven member key (matched to the entry's `machine`) and the id it
  minted, and trusts nothing else the worker says. Then as for a local
  instance: its `credentials.toml`, its config for the sandbox, the
  placement's remotes, its asks (raised on the placer, where the user
  answers them), its `access.log`. It injects, calls upstream, masks the
  credential in the answer and streams it back, so the worker sees the
  sandbox's plaintext, which the sandbox has anyway, never the
  credential. Injected answers aren't cached on either side, as locally.
  A WebSocket handshake on a claim's `websocket` route goes over `CRED`
  as its route's call; after the upstream's `101` that `CRED` stream
  carries the session both ways, relayed opaquely under the same idle
  and age bounds (`websocket::MAX_SESSION`), and ends with it.
  *This instance* answers are kept under the placement id and go with
  the entry. `devsbd access wait` relays over `CRED` the same way.
- **LFS**: the placer keeps a placed instance's LFS handles. The wiring
  request carries the instance's LFS listener port (`Intercept::lfs`,
  allocated by the worker's `instance::plan`); an injected batch goes
  over `CRED` and the placer's `lfs::rewrite_batch` puts its actions in
  the placer's `lfs::Store`, owned by the placement (its id in
  `lfs::Owner`'s place, `lfs::Batch`'s `port` that listener). The worker relays every stream on that listener over `CRED`
  (the placement id, the port), and the placer serves it as
  `Service::lfs_request` does, its entry found by the placement instead
  of a `state.toml` record, so the actions' headers and the storage
  hosts' calls stay on the placer; LFS objects cross the link.
- **The placer down** (a laptop asleep): only a call that goes over
  `CRED` gets `503` with `Retry-After`, the reason in the body (a login,
  a refresh, a credentialed call); the calls the worker keeps go on, so
  public npm installs and anonymous reads keep working, and so does
  every call of a **none** claim but its logins (auth hosts, authorize
  opens), which go over `CRED` whatever the claim's state.

Remote instances (`--machine`) are their host's own and its credentials'
home: nothing changes for them.

## Presence on git pushes

A push's `presence` ref forms (`refs/tags/*`, branch deletions) pass
unasked today, as receive-pack's commands aren't read. The broker reads
them:

- The receive-pack request parsed to its grammar (`*shallow
  (command-list | push-cert)`, 40- or 64-hex ids, the empty `0000` probe
  git sends before a large push; chunked and gzip bodies decoded); the
  pack streams on unread.
- A command matching a claim's `presence` ref form holds the push before
  anything goes upstream (the pack waits on window credit) and asks,
  keyed on the ref ([Presence](../../architecture/credentials/broker.md#presence));
  a hold that runs out is refused.
- A push refused there (presence refused or timed out, a request that
  doesn't parse, a `push-cert`) drains the pack and answers a
  `report-status` (`ng <ref> <reason>`, `report-status-v2` and side-band
  as negotiated), so git prints the reason on the ref instead of "remote
  end hung up". One refused ref refuses the push. Refusals at
  `info/refs` (a scope or fence) stay a `403` with the reason as text.

## Agents waiting on asks

An agent that meets a pending ask reads it as a failure and retries or
gives up, and a user tired of that turns the ask off. A pending refusal's
`do` (`asks::pending`) names `devsbd access wait <request>` then a retry,
beside `devsandbox access approve <request>` for the user on the host.

## Ideas weighed

Each line is an item of the four old plans this one dropped, or an
option weighed for a step, and why.

| idea | verdict |
|---|---|
| fleet-wide homes named in the membership log (`fleet.propose`, signed claims per `CRED` stream, `members` grants, the host ∩ placer grant) | no: for a developer the credentials sit on their own machine, which places whatever is placed; resurrect when an always-on box should serve many members |
| ending a placed instance's TLS on the placer (the worker relaying bytes, the container trusting the placer's CA) | no: the worker's `run` would install another member's CA and follow its host set; the worker sees nothing the sandbox doesn't, so its own TLS costs nothing |
| a placed instance's claims wired only when granted, a later login taking a rebuild | no: an unwired claim lets a tool's own login in the sandbox go direct, its refresh token landing there, and npm-registry promises a login with no rebuild |
| every call carrying a placed instance's phantom sent to the placer, no state on the worker | no: a public npm install would ask the placer and fail while it sleeps; the worker keeps each claim's state as the placer sends it |
| a placed instance's brokered login run on the worker | no: the exchange needs the flow the opener recorded and the placer's store; both live on the placer, auth hosts and authorize opens going over `CRED` |
| base-URL claims on placed instances | not first: their loopback rewrites live on the worker; no shipped claim uses base-URL mode |
| `approvers`: a headless home's asks and logins answered from a laptop, the host-class warning on an approver's host | no: with the placer as home, asks are raised where the user is |
| signed policy: authority-signed rules members install | no: `credentials.toml` rules on the one home cover a developer |
| delegation: a minted token handed to a worker (GitHub App installation tokens first) | no, parked with the App tokens ([status](../../status.md#parked)) |
| GitHub App installation tokens and `login github --app` (`repository_ids` and `permissions` narrowed per instance, two installations, the manifest flow) | parked ([status](../../status.md#parked)): most users can't install an app in their orgs; a fine-grained PAT plus the broker's fence keeps gh small |
| `git.push.workflows` (installation tokens minted without `workflows`) | no: binds only under installation tokens, parked; under a PAT GitHub's own permission decides |
| branch and tag rules on every ref writer (`access.branches`, `tags`, creation and deletion rules, every REST and GraphQL ref writer marked) | no: binding them means a ref-writer mark on every route gh can call; GitHub's branch protection does it server-side for every client. `access.<kind>.branches` stays parsed and unread ([status](../../status.md#config)); `ask = ["git.push"]` asks every push |
| force-push detection, push options, `--atomic` beyond the parser | no: needs the repo's ancestry the broker doesn't hold; branch protection again |
| the agent relay's confirm-on-sign | no: a named key is the user's explicit choice, and a sign carries no repo to show; an ask per fetch would be noise |
| VS Code attach without leaks (a socket reaper, a bridge-less attach) | no: `devsandbox vscode` refuses on a claim, `--allow-credential-leak` the escape hatch |
| a sandbox's edit to the live config confirmed on the host, signed on top | no: niche (a sandbox working on devsandbox itself); the config's files bind read-only, edits happen on the host |
| leak detection: token shapes in answers the broker didn't rewrite and in the tools' token files | no: auth hosts fail closed, `never` and deny by default keep minting routes shut; a scan of every answer costs every call for a backstop |
| metering: budgets, a model allowlist per profile, over-budget asks, and with them the model routes' retryable `529`, the streaming scan of a model call's `model` | no: the damage is money, bounded by the provider's own limits and dashboard |
| a stream cut mid-answer ending with the provider's transient error event | no: a client already retries a cut stream |
| the agents' side: client code reading the refusal object, a skill teaching it, never asking for a secret | no: the refusal's reason and `do`, in the tool's own error shape, already say what to do; agent features ship their own skills |
| MCP servers' tokens at home: a login on the home (`devsandbox login mcp:<name> --url`), a phantom bearer, the server's host intercepted; a brokered MCP login from the sandbox, per-tool scopes | no: a credential name or kind can't hold `:` (`credentials::check_name`, `claim::check_kind`), one claim per kind allows one server per instance, and a claim whose upstreams come from a login, not its pinned JSON, is a rework of the claim contract; a leaked MCP token is that server's account, leakage the user accepts |
| `devsandbox login` running a provider's browser login on the home (strict path) | no: the brokered login and a pasted token cover it |
| a logout revoking the instance's phantoms locally | no: `rm` drops them |
| a dispatcher reaching its children's fences | no: the config names the repos (`access.github.repos`); an automatic union would widen silently |
| GitHub Enterprise, self-hosted Sentry, non-GitHub git hosts (a home-side `upstreams` override, a claim per host) | later, with npm-registry's config-supplied upstreams (its step 11) |
| gh extensions, `gh copilot`, `gh codespace` | no: other upstreams, outside the claim |
| lending the fence's installation token to out-of-fence reads | no, with the parked App tokens |
| `source = "keyring"` (the macOS keyring) and external stores (`op://…`) | no: refused today ([status](../../status.md#credentials)); the 0600 file store beside `member.key` is the host's bar |
| sealing the file store (`systemd-creds`, a TPM) | no: it's on the host, beside `member.key`, at the same bar |
| one home per credential name fleet-wide, two accounts per tool | moot: no fleet-wide homes |
| devsandbox as an OIDC issuer, Anthropic's workload identity federation, an agent identity per process | later: no static secret at home, but nothing needs them yet |
| per-instance agent settings read from a read-only host file | no: agent features' call |
| the live config's own cleanup (dropping its gh and sentry mounts, revoking the old shared agent tokens) | the user's, after step 1, outside this repo |

## Rollout

1. **`CRED` for placed instances** (*Placed instances*). Enables
   npm-registry's placed instances (*Fleet and placement*: "it follows
   `CRED` over the fleet") and every claim's there: no long-lived token
   in a placed sandbox, the fences and asks holding there, decided by
   the placer; a placed sandbox without a credential no worse than
   today. Then the live config can drop its shared gh and sentry mounts.
   Docs: the broker's and fleet's living docs,
   [images and features](../../architecture/instances/images-and-features.md#credential-claims)
   (*Credential claims*: placed instances' claims wired, not skipped),
   [git](../../architecture/credentials/git.md#lfs)
   (*LFS*: a placed instance's handles on the placer),
   [package cache](../../architecture/daemon/package-cache.md#fleet)
   (*Fleet*: a placed instance's claims wired, its credential-less calls
   still the worker's cache's), `status.md`'s placed-instance limits.
2. **Presence on git pushes** (*Presence on git pushes*). Enables: no tag
   push or branch deletion past the user unnoticed, over git as over
   gh's API; a refused push says why. Docs:
   [broker](../../architecture/credentials/broker.md#presence)
   (*Presence*: receive-pack's ref forms, `report-status` refusals),
   [gh](../../architecture/credentials/gh.md#the-claim) (its push
   note), `status.md`'s push-presence limit dropped.
3. **Agents waiting on asks** (*Agents waiting on asks*). Enables the
   asks of steps 1 and 2 and npm-registry's asked publishes to stay on:
   an agent waits instead of failing. Docs:
   [broker](../../architecture/credentials/broker.md#permission-requests)
   (*Permission requests*: a pending refusal's `do`).

## Open questions

None open: the remaining design calls are the steps'.
