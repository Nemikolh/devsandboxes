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

- Why: threads carry the user's answers, so a compromised sandbox must not
  read another's; threads outlive the owner's restarts, rebuilds and
  removal, and stay findable after.
- Rejected: shared or grantable thread access (a compromised sandbox reads
  what the user told another); `dispatcher` implying thread ownership (a
  dispatcher that only spawns children shouldn't; it declares both when it
  wants threads); deleting threads on `rm` (erases the user's history, and
  ids are never reused anyway).
- Code: `inbox::ops::thread_id`, `commands::dispatch::is_inbox_owner`,
  `inbox::Inbox::archive_owner`, `inbox::Inbox::enforce_cap`
