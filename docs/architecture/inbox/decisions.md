# Inbox decisions

The rules that shape the Inbox — its shared store, its generic channel and
thread ownership — each with why and what was rejected.

## Shared locked store

One host-wide `inbox.json` beside `state.toml` holds every thread. Each
change is a read-modify-write under an exclusive lock on the sibling
`inbox.lock`, written to a temp file and renamed; readers take a shared,
best-effort lock. Delivery is at-least-once: the host writes a container's
`notify`/`thread` record to the store *before* replying `ok`, and the
helper deletes the outbox file only after the reply, retrying in order on
failure.

- Why: any number of dashboards and CLIs stay consistent without a daemon to
  read, and a host that dies between storing and acking loses no record.
- Rejected: per-dashboard in-memory copies saved on change (last writer
  wins, so an old dashboard resurrects records another dismissed); acking a
  record before storing it (lost on a crash in between); a database (a file
  under a lock is enough for one host, and unlocked reads are safe once the
  write is a rename).
- Code: `inbox::store::update_at`, `inbox::store::load_at`, `inbox::ops`,
  `devsbd::notify::REPLY_OK`

## Generic channel

devsandbox stores threads, shows them, runs built-in instance actions, and
queues everything else back to the owning instance as events; it knows
nothing of the domain. Structured input is data (forms in a message,
answers as submission events). Every client — TUI, `devsandbox inbox`, API —
sends the same `inbox::Op`s and ends in `Inbox::apply`, so they produce
identical events. The owner's state is the truth: a `thread put` that
changes nothing doesn't even rewrite the file, so owners re-assert every
thread each pass and a lost Inbox rebuilds.

- Why: new automations (PR babysitters, triage agents) need no devsandbox
  change, only threads and forms; and clients built on top never diverge in
  what reaches the owner.
- Rejected: teaching devsandbox about PRs or emails (every automation
  becomes a devsandbox change); per-client capabilities (clients would
  diverge); treating the store as authoritative over the owner (an owner
  couldn't rebuild a lost Inbox, and re-asserts would churn the file).
- Code: `inbox::Inbox::apply`, `inbox::wire` (`decide_*`),
  `inbox::Inbox::put` (`PutOutcome::Unchanged`)

## Thread ownership

A thread's identity is `(owner instance_id, key)`. Only the owner sees,
changes or receives events for its threads; host actions target only the
owner or its own `child`. Owning threads is opt-in: the sandbox declares
`inbox = true`, checked against the config as it is now on every message and
event op; a denial is one `error` record to the author. Because ids are
never reused, `devsandbox rm` archives the owner's threads rather than
deleting them, and a per-owner cap bounds how many one owner holds.

The host writes one more kind under an instance: a guard thread
(`Kind::Guard`), asking about an item the git guard set aside from that
instance's sandbox. It is owned by the instance, so the cap counts it and
`rm` archives it once answered (a pending one stays live, still needing
the user), but the owner never sees it: every owner path matches
owner threads only, a container can't create, change or remove one, its
two actions are fixed by the kind, and no user op on it reaches the owner.
`devsandbox inbox` and the API refuse it, naming `devsandbox guard keep` and
`guard dismiss`; the dashboard answers it on the host (`git_guard::keep`),
even once the owner is removed. An owner holds at most
`MAX_PENDING_GUARD` pending ones; past that one overflow thread counts the
items that wait, and each answer promotes the oldest. Its writes run
under the git guard's record lock, then the Inbox's, never the other
way. A dismiss refused because the item is kept
already still marks the thread done with that answer, so a thread left
pending by a race resolves on the next attempt. Until answered it is never pruned or
evicted.

The host writes questions a host registry owns as ask threads
(`Kind::Ask`): permission requests, owned by the requesting instance, so
the cap counts them and `rm` archives them, pending or not (the question
is moot without the sandbox, and nothing of the host waits on it); and
web pairing requests and credentials' pending claim versions, which no
instance asks, owned by the reserved
`inbox::HOST_OWNER` (`host:`, `owner_name` `devsandbox`). The registry
is the truth and the Inbox a mirror, recomputed from its pending list at
every change, one source never touching another's threads; the owner
never sees one, its answers come from its typed payload (`HostAsk`), and
no `inbox.*` op answers it: `devsandbox inbox` and the API refuse it
naming the source's own decide (`devsandbox access approve|deny <id>`,
`devsandbox web approve <code>` / `web deny <id>`, `devsandbox access
approve|revoke <credential> --version <v>`). Until its source
closes it, it is never pruned or evicted; the request sources' caps, over how
long a request stays listed, bound how many are open, and pending claim
versions are as many as the claim versions the home's features brought
(those placed sandboxes left capped by `MAX_WIRED_PENDING`). A request id
is threaded once; a claim version's key, which comes back when the
version is recorded pending again, gets a new thread once its last one
closed.

- Why: threads carry the user's answers, so a compromised sandbox must not
  read another's; threads outlive the owner's restarts, rebuilds and
  removal, and stay findable after. A guard thread's answer is the host
  user's about the host's checkout, and its actions run on the host, so it
  belongs to the host; it hangs off the instance only so the user sees
  which sandbox made the change and `rm` files it away. A pending one is
  exempt from pruning, eviction and archiving, so the cap is what bounds
  the store: a sandbox planting again and again would otherwise grow
  `inbox.json` without limit and bury other instances' questions; the
  overflow thread still tells the user how many wait, and recomputing it
  from the items on disk at every sync keeps it right with no count to
  drift. One lock order means an answer can't slip between a pass reading
  a manifest and writing its thread. An ask thread puts the host's
  questions in the one place the user already answers what needs them,
  and every client (dashboard, CLI, API) sees it; mirroring keeps one
  answer path, the registry's, so no thread and registry can disagree
  for long. A question no instance asks still needs an owner: a reserved
  one no instance id can hold (instance ids never contain `:`) keeps
  every owner path, `rm` and per-instance count off it with no special
  case, and gives it a cap of its own. A claim version dropped and then
  asked for again is a new question, so it opens a new thread rather than
  staying hidden behind the closed one.
- Rejected: shared or grantable thread access (a compromised sandbox reads
  what the user told another); `dispatcher` implying thread ownership (a
  dispatcher that only spawns children shouldn't; it declares both when it
  wants threads); deleting threads on `rm` (erases the user's history, and
  ids are never reused anyway); a dashboard modal for the git guard's
  questions (a second place to look, while the Inbox is where the user
  already answers what needs them); owner-visible guard threads (the
  sandbox would read what was set aside from it and how the user
  answered); a thread per item with no cap (one sandbox fills the store);
  dropping items past the cap from the Inbox silently (the user wouldn't
  know more wait); rendering a guard thread's text as markdown (a planted
  value would show as something else, and the user would keep it on a
  lie); for the host's questions, dashboard-only rows (the CLI and the
  API wouldn't see them) and a modal that opens by itself over whatever
  the user is doing; answering an ask thread through `Inbox::apply` (a
  second answer path the registry wouldn't hear); an empty owner or
  `Option` owner for host questions (every owner path would need a case
  for it); threading a claim version's key once, as a request id is (a
  version recorded pending again after a drop would stay hidden behind
  its closed thread).
- Code: `inbox::ops::thread_id`, `commands::dispatch::is_inbox_owner`,
  `inbox::HOST_OWNER`, `inbox::Inbox::archive_owner`, `inbox::Inbox::enforce_cap`,
  `inbox::guard`, `inbox::ask`, `inbox::wire::user_target`
