> Archived 2026-11-26. Historical, may be wrong; do not use as a reference.
> Current: [architecture/credentials/broker.md](../../architecture/credentials/broker.md), [Fenced GitHub reads](../../architecture/credentials/decisions.md#fenced-github-reads), [Fenced GitHub reads](../../architecture/credentials/decisions.md#fenced-github-reads)

# GitHub read fence: hardening

The read fence ([Fenced GitHub reads](../../architecture/credentials/decisions.md#fenced-github-reads),
[broker](../../architecture/credentials/broker.md#graphql)) runs live.
A second adversarial pass, probing the live broker read-only, found four
more ways past it:

- **F1** (critical, confirmed live): `?callback=x` makes GitHub answer
  JSONP (`Content-Type: application/javascript`), so the REST scrub,
  which reads JSON-typed answers only, passes it whole. A `tahul/zidane`
  issue timeline returned a cross-referencing issue of private
  `stackblitz/pit` (title and body).
- **F2** (high, confirmed live): a credentialed search answers whether a
  word appears in a private repo outside the fence: items are removed,
  but `total_count` / `issueCount` (`repo:Nemikolh/docs the` → 31,
  nonsense → 0) and the `Link` header's `rel="last"` / `rel="next"`
  still count them. Zeroing the counts can't hide `Link`, nor the
  difference between a mixed public-and-private query and the public one.
- **F3** (medium, unverified, a write): `POST /repos/{repo}/pulls` with
  `"head": "alice:branch"`, or `createPullRequest` with `headRefName:
  "alice:branch"`, makes a private fork's branch a pull request of the
  in-fence repo, whose commits and diff are then read through in-fence
  routes. REST body inputs aren't placed (`policy` header), and
  `headRefName` isn't a `fence` input.
- **F4** (low, unverified): `received_events` keeps an event by its own
  `public` flag, the repo's visibility when it happened.

## Decisions

1. **A search goes with the credential only when it's scoped to the
   fence**; any other goes without it (public results only). Scoped: `q`
   holds at least one `repo:` qualifier, every `repo:` names a fence
   entry, and nothing widens it: no `OR`, `AND`, `NOT`, parentheses,
   negated qualifier (`-repo:`), `org:`, `user:`, `owner:`. Quoted text
   is text. GraphQL `search(query:)` can't go anonymous, so an unscoped
   one is refused. Consequence: public search outside the fence is
   anonymous (GitHub's 10-a-minute limit), and public code search outside
   it fails (GitHub requires auth for it). The user chose this; a plain
   conjunction rule is mine (`repo:fence/x OR is:private` would escape).
2. **JSONP is refused** under a fenced GitHub claim (a `callback` query
   parameter, any case), and a fenced `2xx` REST answer that isn't JSON
   is refused unless its type is a known raw content type.
3. **A pull request's head may name another owner only when that owner
   holds a fence entry** (or is the repo's own owner). A user has one fork
   per network, so `X:branch` names X's fork. (Mine; X owning a fence
   entry outside this network and a fork in it is the edge left.)
4. **Received events are kept by lookup**, never by their `public` flag.

## Step 1: no JSONP, strict REST types (F1)

- `src/broker/policy.rs` `steps`: for a fenced claim serving `github::API`
  (`serves_api`), a REST call whose query string has a `callback`
  parameter (`callback=`, any case, raw or percent-encoded name) is
  refused 400. Landmark: the query-string refusal for GraphQL in the same
  function.
- `src/broker/serve.rs` `Respond::write` / `Scrub`: a `2xx` answer under
  the scrub whose type isn't JSON (`json_type`) is refused 502 unless it's
  in an allow-list: `application/vnd.github.raw`, `.v3.raw`, `.diff`,
  `.v3.diff`, `.patch`, `.v3.patch`, `.html`, `.v3.html`, `.sha`,
  `text/plain`, `text/html`, `application/octet-stream`,
  `application/zip`, `application/gzip`, `application/x-gzip`,
  `application/x-tar`, `image/*`, or an empty body (`Length::Empty` or no
  `Content-Type`). Non-`2xx` passes as today. Check what gh's raw,
  release, log and archive downloads get (most redirect elsewhere) and
  that the e2e (`gh_through_the_broker_end_to_end_with_docker`) passes.
- Docs: `broker.md` (*REST answers*), `fence.md`; `docs/status.md`: the
  "REST scrub reads only JSON-typed answers" limitation becomes the
  allow-list's.

## Step 2: searches scoped to the fence (F2)

- `src/broker/github/search.rs` (new, pure): `scoped(q: &str, names:
  &BTreeSet<String>) -> bool` per decision 1, with a test table
  (qualifier case, `repo:` values normalized by `fence::normalize`,
  quotes, `OR`/`NOT`/parentheses, `-repo:`, `org:`/`user:`/`owner:`,
  `+`-encoded and percent-encoded `q`, a `q` given twice).
- `src/broker/policy.rs`: a fenced claim's `GET /search/*` (the `LISTS`
  search routes) whose `q` isn't scoped goes `Action::Outside` (stripped;
  `cx.outside` names why), scoped ones keep today's path (list filter and
  scrub). The outside-401 refusal in `serve.rs` `forward` names the
  search, not a repo.
- `src/broker/graphql/mark.rs`: `Query.search(query:)` (literal or
  variable, as `same_fork` resolves `headRef`) unscoped is refused; the
  marker pass needs the fence's entry names, so `mark`/`mark_body` take
  them (from the instance's fence, as `graphql_body` is called before
  policy: read the names the same way policy's `fence_for` does, or move
  the refusal to policy with the parsed document; implementer's call,
  explained).
- Docs: `broker.md` (*REST lists*, *GraphQL*), `gh.md` (*The claim*),
  `fence.md`; `docs/status.md`: the counts limitation says search counts
  are only ever the fence's; a line for anonymous public search (rate
  limit, no code search outside the fence).

## Step 3: pull request heads (F3)

- REST `POST /repos/{repo}/pulls`: its JSON body is read before policy
  (as `presence_body` reads one; `serve.rs`), and `head` holding `X:` is
  refused unless X is `{repo}`'s owner or owns a fence entry; `head_repo`
  (`owner/name`) must be a fence entry.
- GraphQL `createPullRequest`: `headRefName` holding `X:` is refused
  under the same rule (the repo's owner from `repositoryId`'s placement).
- Tests in `policy/tests.rs`, `serve/tests.rs`; docs `broker.md`,
  `gh.md`, `fence.md`; `docs/status.md`: the edge in decision 3.

## Step 4: received events by lookup (F4)

- `src/broker/github/lists.rs` `List::ReceivedEvents`: the event's
  `repo.name` goes through the batched visibility lookup like
  `/search/issues`; kept by a pinned id or `PUBLIC`, the `public` flag
  ignored.
- Tests; docs `broker.md` (*REST lists*).

## Step 5: adversarial pass

A third red-team pass over steps 1–4 and the whole fence, live read-only
probes allowed as in the second. Report only; the user picks fixes.

Found (third pass) and judged against the user's risk model (most to
least critical: tampering with a repo outside the fence, reading its file
contents, exfiltrating through GitHub once egress is restricted;
metadata is low risk):

