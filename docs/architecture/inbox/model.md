# Inbox model and store

The Inbox's persisted half: the four kinds of thread, what each mutation
does, caps and retention, pending events, and the host-wide `inbox.json`
every client shares. Read before changing `src/inbox/mod.rs`, `store.rs` or
`ops.rs`, or adding a client that reads or writes the Inbox.

Code: `src/inbox/mod.rs` (`Inbox`, `Thread`, `Kind`, `HOST_OWNER`, `Note`, `Event`,
`EventKind`, `Op`, `push`, `put`, `send`, `withdraw`, `thread_rm`,
`apply`, `user_op`, `apply_sink`, `decide`, `archive_owner`, `prune`,
`enforce_cap`, `events_for`, `ack`, `threads_for`, `to_json`, `from_json`,
`import_v2`), `src/inbox/store.rs` (`path`, `load_at`, `update_at`,
`stamp_at`, `generation`, `wait_changed`), `src/inbox/ops.rs`,
`src/inbox/sanitize.rs`, `src/inbox/guard.rs` (`GuardAsk`, `GuardAnswer`,
`MAX_PENDING_GUARD`, `OVERFLOW`, `guard_sync`, `guard_put`, `guard_done`,
`guard_gone`, `Thread::awaits_answer`, `Thread::is_guard_item`),
`src/inbox/ask.rs` (`HostAsk`, `AccessAnswers`, `Source`, `AskPut`,
`AskEnd`, `ask_sync`, `refusal`, `short_version`, `Thread::asks_from`),
`src/git_guard/asks.rs`, `src/commands/rm.rs` (`archive_inbox`).

## Threads

Every `Thread` has a store `id` (persisted, from a counter that never goes
back, so ids survive reloads and are never reused), an `owner` (the sending
instance's `instance_id`, stable across stop/start/rebuild/rename; for a
host ask no instance makes, the reserved `HOST_OWNER`, `host:`, which no
instance id holds since none has a `:`) and an
`owner_name` (the instance name at the last write: display only). `id`s,
note ids, feed `seq`s and event `seq`s share one counter, so arrival order
is total across the store. Four kinds share the list:

- `Kind::Notify`: `devsbd notify` records (`Record`: `level`
  info/warn/error, optional `key`, `link`, `msg`, `at`). A keyed record
  joins the notify thread with the same `(owner, key)` as its new head
  (newest first, `MAX_NOTES` kept), moves it to the top and marks it
  unread; an unkeyed record is a thread of its own. Keys are per owner:
  two sandboxes can't collide.
- `Kind::Thread`: an owner thread from `devsbd thread put`, identified by
  `(owner, key)` (`ops::thread_id`). A header the owner re-asserts with each
  put (`title`, `link`, `state`, `status`, `child`, `actions`, `compose`),
  a `feed` (messages, the user's replies/actions/submissions, markers;
  [threads-and-feed.md](threads-and-feed.md)) and pending `events`. A
  notify record never joins an owner thread with the same key.
- `Kind::Guard`: the host asking about one item the git guard set aside
  ([git guard](../instances/mounts-and-state.md#git-guard)), keyed by the
  item's `G-…` id and owned by the instance whose pass set it aside (its
  `instance_id`, kept in the item's manifest as `owner`, so `rm` archives
  it with the rest once it is answered). Only the host writes it, always
  under the git guard's record lock, taken before the Inbox's: a pass
  that sets items aside (a command's or the daemon watch's) and every
  answer sync the owner's guard threads (`git_guard::asks::sync`,
  `ops::guard_sync`) from its pending items on disk, oldest first; an
  answer (`git_guard::keep::keep`/`dismiss`, whatever asked) first calls
  `ops::guard_done`. Created `needs-you` and unread, with a title (`A
  sandbox changed <path>`) and one message (the guard's tell, then *Did
  you make this change?*, from `devsandbox`), both shown as plain text,
  never markdown: they hold sandbox-written paths and values. An answer
  adds the user's `Action` item (`keep` or `dismiss`, client `host`) and
  a `done` marker, and sets `done`; a later, different answer (keeping a
  dismissed item) adds its item too. A keep or dismiss refused because
  the item no longer exists (deleted by hand) marks a pending thread done
  with a `gone` marker instead (`ops::guard_gone`), neither kept nor
  dismissed. Its two actions, `GuardAnswer::Keep` ("Keep it: I made this
  change") and `GuardAnswer::Dismiss` ("Leave it set aside"), come from
  the kind; `actions` stays empty. No desktop popup: the watch's notice
  already said it. Every owner path (`put`, `send`, `withdraw`,
  `thread_rm`, `threads_for`, `events_for`, `ops::thread_id`) matches
  `Kind::Thread` only, so an owner never sees, changes or hears of one,
  and a container thread keyed `G-…` is just another owner thread.
  An owner has at most `MAX_PENDING_GUARD` (10) pending item threads; the
  items past that wait on disk, counted by one overflow guard thread per
  owner (key `OVERFLOW`, `waiting`; `is_guard_item` is false): `needs-you`,
  no answers, titled `<n> more changes from <instance> wait for your
  answer`, saying the next command on a terminal asks about each and
  `devsandbox guard ls` lists them. Each sync recomputes from the pending
  items on disk: an open item thread whose item isn't among them (deleted
  by hand) is closed with a `gone` marker, the oldest waiting items get
  their own threads as slots free up, the count follows, and the overflow
  thread turns `done` at zero.
