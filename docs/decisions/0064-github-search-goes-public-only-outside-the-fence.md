# 0064: GitHub search goes public-only outside the fence

Status: accepted (2026-11-26). Builds on
[0063](0063-github-reads-are-fenced-on-the-response.md).

## Context

0063 prunes a search's items to the repo fence, but a credentialed
search still counts what it pruned: `total_count`, GraphQL's
`issueCount`, and the `Link` header's last and next pages. The words are
the caller's own, so a search answers whether a word appears in a private
repo outside the fence (checked live: 31 hits for a common word, 0 for
nonsense). Zeroing counts can't hide `Link`, nor the difference between a
query with and without a private repo in it.

## Decision

- **A search scoped to the fence goes with the credential**: a plain
  conjunction (no `OR`, `AND`, `NOT`, parentheses or negated qualifier,
  nothing the broker might tokenize differently from GitHub) whose
  `repo:` qualifiers all name fence entries, with no `org:`, `user:`,
  `owner:` or `enterprise:` (`github::search`).
- **Any other plain issue, repository or commit search goes with the
  credential and `is:public` appended** (checked live: it filters counts,
  and of conflicting visibility qualifiers the last wins), unless it names
  a visibility itself.
- **A code search goes with the credential only when every `repo:` is a
  fence entry or public**, as the visibility lookup says (legacy code
  search has no `is:public`).
- **Anything else goes without the credential** (public results,
  GitHub's anonymous limit, no code search). A GraphQL `search` can't go
  anonymous: unscoped, it's refused.

## Consequences

- `gh search` keeps working with the credential's rate limit for public
  results and for the fence's repos; counts only ever count those.
- A search naming a private repo outside the fence still tells an empty
  answer from GitHub's 422 (existence, as 0063 accepts).
- Search syntax the broker can't read safely loses the credential rather
  than being guessed at.