- **E** (tampering): `updatePullRequestBranch` on an in-fence PR whose
  head is a fork outside the fence pushes to that fork (placed only by
  `input.pullRequestId`); with a base the sandbox pushed, arbitrary
  content. Fix.
- **A** (file contents): `POST /repos/{fork}/merge-upstream {"branch"}`
  merges a private parent's branch outside the fence into an in-fence
  fork. Fix.
- **C** (low-grade tampering): `addSubIssue(subIssueUrl:)` isn't a fence
  input. Fix, plus refusing a fenced mutation whose `fence` inputs are all
  absent.
- Documented, not fixed: **B** account-wide filter counts
  (`viewer.issues(labels:)`), **D** `ETag`/`Last-Modified` of scrubbed
  answers, **F** `RepositoryTopic` names by node id, **G** a folder's
  remotes recorded from a `.git/config` another sandbox could write, and
  CI on in-fence repos as the channel once egress is restricted.

The judge also called some landed fixes overkill; the user picked
relaxing all four (steps 10–11).

Checked live (credentialed, scoped to `tahul/zidane`): `is:public`
filters issue, repo and commit search counts (36 → 0, 1 → 0, 443 → 0),
and of conflicting visibility qualifiers the last wins (`is:public
is:private` → 36, `is:private is:public` → 0).