- `Kind::Ask`: the host asking a question a host registry owns
  (`inbox::ask`), with a typed payload, `Thread.ask` (`HostAsk`), that
  fixes its answers. Three sources (`ask::Source`): permission requests
  (`HostAsk::Access`, `answers` `scope`, `presence` or `login`), keyed by
  the request's `R-…` id and owned by the requesting instance's
  `instance_id` (`owner_name` its name), so the thread shows which
  sandbox asks and `rm` archives it; web pairing requests
  (`HostAsk::Pairing`, `web_devices::pairing::Pairings`), keyed by the
  request's `P-…` id; and credentials' pending claim versions
  (`HostAsk::Claim { credential, version }`, `credentials.toml`'s
  `pending` lists), keyed `<credential>:<version>` (the full hash),
  titled `` `<credential>` has a new claim version to approve (<kind>) ``
  with one message: the version's origin line, when a placed sandbox
  left it, and its review tree, as `devsandbox access approve` prints
  both off a terminal (`commands::access::pending_review_text`). Pairing
  and claim asks are owned by `HOST_OWNER` (`owner_name` `devsandbox`):
  no instance asks, so no `rm` archives one, the cap counts them apart
  from every instance's, and every owner path, which matches
  `Kind::Thread` only, never reaches one. The registry is the
  truth, the Inbox a mirror: `ops::ask_sync` (`Inbox::ask_sync`)
  recomputes one source's threads from its pending list (`AskPut`: key,
  owner, title, message blocks, `HostAsk`), never touching another
  source's. A new key opens a thread
  `needs-you` and unread, with a title and one message from `devsandbox`,
  both shown as plain text, never markdown (instance names, routes,
  repos and device names are untrusted). A key gone from the list closes its thread `done`
  with the outcome the source reports (`AskEnd`): `Answered(<answer>)`
  adds the answer as an `Action` item (client `host`, labelled from
  `HostAsk::answers`) and a `done` marker, `Expired` an `expired` marker;
  a claim version leaves as `approve` when it is now in the credential's
  `approved` list, else `drop` (dropped, or its credential gone). A
  request id is never reused, so its key is threaded once, open or
  closed; a claim version's key comes back when the version is recorded
  pending again (dropped, then asked for again), and gets a new thread
  once its last one closed (`Source::Claim` only skips a key with an open
  thread). A sync that changes nothing writes nothing, so it
  runs on every change of the registry. Its answers come from the
  payload (`HostAsk::answers`: `once`, `instance`, `always`, `deny` for a
  scope request; no `always` for a presence one; `once` and `deny` for a
  login; `approve` and `deny` for a pairing request, an `approve`
  recorded as "Approve"; `approve` and `drop` for a claim version, a
  `drop` recorded as "Drop"; a request denied from its desktop popup
  closes with `deny-once`, recorded as "Deny, this request only (from its
  popup)", an answer no client sends); `actions` stays empty. Only the source's own
  decide answers it (`Registry::decide`, `Pairings::decide`,
  `commands::access::claim_decide` or the CLI's `access approve|revoke`): `apply`
  treats every user op on it as a no-op, `RemoveThread` included. Every
  owner path matches `Kind::Thread` only, as for guard threads. The
  daemon's syncs: [broker](../credentials/broker.md#permission-requests),
  [web devices](../web/devices.md#in-the-daemon), and for claim versions
  `Shared::sync_claim_asks`, woken when `serve-watch` sees
  `credentials.toml`'s stamp move ([host poll](../daemon/host-poll.md));
  an unreadable file is logged and leaves the threads as they are.

`state` is `needs-you` | `active` (default) | `done`. `needs_you()` is a live
owner, guard or ask thread in `needs-you`, or an unread notify thread: what views and
badges count ([views-and-wire.md](views-and-wire.md)). `unread` is the
"news" flag; `changed_at()` is the later of the last put and the head
record.

## Owner writes (the sink)

The bridge's sink decodes each container record and calls `decide`
(pure): a notify record → `SinkAction::Push`; a thread record from an
instance whose sandbox lacks `inbox = true`, or whose body fails the
schema (or names another key/id than the one it was queued under), → a
`Push` of an `error` record keyed `thread:<key>` carrying the reason, so
the author sees it. `ops::sink` then runs `apply_sink` under the store
lock: `prune` first (so a store nobody else touches still ages out), then
`sanitize` every container string, then:

- `Put` → `Inbox::put`: creates the thread (unread) or replaces the header
  wholesale. A state or status change adds a `Marker` to the feed and
  marks unread; a cosmetic change (title, label, rename) doesn't. A put
  that changes nothing is `PutOutcome::Unchanged`: no field touched, so no
  write, since owners re-assert every thread every pass. A put
  un-archives.
- `Send` → `Inbox::send` (no such thread → an `error` record "put it
  first"); `Withdraw`; `Rm` (`thread_rm` drops the owner thread).

It returns `Shown`: the status line, and a desktop popup only for a notify
record, a put entering `needs-you`, or a new message (or a form) on a
`needs-you` thread. Transport: [bridges](../helper/bridges.md).

## User ops

`Op` names targets by store id, never row index. Bookkeeping ops:
`MarkRead`, `MarkNotifyRead` (owner threads are only read by opening
them), `RemoveThread`, `ClearNotify` (owner threads can't be dismissed:
they'd come back on the next put; `RemoveThread` leaves an ask thread,
which only its source closes). User ops (`Op::enqueues_event`): `Act`,
`Reply`, `MarkDone`, `Reopen`, `Submit` add feed items tagged with the
client (`tui`, `cli`, `api:<name>`) and enqueue one `Event`; `SaveDraft`
only updates a form's draft ([forms.md](forms.md)). `apply` is
deliberately forgiving: a notify, guard, ask or archived target, an unknown action, a
host-only action, an empty reply, a done on a done thread or a reopen on a
live one is a silent no-op. Clients that must report errors go through
`wire::decide_*` first ([views-and-wire.md](views-and-wire.md)).

`MarkDone`/`Reopen` set `state` to `done`/`active` (the owner's next put
may change it again). Neither touches the child instance's `done` flag in
`state.toml`; only the dashboard flips that alongside the op
([dispatchers](../automations/dispatchers.md)).

## Events

An `Event` is delivery state, not history: `id` (`e-<unix:010>-<4 hex>`,
unique in the store, minted under the lock), `seq`, `kind` (`action`,
`reply`, `done`, `reopen`, `submit`), payload (`action`, `text`, or
`message`/`form`/`answers`), `at`. It never says which client made it.
Owners read them (`events_for`, oldest first, at-least-once until acked)
and ack by id (`ack`: unknown or foreign ids are skipped). Owner side:
[threads-and-feed.md](threads-and-feed.md#events).

## Caps and retention

| bound | value | what goes |
|---|---|---|
| `THREADS_PER_OWNER` | 200 | per owner, so a noisy container never evicts another's (`enforce_cap`, never the thread just written): archived first, then `done` without events, then least recently changed without events. Threads with unacked events stay (the cap goes soft), unless archived; a guard or ask thread awaiting its answer (`awaits_answer`) always stays |
| `MAX_PENDING_GUARD` | 10 | pending guard item threads per owner (`guard_sync`); the rest wait on disk, counted by the owner's one overflow thread. What keeps the exemptions below from growing the store without bound |
| `MAX_OPEN_SCOPE_ASKS`, `MAX_OPEN_PRESENCE_ASKS` | 3, 1 | permission requests per instance still in their hold (`broker::asks`), plus one login request per secret; a request stays listed `LATE_GRANT` (5 min) past its hold, so the open ask threads, exempt as above, are bounded by those caps over the claim's `hold` plus `LATE_GRANT` |
| `pairing::MAX_PENDING` | 5 | pending web pairing requests (`web_devices::pairing`), each expiring `TTL` (5 min) after it opened: what bounds the open pairing ask threads, exempt as above. Closed ones are `HOST_OWNER`'s, under its own `THREADS_PER_OWNER` |
| `MAX_WIRED_PENDING` | 4 | pending claim versions per credential left by placed sandboxes (`home::record_pending_from` with an `Origin`). A local `run`'s pending versions aren't capped: one per distinct claim version the home's own features brought, kept until approved or dropped; their open claim ask threads, exempt as above, are as many as the claim versions the user's own features brought. Closed ones are `HOST_OWNER`'s, under its own `THREADS_PER_OWNER` |
| `MAX_NOTES` | 300 (`MAX_FEED`) | oldest notes of a notify thread |
| `MAX_FEED` | 300 | see [threads-and-feed.md](threads-and-feed.md#feed) |
| `MAX_EVENTS` | 100 | oldest events of a thread |
| `MAX_REPLY` | 2000 chars | the rest of a reply |
| `RETENTION` | 14 days | `prune`: archived threads, and `done` ones without events, unchanged that long. Live threads never age out, nor does a guard or ask thread awaiting its answer, archived or not |

## Archive

`devsandbox rm` calls `ops::archive`: every thread of the instance's
`instance_id` becomes `archived` (read-only, hidden outside the `all` view,
refused by user ops), then `prune` runs. Instance ids are never reused, so
archived threads are history until retention drops them
([why](decisions.md#thread-ownership)). A guard thread awaiting its answer
is skipped (`awaits_answer`): it stays in `needs-you` after `rm`, since the
question is the host user's and outlives the sandbox; answered later, it
is left to retention as a `done` thread. An ask thread is archived like
any other, awaiting or not: the question is moot once the sandbox is
gone, and nothing of the host waits on it; it stays until its source
closes it, then retention drops it. A pairing or claim ask thread, owned
by `HOST_OWNER`, is never archived: no instance's `rm` names it.

## Sanitize

`sanitize` drops C0 (except `\n`), DEL, C1 and bidi embedding/override/
isolate characters from container text (untrusted terminal output),
normalizes `\r\n`/`\r` to `\n` and expands tabs to 4-column stops. Applied in `apply_sink` before
storing, and again by the dashboard's renderer for older stored text.

## Store

`inbox.json` beside `state.toml` (`store::path`), one per host, shared by
every dashboard, the daemon and the CLI ([why](decisions.md#shared-locked-store)).

- Writes: `update_at` takes an exclusive lock on the sibling `inbox.lock`,
  reads, applies, and writes only if the serialized content changed
  (temp `.inbox.json.<pid>.tmp` + rename, pid-named so a stale temp is
  never reused), so a crash mid-write can't leave a truncated file and
  no-op updates don't move the mtime pollers watch.
  The lock keeps the name the v2 store used, so an older build writing
  `inbox.toml` and this one importing it can't interleave.
- Reads: `load_at` takes a shared lock, best-effort (the atomic rename
  already makes unlocked reads safe). A missing file is an empty Inbox.
- Change detection: `stamp_at` (mtime + length) for other processes;
  `generation`/`wait_changed`, an in-process counter bumped by every write
  this process makes, wake long-polls like `events --wait` at once. Other
  processes' writes don't bump it. The counter is process-wide rather than
  per path: there is one store outside tests, and a spurious wake costs a
  waiter one re-read.
- Version: `VERSION` 3, JSON (`SavedInbox`). Any other version is an
  error: a store written by a newer build isn't this one's to rewrite.
- Import: with no `inbox.json` but an `inbox.toml` (v1/v2) beside it,
  `import_v2` carries over **notify threads only** (owner threads are
  re-put by their owners). v1 names map to instance ids through state; an
  unresolved one keeps its thread archived under owner `name:<instance>`.
  The first write, even a no-op one, saves `inbox.json`, so the import
  happens once; `inbox.toml` is left in place.

## `ops`

Every read and mutation goes through `src/inbox/ops.rs` with an explicit
store path (tests and the daemon pass their own): `load`, `stamp`,
`apply`, `apply_if` (a check and its ops in one locked write), `sink`,
`archive`, `guard_sync`, `guard_done`, `guard_gone`, `ask_sync`, `events`, `ack`, `threads`,
`thread_id`. Times are minted inside
the lock, so stamps follow write order. One code path per verb
([why](decisions.md#generic-channel)).

Limitations: [status.md](../../status.md#inbox)
