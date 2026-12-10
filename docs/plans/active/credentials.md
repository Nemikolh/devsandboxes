# Credentials

Status: planned, nothing of it built (*Rollout*). What is left of
the credential work once the broker, gh, sentry, git's pass-through,
the agents' logins, the agents' waits on asks and `CRED` for placed
instances shipped; it replaces the credential-broker,
github-and-sentry-access, git-gateway and agent-credentials plans (git
history keeps them). `CRED` for placed instances, which
[npm-registry](npm-registry.md) builds on, was this plan's first step.

What's built is in the living docs: the [broker](../../architecture/credentials/broker.md)
(policy, the repo and org fences, permission requests and `presence`,
brokered logins), placed instances' credentials on the member that
placed them, over `CRED` ([broker](../../architecture/credentials/broker.md#placed-instances),
[fleet](../../architecture/daemon/fleet.md#cred)),
the [claim contract](../../architecture/credentials/claims.md),
[gh](../../architecture/credentials/gh.md), [sentry](../../architecture/credentials/sentry.md),
[git](../../architecture/credentials/git.md), the [provider claims](../../architecture/credentials/providers.md),
the [member CA](../../architecture/credentials/ca.md), the agent relay's
[key filtering](../../architecture/helper/ssh-agent.md#key-filtering),
and their [decisions](../../architecture/credentials/decisions.md)
(what the broker doesn't guard, network isolation and sandboxes that
are the host among it: [Credentials, not the network](../../architecture/credentials/decisions.md#credentials-not-the-network)).
Limits of what's built: [status](../../status.md#credentials).
Your checkout's own git is the git guard on the bound `.git`
([mounts and state](../../architecture/instances/mounts-and-state.md#git-guard))
and opt-in clones ([git-guard](git-guard.md)).

## Goal

For a developer working locally, a supply-chain attack in a sandbox
can't destroy them. What's left of that here: **tag pushes and branch
deletions asked** over git, as they already are over gh's API.

Some leakage and bounded damage are accepted: a public read out of the
fence, a push to a branch in the fence, a client that ignores the proxy
env reaching the internet with nothing redeemable. DX comes first: every restriction has an escape
hatch (a config grant, `ask`, an `always` answer, the user's own key
passing uninjected, a feature left out), and a
warning beats a refusal where the damage is bounded.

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

## Ideas weighed

Each line is an item of the four old plans this one dropped, or an
option weighed for a step, and why.

| idea | verdict |
|---|---|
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
| devsandbox as an OIDC issuer, Anthropic's workload identity federation, an agent identity per process | later: no static secret at home, but nothing needs them yet |
| per-instance agent settings read from a read-only host file | no: agent features' call |
| the live config's own cleanup (dropping its gh and sentry mounts, revoking the old shared agent tokens) | the user's, outside this repo, now that placed sandboxes get phantoms |

## Rollout

1. **Presence on git pushes** (*Presence on git pushes*). Enables: no tag
   push or branch deletion past the user unnoticed, over git as over
   gh's API; a refused push says why. Docs:
   [broker](../../architecture/credentials/broker.md#presence)
   (*Presence*: receive-pack's ref forms, `report-status` refusals),
   [gh](../../architecture/credentials/gh.md#the-claim) (its push
   note), `status.md`'s push-presence limit dropped.

## Open questions

None open: the remaining design calls are the steps'.