## Step 6: pull request branch updates (E)

- `policy.rs` `graphql_scopes`: `updatePullRequestBranch` is placed by
  its pull request's head repository too: the home resolves
  `input.pullRequestId` to `headRepository { databaseId }` (a
  `github::Lookup` method next to `node`/`ref_name`, not cached: a PR's
  head can change), which must be a pinned id, else refused naming it; a
  PR with no head repository (deleted fork) → refused.
- Tests, docs (`broker.md` *GraphQL*, `gh.md`, `fence.md`).

## Step 7: merge-upstream (A)

- `POST /repos/{repo}/merge-upstream`: the home looks up `{repo}`'s
  `parent` (`GET /repos/{repo}` with the credential: `parent.id`), which
  must be a pinned id or public, else refused; no parent → passes
  (GitHub answers it).
- Tests, docs.

## Step 8: sub-issue URLs and unplaced mutations (C)

- `addSubIssue` with `input.subIssueUrl` is refused under the fence
  (`subIssueId` is placed); a fenced claim's mapped mutation whose
  `fence` inputs are all absent is refused (`graphql_scopes`, the
  `repos.push(None)` case), so a side-door input can't skip placement.
- Tests, docs.

## Step 9: searches outside the fence (relaxed decision 1)

- `/search/code`: with the credential when every `repo:` names a fence
  entry or a repository the visibility lookup reports `PUBLIC` (≥1
  `repo:`, the plain-conjunction rules of `search::scoped`, no
  `org:`/`user:`/`owner:`); else stripped, as now.
- `/search/issues`, `/search/repositories`, `/search/commits`: scoped
  ones as now; any other plain conjunction goes with the credential and
  ` is:public` appended to `q` (the request target rewritten, as a
  renamed repo's path is, `Injection::path`), unless `q` names a
  visibility (`is:private`, `is:internal`, `is:public` negated,
  `visibility:`, any case), which goes stripped. The list filter and
  scrub apply to the rewritten one as to any. Anything `search::scoped`
  refuses for its syntax (`OR`, parentheses, `\`, …) goes stripped.
- GraphQL `search` stays refused unless scoped.
- Tests, docs; `docs/status.md`'s anonymous-search line updated.

## Step 10: issue types free

- `schema.rs`: `IssueType` from `DENIED` to `FREE` (org-level type
  names). Done so; its `IssueType{Added,Changed,Removed}Event`s stay
  `DENIED` (corrected while building: an event's `intent` holds an agent's
  rationale about its issue, and it has no path to that issue).

## Step 11: forks into the user's own account

- `POST /repos/{repo}/forks` without `organization` in its body (absent
  or `null`) passes as a `git.push`-scoped write on `{repo}`; with one,
  refused as now. Its body is read before policy as a pull request's is.
- Tests, docs (`gh.md` *The claim*, `fence.md`).

## Step 12: close

ADR for the search rule (scoped searches credentialed, public-only
appended otherwise, anonymous for what can't be made public-only),
living docs checked against the code, `docs/status.md` (B, D, F, G, the
CI channel), this plan archived.
