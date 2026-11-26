# 0063: GitHub reads are fenced on the response

Status: accepted (2026-11-26). Builds on
[0058](0058-a-broad-token-is-the-homes-opt-in.md), whose context it
changes: a broad credential's GraphQL and REST reads no longer reach
private repos outside an instance's fence.

## Context

The repo fence refused writes and stripped REST `/repos/{repo}` reads
outside it, but GraphQL queries, REST's repo-less lists (`/search/*`,
`/notifications`, received events) and REST answers of in-fence routes
went back whole. Under a broad credential that was every private repo of
the account: a query enters at any repo and traverses anywhere (`owner {
repositories }`, `node(id:)`, cross-references), so placing a request's
entry point can't fence it. Fine-grained PATs and the home's own GitHub
App aren't available in every org, so the broker fences reads itself.

## Decision

- **The rule is on the answer**: no object of a non-public repository
  outside the instance's fence reaches the sandbox. Public repositories
  pass.
- **GraphQL is rewritten, then pruned.** The broker embeds GitHub's type
  graph with every object type placed (`Repository`, owned by an object
  at a field path, free, or denied) and tests that hold the placement
  complete. Every selection set gets markers (its type and its owner's
  `databaseId` and `visibility`) before it goes upstream, and the answer
  is pruned by them. A field or type the graph doesn't know is refused or
  pruned, never passed.
- **A pruned object is `null`, silently.** No `errors` entry, so gh
  commands with a cross-repo reference keep working; the answer says
  `devsandbox-fence: pruned`.
- **REST answers are scrubbed the same way**: list routes lose their
  items of other private repositories, and every JSON answer has embedded
  repository objects, and objects they own, of other private
  repositories nulled. A repository named only by URL is resolved by the
  home's batched visibility lookup, the one lookup of a name outside the
  fence.
- **Under a fenced GitHub claim, GraphQL and repo-less routes are
  `api.github.com`'s only**, and requests that would make GitHub read
  past the markers (a URL query on `/graphql`, an encoded `/` in a
  repo-less route variable, a compare across forks) are refused.
- **Every fenced GitHub claim**, whatever its credential: a fine-grained
  PAT can reach more than the fence too.

## Consequences

- Counts (`totalCount`, `total_count`), cursors, rate-limit costs and the
  existence of a private repository still show; names next to a pruned
  object stay (`headRefName`).
- Moving to another gh release, or GitHub adding types, means
  regenerating the type graph and placing what the tests report.
- Fork networks share objects: a fork-only commit read by SHA through an
  in-fence parent isn't fenced.
- Marked documents are larger (a `node(id:)` selection grows to about
  21 KiB) and in-fence issue answers cost a cached visibility lookup.
