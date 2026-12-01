> Archived 2026-11-26. Historical, may be wrong; do not use as a reference.
> Current: [architecture/credentials/broker.md](../../architecture/credentials/broker.md), [Fenced GitHub reads](../../architecture/credentials/decisions.md#fenced-github-reads)

# GitHub read fence

The repo fence ([fence](../../architecture/credentials/fence.md)) keeps
writes, git and REST `/repos/…` reads inside an instance's repos, but
GraphQL queries and REST's repo-less reads (`/search/*`, `/notifications`,
received events) go out credentialed and come back whole. Under a broad
credential ([Broad tokens](../../architecture/credentials/decisions.md#broad-tokens))
that's every private repo the account can see: checked live, a sandbox
read the tree and a file of a private repo outside its fence over
GraphQL, listed all 114 private repos, and `search/issues?q=is:private`
returned 16,545 private issues. A fine-grained PAT or the home's own
GitHub App isn't an answer for orgs that allow neither, so the broker has
to fence reads itself.

The rule: **a response never holds an object of a non-public repository
outside the instance's fence.** The broker enforces it on the response,
not the request: a query can enter at any repo and traverse anywhere
(`repository(fenced) { owner { repositories { … } } }`, `forks`,
cross-references, `node(id:)`, `search`), so naming the entry point isn't
enough.

## Decisions

1. **Response-side, schema-driven.** The broker rewrites each GraphQL
   document to add a marker to every selection set (the object's type and,
   for an object owned by a repository, that repository's `databaseId`
   and `visibility`), then prunes the response by the markers and strips
   them. It needs GitHub's schema at runtime: a type graph generated from
   GitHub's public schema, embedded in the binary.
2. **Every fenced GitHub claim, whatever the credential.** The read fence
   applies to every call carrying a fenced claim's phantom to
   `api.github.com`, broad credential or not: a fine-grained PAT may reach
   more than the instance's fence too. (Mine.)
3. **Public repos pass.** `visibility: PUBLIC` keeps an object whatever
   the fence, so `gh repo view cli/cli` and friends keep working with the
   credential. `PRIVATE` and `INTERNAL` outside the fence are pruned.
4. **A pruned object is `null`, silently.** No `errors` entry: gh fails a
   whole command on any GraphQL error, and a `null` decodes to a zero
   value, so `gh pr view` with a cross-repo closing reference still works.
   The response carries `devsandbox-fence: pruned` and its `access.log`
   line counts what was pruned. Nulling a `NON_NULL` field breaks the
   GraphQL contract; accepted, since only out-of-fence private data
   triggers it. (Mine.)
5. **Fail closed.** A field the type graph doesn't know is refused (400,
   naming the type and field); a type the classification doesn't place is
   pruned; a marker missing or `null` where the type needs one prunes the
   object; a response that isn't JSON, or is over
   `rewrite::MAX_REWRITE`, is refused (502), as an org list is.
6. **Metadata that stays.** `totalCount`, search `issueCount` /
   `total_count`, contribution counts, `pageInfo` cursors and rate-limit
   costs still count what was pruned. Existence of a private repo shows
   (`null` vs GitHub's "Could not resolve"). Accepted, as
   credential-broker already accepts metadata leaks under `as = "user"`.
7. **Repo-less REST lists are filtered the same way**, per item, by a
   table of the claim's repo-less `GET` routes that answer repo data
   (`/search/repositories`, `/search/code`, `/search/commits`,
   `/search/issues`, `/notifications`,
   `/users/{user}/received_events`). `/search/issues` items carry only
   `repository_url`, so the home looks up the visibility of their
   out-of-fence repos itself, in one batched GraphQL call per page,
   cached as the fence's lookups are (`github::Cache`); unresolved
   means dropped.
8. **Not repo data, out of scope**: `GET /gists/{gist_id}` (a secret
   gist by id), user and org profile fields. GraphQL's gist, draft-issue
   and team-discussion types are pruned (decision 5 classifies them
   `Denied`); the REST gist route goes to *Parked*.

## Mechanism

### The type graph

`scripts/gh-type-graph.py` reads GitHub's SDL
(`https://docs.github.com/public/fpt/schema.docs.graphql`, CC BY 4.0;
the same source as `scripts/gh-schema-extract.py`) and writes
`src/broker/github/type-graph.json`: for every composite output type
reachable from `Query` and `Mutation`, its fields' named return types
(arguments, lists and non-null dropped), each interface's and union's
possible types, and the attribution. Embedded with `include_str!` and
parsed once. Regenerated when `GH_VERSION` is bumped
([gh](../../architecture/credentials/gh.md), *The route table*).

Each object type is classified (`src/broker/github/schema.rs`):

- **`Repository`**: the repository itself.
- **`Owned(path)`**: owned by the repository at `path`, a chain of
  fields ending on something placed: `repository` for the types whose
  `repository` field is `Repository` (derived: 88 today), else by hand
  (`ReleaseAsset` → `release`, `ClosedEvent` → `closable`, …). A field
  returning an interface or union is fine: the owner object is placed by
  its own marker.
- **`Free`**: holds nothing of a repository by itself (`User`,
  `Organization`, `Bot`, `License`, `RateLimit`, connections, edges,
  `PageInfo`, mutation payloads). Its fields' objects are placed on their
  own. Connections, edges and `*Payload` are derived; the rest by hand.
- **`Denied`**: private content in no repository (`Gist`, `DraftIssue`,
  team discussions, saved replies, enterprise-only types): always pruned.

About 345 reachable types need a hand classification (231 of them
`Node`s). A test fails on any reachable object type left unclassified, on
an `Owned` path that doesn't resolve through the graph, and on a `Free`
type with a field typed `Repository` or `RepositoryInfo` that isn't a
connection to them (those must be `Owned` or have the field's objects
placed on their own).

### The markers

`graphql.rs` reads the document as it does now. For a fenced claim's
GraphQL call it also records, per selection set, its type (from the
operation root, each field's return type, each fragment's or inline
fragment's type condition) and the byte offset of its closing `}`. Then
it inserts marker text before each `}`, leaving every other byte of the
document as sent:

- every selection set: `dsbx__t: __typename`;
- type `Repository`: `dsbx__id: databaseId dsbx__vis: visibility`;
- `Owned(path)`, for object type `T`: `dsbx__<f>: <f> { <markers of f's
  type> }` along the path, so an owner is placed by the same rule;
- abstract type: `... on <T> { <T's markers> }` for each possible type
  whose classification needs more than `__typename`.

An owner marker's alias is `dsbx__<T>__<f>`, `T` the type (object or
interface) the marker is written for: GraphQL refuses two fields of one
response name whose types differ, nullability included
(`Issue.repository: Repository!` against a nullable `repository`
elsewhere), so only the same type's same marker may merge, and it's
identical. (Corrected during step 2: `dsbx__<f>` alone would collide.)
`dsbx__t`, `dsbx__id` and `dsbx__vis` are the same field and type
wherever they appear. A document naming anything `dsbx__…` is refused. So
is a field the graph doesn't have on its parent type (decision 5). The
rewritten document is what goes upstream: the body is sent decoded,
without its `Content-Encoding`, its length recomputed.

### The prune

`src/broker/github/prune.rs` walks the response's `data`. For each
object with `dsbx__t`:

- `Denied`, or an unclassified type: `null`;
- `Repository`: kept when `dsbx__id` is an entry's pinned id or
  `dsbx__vis` is `PUBLIC`, else `null`;
- `Owned`: kept when every owner object its markers hold is kept (owner
  first, so a nested owner is decided by the same rule); no owner marker,
  or a `null` owner, prunes;
- `Free`: kept.

Then every `dsbx__…` key goes, kept objects included. The fence's pinned
repository ids come from policy (`Injection`, resolved once per call
through `github::Fence`'s pins, as `place_input` does); an entry whose pin
can't be resolved has no id, so its objects are pruned too.

### REST lists

`src/broker/github/lists.rs`: route → where each item names its
repository (`items[]` itself with `id` / `private` for
`/search/repositories`; `items[].repository` for code and commits;
`[].repository` for notifications; `[].repo` plus `public` for received
events; `items[].repository_url` for issues). An item is kept when its
repository is an entry's pinned id or name, or public; otherwise it's
removed. Wired like `rewrite::org_list` in `Respond::write`. A test fails
when a repo-less `GET` route of the github fixture claim's scopes is
neither in this table nor in the table's list of routes that hold no repo
data (`GET /user`, `/users/{user}`, `/licenses…`, `/gitignore…`, `/`,
`/rate_limit`, `/meta`, `/gists/{gist_id}`).

## Steps

Each step is one commit, checked with `cargo test --workspace` and no new
`cargo clippy --workspace --all-targets` warnings in the files it
touches.

### Step 1: the type graph and its classification

- `scripts/gh-type-graph.py` (model: `scripts/gh-schema-extract.py`, its
  `strip`/`blocks` helpers; unions span lines as `union X =\n | A\n | B`).
  Output `src/broker/github/type-graph.json`, compact, sorted, with
  `source` and `license` fields as `tests/fixtures/gh/schema-extract.json`
  has.
- `src/broker/github/schema.rs` (declare from `src/broker/github.rs`,
  which already has `#[cfg(test)] mod tests;` in `github/`):
  - the parsed graph: `field_type(type, field) -> Option<&str>`,
    `possible(abstract) -> &[String]`, `is_abstract`, `is_composite`;
  - `Class { Repository, Owned(&'static [&'static str]), Free, Denied }`
    and `class_of(type) -> Option<Class>`, derived where the rules above
    say, hand tables (`OWNED`, `FREE`, `DENIED`) for the rest, each with
    the one-line why for a non-obvious entry;
  - the tests: every reachable object type classified exactly once,
    every `Owned` path resolving, the `Free` check above, and the graph
    holding the fields `NODE_QUERY` (`github.rs`) uses.
- Nothing wired yet. Docs: a *The type graph* section in
  `docs/architecture/credentials/gh.md` (where it comes from, how it's
  regenerated, what the classes mean), and the regeneration line next to
  `GH_VERSION`'s bump steps in *The route table*.

### Step 2: the markers

- `src/broker/graphql.rs`: the lexer keeps each token's byte offset; the
  parser keeps type conditions (fragment and inline) and each selection
  set's closing offset, still discarding nothing it reads today. The
  strictness in the module header stays as is.
- `src/broker/graphql/mark.rs`: `mark(query: &str, schema) -> Result<String,
  String>` per *The markers*, over the operation the request runs and every
  fragment it spreads. Refuses `dsbx__` names and unknown fields.
- Tests (`graphql/tests.rs` or `graphql/mark.rs`'s own): markers on objects,
  `Repository`, `Owned` paths, interfaces (`node`, `nodes`, `search`),
  named and inline fragments, aliases, `@include`/`@skip`, block strings
  and escapes kept byte-exact outside the insertions, the refusals.
- Nothing wired yet. Docs: `docs/architecture/credentials/broker.md`'s
  GraphQL section names the marker pass.

### Step 3: the prune, wired

- `src/broker/github/prune.rs` per *The prune*, pure over the body, the
  fence's ids and `schema`.
- `src/broker/policy.rs`: for a fenced claim's GraphQL call to
  `api.github.com`, put the fence's pinned repository ids on `Injection`
  (`fence_for` → `github::Fence`, as `graphql_scopes` uses it).
- `src/broker/serve.rs`: the GraphQL body (`graphql_body`, `pre`) is
  marked before `forward` sends it (decoded, `Content-Encoding` dropped,
  `Content-Length` recomputed; a mark refusal answered as `graphql_body`'s
  are); `Respond` gets a GraphQL prune next to `orgs` (buffered under
  `max_rewrite`, refused past it or when not JSON), the
  `devsandbox-fence: pruned` header and the `access.log` reason.
- Tests: prune units (in fence, public, private out, internal, nested
  owner, `Denied`, unclassified, missing marker, markers stripped);
  `serve/tests.rs` end to end over a mock upstream (the marked document
  reaches it, an out-of-fence private repo comes back `null`);
  `gh_through_the_broker_end_to_end_with_docker`'s `fake_github_api`
  (`src/commands/run/mod.rs`) answering marked documents, plus a query for
  a private repo outside the fence coming back `null`.
- Docs: `gh.md` (*The claim*: GraphQL reads are fenced now; *End to end*),
  `broker.md` (the prune), `fence.md`, `docs/reference/credentials-cli.md`
  (the `--broad` paragraph), `docs/status.md` (the "GraphQL queries aren't
  fenced" limitation replaced by decision 6's metadata line). The
  `--broad` confirmation in `src/commands/login.rs` stops saying GraphQL
  reads aren't fenced (it should say what still reaches outside: REST
  search until step 4, metadata counts).

### Step 4: REST lists

- `src/broker/github/lists.rs` per *REST lists*; the `/search/issues`
  visibility lookup on `github::Live` (`Lookup` gains a batched
  `visibility(repos)`; cached in `github::Cache` with its TTLs).
- `src/broker/policy.rs` / `serve.rs`: the list filter on `Injection` and
  `Respond`, as `OrgList` / `OrgFilter` are.
- Tests: per route, the completeness test above, the issues lookup
  batched and cached, unresolved dropped.
- Docs: `gh.md`, `broker.md`; `docs/status.md`: the REST gist route under
  *Parked*; `login.rs`'s confirmation updated again.

### Step 5: adversarial review

A subagent that hasn't seen the implementation's briefs tries to get
data of a private repo outside the fence through the broker. It works
from the code and a mock upstream, not the live account. It reports
gaps; it doesn't fix them. The user picks what gets fixed before the plan
closes.

Found, and picked for fixing (A: the read fence; B: REST gaps from
before it):

- **A1**: GraphQL and the REST lists are only fenced on `api.github.com`,
  but route matching ignores the host, so `POST /graphql` or
  `GET /search/issues` to `uploads.github.com` or `github.com` goes out
  credentialed, unmarked and unfiltered.
- **A2**: under the read fence, the tool's URL query string
  (`/graphql?query=…`) and `Content-Type` go upstream next to the marked
  body, a second document GitHub might read.
- **A3**: `/search/issues` keeps an item by an entry's name without a
  lookup, so a repository that took an entry's old name passes.
- **A4**: a `%2F` in a repo-less route's variable (`/users/me%2Fevents`)
  goes out credentialed; if GitHub decodes it, it reaches routes outside
  the claim.
- **A6** / **B2**: compare across a fork network (GraphQL
  `Ref.compare(headRef: "alice:main")`, REST
  `compare/main...alice:main`) reads a private fork's commits and patches
  through an in-fence repo.
- **B1**: REST answers embed objects of other repositories: an issue
  timeline's `cross-referenced` event holds the referencing issue (title,
  body) of any repository.
- **B3**: likewise a private fork's repository object in a pull request's
  `head.repo`, a run's `head_repository`, a `ForkEvent`'s `forkee`.

Parked or accepted (into `docs/status.md` at close): **A5** names next to
a pruned owner (`headRefName`, `headRepositoryOwner`, a cross-reference's
`url`); **A7** `*HTML` fields and hovercards; **B4** fork-only commits
read by SHA through an in-fence parent (GitHub's shared fork-network
object store; no API tells a fork's commit from the parent's); **B5**
rulesets naming other repositories; a public repository outside the
fence keeps its non-public parts (alerts, collaborators, protection).

#### Step 5a: one host for the read fence (A1, A2)

- `src/broker/policy.rs`: for a fenced claim, a GraphQL call or a
  repo-less route (`Placed::RepoLess`) to any upstream but `github::API`
  is refused, naming the host.
- Under the read fence, `POST /graphql` with a query string is refused,
  and the marked body goes with `Content-Type: application/json`
  whatever the tool sent (`serve.rs`, `Target::send` /
  `upstream_headers`).
- Tests in `policy/tests.rs` and `serve/tests.rs`; docs `broker.md`.

#### Step 5b: strict repo-less variables and issues by id (A3, A4)

- `route.rs`: a route variable of a route without `{repo}` refuses an
  encoded `/` or `\` (`%2F`, `%5C`, any case).
- `github/lists.rs`: a `/search/issues` item's repository is always
  looked up (entries included), kept only by a pinned id or `PUBLIC`.
- Tests; docs `broker.md` (*REST lists*), `fence.md`.

#### Step 5c: no compare across forks (A6, B2)

- REST `compare/{basehead}` (and any claim route taking a `base...head`)
  refuses a `:` in either side (`USER:branch` names another fork).
- GraphQL: `graphql::mark_body` refuses `Ref.compare` whose `headRef`
  (literal or variable) holds a `:`.
- Tests; docs `gh.md`, `broker.md`.

#### Step 5d: embedded repositories in REST answers (B1, B3)

A fenced claim's injected REST answer from `api.github.com` that's JSON
is scrubbed (`src/broker/github/scrub.rs`) the way GraphQL is pruned:

- a repository object (an object with `full_name`, `private` and an
  integer `id`) that's private and not pinned becomes `null`;
- an object owned by one (its `repository` is such an object, or its
  `repository_url` names a repository that doesn't resolve to a pinned id
  or a public one through the visibility lookup) becomes `null`;
- `null`ed objects are counted in `devsandbox-fence: pruned` and the log
  line; a JSON answer past `MAX_REWRITE` is refused (502); non-JSON
  answers (raw contents, logs, archives) pass, they're the route's own
  repository.

The lists' filter keeps its job (removing items); the scrub runs after it
on every fenced JSON answer. Tests: timeline `source.issue`, pull
`head.repo`, `actions/runs` `head_repository`, `ForkEvent.forkee`, a
fork's `parent`/`source`, in-fence and public objects kept. Docs
`broker.md`, `gh.md`, `fence.md`.

### Step 6: close

What's true moves into the living docs (checked against the code), an
ADR records the response-side read fence (decisions 1–5 and 7), the
*In progress* line goes, remaining limits go into `docs/status.md`, and
this plan moves to `docs/plans/archive/`.
