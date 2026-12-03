# Credentials decisions

The rules that shape the GitHub credential: how a broad token is granted
and how the broker fences what any GitHub credential can read, and how
permission requests outlive their daemon, each with why and what was
rejected.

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
  lives in the claim.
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
  needlessly.
- Code: `broker::github::Fence::pinned_ids`, `broker::github::prune::prune`,
  `broker::github::scrub::scrub`, `broker::github::search::decide`

## Revoking

`devsandbox access revoke <credential>` removes the secret from the store
before its entry in `credentials.toml`, so a failure in between leaves an
entry that serves nothing, never a secret nobody lists. An OAuth credential's
token stays valid at the provider until it expires: no claim declares a
revocation endpoint to call. `access revoke <request id>` drops a kept answer
or rule without asking: the calls it covered are asked again, nothing is lost.

- Code: `commands::access::revoke_credential`

## Login order

`devsandbox login` approves the claim first, then asks for the login method
(a refused claim never asks; `--yes` approves, it doesn't pick the method),
checks the token and each `--org` slug against the claim's routes (a slug the
token can't reach would only ever be refused upstream, and a home may be
offline: an unreachable check warns and stores unchecked), and stores the
secret before the claim's approval is recorded: a claim approved without a
secret serves nothing. A broad entry's reach is agreed when it is made, so a
re-login doesn't ask again. The paste login's token page makes a narrow token;
a broad paste is a token at hand (`gh auth token`), so it opens no page.

- Code: `commands::login`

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
removal failed is not given.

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
  restart loses them.
- Code: `broker::asks::Registry::load`, `broker::asks::Registry::drain`,
  `credentials::open_asks`, `broker::serve::Service::hold`
