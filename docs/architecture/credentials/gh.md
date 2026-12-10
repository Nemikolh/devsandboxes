# gh: the github claim and the tests that hold it

What `features/gh` claims and how devsandbox checks that claim against the
gh it installs and against GitHub's GraphQL schema. Read this before
changing the claim's scope table, `fence` or `never` list, or moving to
another gh release. The contract it follows is [claims](claims.md); how the broker
applies a claim is [broker](broker.md), the fence it checks is
[fence](fence.md), git's side is [git](git.md). What isn't built yet:
[status](../../status.md#credentials).

Code and data: the claim in `github.com/devsandboxes/features`'
`src/gh/devcontainer-feature.json`, mirrored by
`tests/fixtures/features/github/devcontainer-feature.json` (same metadata
and claim, a no-op `install.sh`; keep them in step by hand),
`tests/fixtures/gh/routes.json`, `tests/fixtures/gh/schema-extract.json`,
`scripts/gh-schema-extract.py`, `src/broker/gh_claim.rs` (test-only),
`scripts/gh-type-graph.py`, `src/broker/github/type-graph.json`,
`src/broker/github/schema.rs`, `src/commands/run/mod.rs`
(`gh_e2e_child`, `fake_github_api`, `GH_VERSION`).

## The claim

Kind `github`, intercept mode on `api.github.com`, `uploads.github.com`
and `github.com` (git's own proxy port, `git.hosts`), injected as
`Authorization: token …` or git's basic `x-access-token`. The phantom is
`GH_TOKEN` and `~/.config/gh/hosts.yml`; `GITHUB_TOKEN` isn't set, so
tools that only read it stay unauthenticated rather than pick up a
phantom the plan never named. `tokens` takes `github_pat_` and `ghu_`,
and `gho_` from a broad credential only (`tokens.broad`), acting as
`user` or `app`; `check` is `GET /user`, whose `login`
(`checkShows`) `devsandbox login` prints as the account logged in; refusals are GitHub's
JSON `message`. The feature sets `GH_TELEMETRY=false` beside the
phantom: gh posts command names and flags to `cafe.github.com`, no
claim's host, egress no one asked for. `login` is paste, whose `create` page is GitHub's
fine-grained PAT form (`settings/personal-access-tokens/new`) prefilled
with the granted scopes' permissions (`login --owner` prefills the
resource owner; [credentials CLI](../../reference/credentials-cli.md#login)),
or `device` at GitHub's device flow endpoints with no client id: no app ships with the feature, so a device
login names the home's own GitHub App (`login --client-id`; "Device
flow" enabled, the repository permissions the scopes need). Its user
tokens (`ghu_`) expire in 8 hours and refresh for 6 months, renewed by
the broker. A second `device` login is the broad opt-in: gh's own OAuth
app (`clientId` `178c6fc778ccc68e1d6a`, `scope` `repo read:org`, no
`workflow`), marked `broad`, so only `login --broad` uses it. Its `gho_`
token reaches every repo the account can, has no expiry and no refresh
token. The broker's fence still holds it to an instance's repos: writes
outside them are refused, REST `/repos/…` reads outside them go without
the token, GraphQL answers are pruned to them
([broker](broker.md#graphql)), REST's repo-less lists (`/search/*`,
`/notifications`, received events) keep only their and public repos'
items ([broker](broker.md#rest-lists)), and any REST answer has the
objects of other private repos nulled (a timeline's cross-referencing
issue, a private fork's `head.repo`; [broker](broker.md#rest-answers)).
A search goes with the token as sent when its query's `repo:` qualifiers
name only an instance's repos and nothing widens them (`gh search
issues --repo o/r`); another REST issue, repository or commit search
goes with it made public-only (` is:public` appended, so `gh search
issues --owner cli` finds public results only), a code search when
every other repo it names is public; what can't be made so (`OR`, a
visibility qualifier, a code search without `--repo` or with
`--owner`) goes without it (public results, GitHub's anonymous rate
limit, no code search), and a GraphQL search is refused unless scoped. Other counts (`totalCount`, cursors) still count what
was pruned, and a secret gist is still read by its id. `gh auth token | devsandbox
login <credential> --broad --method paste --yes` stores gh's own token
the same way.

Scopes, each with the app permissions it needs:

| scope | covers |
|---|---|
| `api.read` | every GraphQL query, `GET /`, `/rate_limit`, `/meta` |
| `user.read` | `GET /user` |
| `search.read` | repo-less reads: `/search/*`, `/notifications`, received events, `GET /gists/{id}`, licenses, gitignore templates |
| `repo.read` | git fetch and LFS downloads, `/repositories/{id}`, REST reads under `/repos/{repo}/…` (contents, refs, tags, trees, issues, pulls, stacks, comments, releases and assets, labels, milestones, collaborators, rulesets, attestations) |
| `actions.read` | runs, jobs, logs, artifacts, workflows, caches, check runs, statuses |
| `actions.write` | rerun, cancel, delete runs; dispatch, enable, disable workflows; delete caches |
| `pr.write` | REST and GraphQL pull request writes, reviews and review requests, review comment replies, edits and deletes, review threads resolved and unresolved, stack writes (create, add, unstack) |
| `pr.merge` | `PUT …/merge`, `…/merge-async` (stack merges), `mergePullRequest`, auto-merge, the merge queue (`enqueuePullRequest`, `dequeuePullRequest`) |
| `issues.write` | issue, comment, label and assignee writes (shared with PRs: those are issues too) |
| `discussions.write` | discussion mutations |
| `git.push` | receive-pack, LFS locks, ref writes (REST `git/refs`, `createRef`/`updateRef`/`deleteRef`, `createCommitOnBranch`, `updatePullRequestBranch`, `createLinkedBranch`), `merge-upstream`, forks |
| `releases.write` | release and asset writes, uploads included |

A route variable takes one path segment, so paths past the repo that gh
sends with `%2F` (`contents/.github%2Fworkflows%2Fci.yml`,
`git/refs/heads%2Fuser%2Fx`) are listed at each depth gh needs: contents
up to four segments, branch names with up to one `/`. A repo-less
route's variable refuses an encoded `/` or `\` (`/users/me%2Fevents`).
A compare across forks is refused: `compare/{basehead}` with a `:`
(`main...alice:main`, raw or `%3A`) on either side, and a GraphQL
`Ref.compare` whose `headRef` holds one, as GitHub reads `USER:branch`
as another fork of the network and answers its commits through the
in-fence repo. For the same reason a pull request's head names another
owner's fork only when that owner owns the repo or a fence entry:
`POST /repos/{repo}/pulls`'s `head` (`alice:branch`) and
`createPullRequest`'s `headRefName`, and REST's `head_repo` must be a
fence entry. `updatePullRequest` and `PATCH …/pulls/{number}` take no
head. `updatePullRequestBranch` pushes to the pull request's head, so
its head repository must be a fence entry too, and a pull request whose
head fork is deleted is refused; REST's `PUT …/pulls/{number}/update-branch`
is in no scope. `POST /repos/{repo}/merge-upstream` merges the fork's
parent's branch into the fork, so the parent must be a fence entry or
public; a repo that isn't a fork goes to GitHub as is.

Repo settings (`PATCH /repos/{repo}`, topics, archive, delete,
autolinks) take the `administration` permission, which no scope maps
to, so they are `other`; so are repo creation, Actions secrets reads and
variables, gist writes, account keys and Projects. `never` holds deploy
keys, account ssh/GPG/signing keys, repo and org webhooks, collaborator
and org-member invitations, runner registration and JIT tokens, Actions,
Dependabot, Codespaces and environment secret writes, and the
installation, OAuth-token and authorization routes. `presence` names tag
refs, ref deletions, REST `git/refs`, releases (by `tag_name` or id) and
`createRef`/`updateRef`/`deleteRef`, and its `ref` entries
`refs/tags/*` and, on delete, `refs/heads/*`. The broker asks on every
target, whatever the scope allows ([broker](broker.md#presence)), for
the REST routes and mutations that move a ref those entries name: a
tag's update or deletion (`refs/tags/<tag>`), a branch deletion
(`refs/heads/<the path past heads/>`), `POST git/refs` by its body's
`ref`, `createRef` by `input.name`, `updateRef` and `deleteRef` by the
ref the home resolves `input.refId` to; a branch created or updated
through them isn't asked. A release is asked when published at create,
by its `tag_name` (a draft isn't asked), or by `PATCH` (`"draft":
false`), by the `tag_name` the home reads for its id. A push's
receive-pack commands are read against the `ref` entries too: a tag
pushed, moved or deleted and a branch deleted are asked per ref, a
branch pushed isn't, and a refused push gets its reason on each ref in
git's `report-status` ([broker](broker.md#presence)).

`fence`: every mapped mutation lists each input naming a repository or
an object in one (`input.repositoryId`, `input.pullRequestId`,
`input.labelIds[]`, `input.agentAssignment.targetRepositoryId`, …);
`GET /repositories/{id}` its `{id}`; `POST /repos/{repo}/forks` its body's
`organization`, which must be absent or `null` (gh sends `{}` for `gh repo
fork`): a fork into the credential's own account goes as a `git.push`
write on `{repo}`, one into an organization is refused
(`policy::check_fork_body` in `src/broker/policy.rs`). Inputs naming
an actor (`assigneeIds`, `userIds`, `teamIds`, `botIds`, `actorIds`) or
an owner's issue metadata (`issueTypeId`, `statusId`, issue field ids)
aren't fenced: no repository holds them (`NOT_IN_A_REPO` in
`src/broker/gh_claim.rs`). Every mapped mutation has a required `fence`
input or, for `createCommitOnBranch`, a required `branch` that GitHub
resolves only by `id` or `repositoryNameWithOwner`, both fenced: a call
holding none of its `fence` inputs names no repository and is refused.
An input naming its object by URL (`addSubIssue`'s `input.subIssueUrl`)
isn't placed but refused (`BY_URL` in `src/broker/policy.rs`).

## The route table

`tests/fixtures/gh/routes.json` lists, per gh command of the release
`gh` names, the calls it makes: REST request lines with sample values
(`acme/app`, gh's own `%2F` encoding), `graphql query` and `graphql
mutation <name>`. `commands` must each land in a scope
(`every_gh_call_is_placed`, through `broker::route::scope_of`), with
`fence` inputs for each mutation; `outside` lists what stays out of the
table on purpose, with why, and must land in `other` or `never`; `never`
must land in `never`. `every_never_route_is_unreachable` instantiates
each `never` route, and
`every_scoped_route_matches_itself_and_presence_and_fence_name_scoped_routes`
checks no scope's route is shadowed by another's.

It is derived from gh's source at that tag (`github.com/cli/cli`): REST
paths from every `safeurl.JoinPath` call under `api/`, `pkg/` and
`internal/` with the HTTP method of the request that follows it, plus
the URLs gh follows from responses (release `url`/`upload_url`, artifact
`archive_download_url`, logs); mutations from every `graphql:"<name>(input…"`
tag and `<name>(input: $input)` document. To move to another release:
take its source, re-run that extraction (a `grep`/script over
`safeurl.JoinPath(` and `(input`), diff against the table, place each new
call in the claim or under `outside` with a reason, bump `gh` here and
`GH_VERSION` with the release's checksums (`gh_<version>_checksums.txt`)
in `src/commands/run/mod.rs`, and regenerate the type graph from
GitHub's current schema (*The type graph*), classifying any object type
the tests report.

## The schema walk

`tests/fixtures/gh/schema-extract.json` is GitHub's public schema
(`https://docs.github.com/public/fpt/schema.docs.graphql`, from
`github/docs`, CC BY 4.0) trimmed to each mapped mutation's arguments
and every input object reachable from them. Regenerate it whenever the
claim maps another mutation (the test fails until then):

```sh
curl -fsSLO https://docs.github.com/public/fpt/schema.docs.graphql
scripts/gh-schema-extract.py schema.docs.graphql \
  tests/fixtures/features/github/devcontainer-feature.json > tests/fixtures/gh/schema-extract.json
```

`every_mapped_mutation_fences_each_input_naming_a_repo` walks each
mutation's inputs, nested input objects and lists included, and fails on
an input typed `ID`, named `…RepositoryId`, `ownerId` or
`…NameWithOwner`, that its `fence` doesn't name (actors and issue
metadata aside), on an input object holding both `owner` and `name` (no
`fence` input can place that pair), on an input named `…Url` typed
`URI` or `String` that neither its `fence` nor `policy::BY_URL` holds,
and on a `fence` or `BY_URL` input the schema doesn't have or a `fence`
input that isn't an `ID` or `String`.

## The type graph

`src/broker/github/type-graph.json` is GitHub's public schema (the same
SDL, CC BY 4.0) reduced by `scripts/gh-type-graph.py` to the output
types: every object, interface and union reachable from `Query` and
`Mutation` (through field types, implementors and union members, plus the
interfaces and unions a reached object belongs to, as fragments may name
them), each object's and interface's fields with their named return type
(arguments, lists and non-null dropped), each abstract type's possible
object types, the fields returning a list of composites (`lists`) and the
fields taking a required argument (`required`). Regenerate it with:

```sh
curl -fsSLO https://docs.github.com/public/fpt/schema.docs.graphql
scripts/gh-type-graph.py schema.docs.graphql > src/broker/github/type-graph.json
```

`src/broker/github/schema.rs` embeds it (`include_str!`, parsed once)
and answers `field_type`, `possible`, `is_abstract`, `is_composite`,
`is_list` and `takes_required_argument`. A field whose type isn't in the
graph is a leaf. `__typename` is a leaf of every composite type;
`Query.__schema` and `Query.__type` return `__Schema` and `__Type`, which
aren't composite: an introspection subtree is GitHub's public schema,
not repository data.

`class_of` places each object type against the repo fence:

- `Class::Repository`: `Repository` itself, kept when in the fence or
  public.
- `Class::Owned(path)`: owned by the object at the end of a chain of
  fields, kept iff that owner is (owners recurse). Derived for every type
  whose argument-less `repository` field is a `Repository`
  (`repository(name:)` on `Query`, `User` and `Organization` is a lookup,
  not ownership); by hand in `OWNED` otherwise (`ReleaseAsset` →
  `release`, `ClosedEvent` → `closable`, `RepositoryInvitation` →
  `repository`, a `RepositoryInfo`). Timeline events are owned by their
  subject, since `node(id:)` fetches one alone.
- `Class::Free`: holds nothing of a repository by itself; its child
  objects are placed on their own. Derived for connections, edges,
  mutation payloads and `PageInfo`; by hand in `FREE` (profiles,
  GitHub-wide data such as licenses and the advisory database, the
  roots) and in `CONTAINED`: types holding a repository's data that
  name no owner (check annotations, blame ranges, signatures, ruleset
  parameters), free because every path to them goes through an object
  placed otherwise.
- `Class::Denied`: always pruned. `DENIED` lists private content in no
  repository (gists, draft issues, projects, saved replies, star lists,
  org and enterprise administration, org audit-log entries without a
  `repository`, identities, sponsorship finances) and repository data
  with no field path to its repository (`DeployKey`, `Environment`,
  `Workflow`, `UserContentEdit`, rulesets, events like
  `CommentDeletedEvent`).

Hand entries that need a reason, by table:

- `OWNED`: the blocking, blocked, parent and sub-issue events name only
  the other issue, the one path to a repository they have.
  `CrossReferencedEvent` is owned by its `target`, `MarkedAsDuplicateEvent`
  by its `duplicate` and `ReferencedEvent` by its `subject` (the timeline
  each sits in; the source issue or commit is placed on its own).
  `Comparison` follows `baseTarget`: both targets are in the compared
  repository, since the marker pass refuses a `headRef` naming another
  fork. `PackageVersion` follows `package`, so a package without a
  repository is pruned. `PendingLabelSuggestion` follows its `label`, a
  repository's.
- `FREE`: `ContributionCalendar*` and `ContributionsCollection` (a user's
  counts, private ones only as counts), `IssueType` (an organization's
  names), `RepositoryCopilotCodeReview*` and `RepositoryInteractionAbility`
  (a repository's settings, reached under the repository or in the payload
  of the write updating them, which the write fence places),
  `RepositoryTopic` (a topic and its URL), `SecurityAdvisory*` (the
  advisory database is public), `Team` (membership and names; gh shows
  teams as reviewers).
- `DENIED`: `AddedToProjectEvent` and `UserBlockedEvent` have no path to
  the issue whose timeline they are in; `IssueFieldAddedEvent` (an
  organization's issue fields) likewise; `IssueTypeAddedEvent` likewise
  and its `intent` holds an agent's rationale about the issue;
  `PendingAssigneeSuggestion` has no path to its issue; `RepositoryRule`'s
  source may be an organization or an enterprise; `SponsorsListing` holds
  billing, payout and contact details next to the public profile;
  `SubscribedEvent`'s `subscribable` may be a team, which places nothing;
  `TextMatch` is a fragment of a search hit, on its edge next to the hit's
  own prune; `ReviewStatusHovercardContext` names a pull request only by
  the hovercard's argument; `DeploymentReview`, `PullRequestStack`,
  `UserContentEdit` and `Workflow` have no path to their repository or
  comment.

The tests in `src/broker/github/schema/tests.rs` fail on a reachable
object type classified zero or several times (derived and hand tables
may not overlap), on a hand entry the graph doesn't have, on an `Owned`
path that doesn't resolve field by field (a composite, not a list, no
required argument) to an object classed `Repository` or `Owned`, or to
an interface or union whose possible types all are (`Denied` ones
aside), on a cycle among owners, on a `CONTAINED` type that is a `Node`
or that `Query` or `Mutation` reach through `Free` types only, and on a
field of `NODE_QUERY` (`src/broker/github.rs`) the graph doesn't hold.

## End to end

`gh_through_the_broker_end_to_end_with_docker` runs the pinned gh
(`GH_VERSION`, its linux tarball checksummed at image build) in a debian
image under the github fixture's claim, with `api.github.com` marked
private and dialed at a loopback mock (`fake_github_api`), the folder's
origin `allowed-org/app` its fence: `gh auth status` exits 0, `gh api`
reads `allowed-org/app` with the token and `other/lib` stripped
(`devsandbox-fence: outside`), a `createPullRequest` naming the fenced
repo's node id passes and one naming `other/lib`'s is refused with the
broker's reason before reaching the mock. Every GraphQL call reaches the
mock marked and is answered with the markers GitHub would send; a `gh
api graphql` query for `other/secret` (private, its id pinned by no
entry) prints `{"data":{"repository":null}}` with `devsandbox-fence:
pruned`. The mock sees the token only on calls inside the fence or
repo-less (gh's `token …`, the home's id lookups' `Bearer …`), never the
phantom.

## The installer

`src/gh/install.sh` bakes gh into `/usr/local/lib/gh` through
`gh-update.sh --bake` (release tarball, checked against the release's
checksums), installs `gh-launcher.sh` as `/usr/local/bin/gh` and
`gh-update.sh` as `/usr/local/lib/gh/gh-update`. The feature mounts
`${sharedVolumes}/gh-bin` at `/var/lib/devsandbox/gh/bin`, read-only in
the sandbox as every update's dir is (`commands::run::image::feature_container_opts`); the
launcher runs `<dir>/<current>/gh` from there when the sandbox can't
write it, else the baked gh. The feature's `gh` update
(`customizations.devsandbox.updates`) runs `gh-update <dir> [version]` in
a container from the sandbox's features image with only that dir
writable, on the daemon's schedule or by `devsandbox update gh`
([update-cli](../../reference/update-cli.md)).
