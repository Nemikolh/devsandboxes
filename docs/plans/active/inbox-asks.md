# Host asks in the Inbox, and a Credentials tab

The dashboard answers the host's questions in a modal that opens by
itself over whatever the user is doing: permission requests
(`src/tui/app/access.rs`) and web pairing requests
(`src/tui/app/web_ui.rs`). Pending claim versions aren't surfaced at all
outside `devsandbox access approve <credential>`. The Inbox is where the
user already answers what needs them (git guard threads set the
precedent: host-written, fixed buttons, plain text). This plan moves all
three into the Inbox as host-written threads mirrored from the registry
that owns each, adds a desktop popup for new permission requests (a call
is held on them), and adds a Credentials tab showing what access exists,
with `d` to revoke a rule or a kept answer.

## Design (agreed)

- **One new kind, `Kind::Ask`**, with a host-written, typed payload
  `Thread.ask: Option<HostAsk>`:
  `Access { answers: Scope | Presence | Login }`, `Pairing`,
  `Claim { credential, version }`. The thread's `key` is the source's id:
  the `R-…` request id, the pairing id, `<credential>:<version>`.
  Buttons come from the kind and `HostAsk`, never from anything a
  container or a browser wrote. Title and message are from `devsandbox`,
  plain text, never markdown (instance names, routes, repos, device
  names are untrusted), as guard threads.
- **Owner**: an access ask is owned by the requesting instance's
  `instance_id` (`AccessRequest::instance_id`), so it shows which
  sandbox asks and `rm` archives it. Pairing and claim asks have no
  instance: a reserved owner `inbox::HOST_OWNER` (`"host:"`, beside
  `UNRESOLVED_OWNER`; instance ids never hold `:`), `owner_name`
  `devsandbox`. Every owner path keeps matching `Kind::Thread` only.
- **The registry is the truth, the Inbox a mirror.** One sync per source,
  `Inbox::ask_sync(source, live, end_of)` (in a new `src/inbox/ask.rs`,
  the sibling of `guard.rs`; `ops::ask_sync` locks the store), recomputes
  that source's live threads from the registry's pending list: a new id
  → a thread created `needs-you`, unread; an id gone from the list → the
  thread closed `done` with the outcome `end_of(id)` reports: the answer
  (an `Action` item, client `inbox::guard::CLIENT` `"host"`, plus a
  `done` marker) or `expired`/`gone` (a marker only). Idempotent: a sync
  that changes nothing writes nothing (`PutOutcome::Unchanged`'s rule),
  so it can run on every registry change.
- **Answers keep one path**, the source's own decide (`Registry::decide`,
  `Pairings::decide`, the claim approve/drop). `apply` treats any user op
  on an ask thread as a no-op; `wire::user_target` refuses it naming the
  CLI verb (`devsandbox access approve|deny <id>`, `devsandbox web
  approve <code>|deny <id>`, `devsandbox access approve <credential>`),
  as it does guard threads. The dashboard's buttons send the source's
  daemon method.
- **Caps and retention**: an ask thread awaiting its answer is exempt from
  `enforce_cap` and `prune` (as `awaits_answer` makes guard threads);
  the sources bound them (`MAX_OPEN_SCOPE_ASKS`/`MAX_OPEN_PRESENCE_ASKS`
  per instance plus logins, `pairing::MAX_PENDING`, `MAX_WIRED_PENDING`
  per credential). `rm` archives an instance's access asks like any of
  its threads (the question is moot once the sandbox is gone; unlike a
  guard item, nothing of the host waits on it). Done ones age out under
  `RETENTION`.
- **Daemon handoff**: a draining registry never syncs (two daemons share
  `asks.json` during a handoff; the successor's sync is the one that
  counts). Login requests are memory only, so after a restart their
  threads close `expired` at the first sync.

## Step 1: access requests become ask threads (store + daemon)

The Inbox store learns `Kind::Ask`, the daemon mirrors `asks::Registry`
into it and raises a desktop popup for a new request. The dashboard's
modal stays this step; the Inbox tab shows the threads read-only.

- `src/inbox/mod.rs`: `Kind::Ask` (`kind` serde `ask`), `Thread.ask`
  (skip when `None`), `HOST_OWNER`; `needs_you()` counts a live ask
  thread in `needs-you` (`mod.rs:170`). `awaits_answer`
  (`guard.rs:85`) covers ask threads; check `enforce_cap`, `prune`,
  `archive_owner` and every `match t.kind`.
- `src/inbox/ask.rs`: `HostAsk`, `AskPut` (key, owner, owner_name, title,
  message, `HostAsk`), `AskEnd` (`Answered(label)`, `Expired`, `Gone`),
  `Inbox::ask_sync`; `src/inbox/ops.rs`: `ops::ask_sync`. Unit tests in
  the module, modelled on `guard.rs`'s.
- `src/inbox/wire.rs`: `kind` `"ask"` (`wire.rs:373`), title
  (`wire.rs:391`), actions from `HostAsk` (`wire.rs:423`, as guard's),
  `user_target` refusal (`wire.rs:513`). Mirror in
  `npm/devsandboxes/index.d.ts` (`kind` union at `index.d.ts:587`, the
  `ask` payload), checked by `serve/dts.rs`.
- `src/commands/inbox.rs`: list and show ask threads (plain text).
- `src/broker/asks.rs`: an accessor for a decided request's answer
  (`Registry::decided`, kept `LATE_GRANT`) so `end_of` can tell answered
  from expired.
- `src/serve/daemon.rs`: `publish_access` (`daemon.rs:1557`) also runs
  the sync (skip while `asks.draining()`), off the hook's caller thread
  if the hook runs under the registry's lock (check `Registry::changed`
  call sites: it must never take the Inbox lock under the registry's).
  It publishes `inbox.changed` when the store moved. (Recon was wrong:
  the broker already raises a rate-limited desktop popup per new request,
  `broker::serve::Service::raise` and `exchange::login_popup`; step 2
  rewords it to point at the Inbox.) The hook is set
  before `asks.load()` (`daemon.rs:365`-`369`), so the first sync runs at
  load. Message text: reuse `access.rs` `modal_text`'s wording, moved to
  a shared place (`commands::access` already owns `login_credential`,
  `replacing`, `as_account`).
- TUI, minimum to render: `src/tui/app/inbox.rs` and `src/tui/ui.rs`
  render an ask thread like a guard thread (plain text, `from
  devsandbox`); `enter` on it says `answer it with :access` this step.
- Docs: `docs/architecture/inbox/model.md` (*Threads*: `Kind::Ask`;
  *Caps and retention*; *Archive*), `views-and-wire.md`,
  `docs/architecture/credentials/broker.md` (*Permission requests*: the
  Inbox mirror and the popup), `docs/reference/api.md` (inbox wire
  kind), the inbox CLI reference. `decisions.md`:
  `inbox/decisions.md` *Thread ownership* gains the host ask threads
  (why: one place to answer; rejected: dashboard-only rows, which the
  CLI and API wouldn't see; a modal); `credentials/decisions.md` *Asks
  outlive their daemon* notes the draining registry doesn't sync.

## Step 2: the dashboard answers permission requests in the Inbox

- Ask thread buttons on the open thread: `Access{Scope}` `1` once, `2`
  this instance, `3` always, `4` deny; `Presence` `1` once, `2` this
  instance (this target), `3` deny; `Login` `1` confirm (store the
  tokens), `2` deny. `src/tui/app/thread_actions.rs` (`answer_guard` at
  `:211` is the model) queues `pending_decide` (the existing
  `Cmd::AccessDecide`); at most one answer in flight per id; the answer's
  status line stays `commands::access::decided_line`'s. A done ask shows
  no buttons. Neither `enter` nor `d` answers.
- Delete the modal: `open_access`, `show_access`, `access_quiet`,
  `access_guard`, `Confirmed::Access`/`AccessKind`, the `open_access`
  calls in `app/mod.rs` (`:397`, `:550`). `ANSWER_GUARD` moves to
  `web_ui.rs` until step 3 removes its last user. `App::access` stays
  only if the tab-bar note needs it (it can count ask threads instead:
  prefer that, one source).
- The broker's popups (`broker::serve::Service::raise`,
  `exchange::login_popup`) say to answer it in devsandbox's Inbox or with
  `devsandbox access approve <id>`.
- Tab-bar note: `N permission request(s) (Inbox)`; `:access` selects the
  oldest pending access ask in the Inbox tab and opens it (`no pending
  permission requests` when none). `src/tui/spec.rs` help text.
- Rewrite `app/access.rs`'s tests for the thread flow; keep the
  behaviours that still apply (presence takes no always, login only
  confirm/deny, a request answered elsewhere closes).
- Docs: `docs/architecture/dashboard/tabs-and-actions.md` *Permission
  requests* rewritten, `inbox-tab.md` (*Thread actions*: ask threads),
  `command-line.md` (`:access`), the `?` modal text in `app/view.rs`.
  `dashboard/decisions.md`: no rule there names the modal; check.

## Step 3: pairing requests become ask threads

- `src/serve/daemon.rs` `publish_web_pairing` (`:1566`) syncs
  `Pairings::pending` into `Ask::Pairing` threads (owner `HOST_OWNER`;
  title `A device wants into devsandbox web: <name>`, message its
  address and when it opened, plain text). `end_of` from `Pairings`'
  ended records (`KEEP_ENDED`): approved, denied, expired. The existing
  `opened` popup (`daemon.rs` `pairing_popup`) says to approve it in the
  Inbox.
- TUI: `1` approve opens the existing `PairingModal` for that request
  (opened by the user now, so no guard), `2` deny
  (`PairingAnswer::Deny`). Delete the self-opening pairing modal
  (`open_pairing`, `pairing_quiet`, `pairing_guard`, `ANSWER_GUARD`);
  `:pair` selects the oldest pairing ask in the Inbox. The Web UI tab
  keeps listing requests (`enter` opens the modal, `d` denies).
- Docs: `docs/architecture/web/devices.md` *Approving surfaces*,
  `dashboard/tabs-and-actions.md` *Pairing requests* and the Web UI tab,
  `web/decisions.md` *Pairing requests are their own registry* (still
  holds; add that the Inbox mirrors it).

## Step 4: pending claim versions become ask threads

- Daemon API (`src/serve/api.rs`, beside `access.decide` at `:167`):
  `access.claimDecide {credential, version, answer: "approve"|"drop"}`.
  Approve is `commands::access::approve_pending` (no terminal; returns
  the no-orgs note), drop is what `access revoke <credential> --version
  <v>` does to a pending version. Wire types in `api.rs` and
  `index.d.ts`. Denied over a lent link like every `access.*`
  (`src/serve/fleet/lent.rs` `admit`; the test list at `lent.rs:1115`).
- Source: `credentials.toml`. `src/serve/host.rs`'s loop (beside
  `asks.prune()`, `host.rs:338`) checks the file's stamp each pass; on a
  change it syncs every credential's `pending` versions into
  `Ask::Claim` threads (owner `HOST_OWNER`) and publishes
  `access.changed`. `end_of`: approved when the version is in
  `approved`, else dropped.
- Message: the version's origin (`show_origin`), then the review tree
  `review_pending` builds (`access.rs`), rendered as plain text the way
  the CLI prints it to a non-terminal.
- TUI: `1` approve, `2` drop (confirm modal first: it deletes the pending
  version), sent as `Cmd::ClaimDecide`; status line as the CLI's.
- Docs: `docs/reference/credentials-cli.md` *access approve* (the Inbox
  also offers it), `docs/reference/api.md`,
  `docs/architecture/daemon/host-poll.md` (the stamp check),
  `docs/architecture/credentials/claims.md` link, `inbox-tab.md`.

## Step 5: the Credentials tab

- Daemon API: `access.ls {credential?}` returning what `access ls --json`
  prints (`commands::access::list_at`; the `Credential` struct and its
  parts become the wire type, mirrored in `index.d.ts`), and
  `access.revoke {request}` dropping the rule or kept answer a request
  left (what `access revoke R-…` does; refuses anything else: revoking a
  credential or secret stays the CLI's). Both denied over a lent link.
  `access.changed` also fires when `access.json` changes (step 4's stamp
  check covers both files).
- `Tab::Credentials` last (`7`), `src/tui/app/mod.rs:59`. A tree as the
  Instances tab: one row per credential (name, kind, source, token state,
  expiry yellow within the warn window, red expired, instance count),
  expanded into its secrets (shared, `@<profile>`), each secret's rules
  and kept answers as child rows. Detail pane: profiles and reach, claim
  versions (approved, pending), the instances using each. The worker
  fetches `access.ls` on connect, on `access.changed`, when the tab is
  shown and every 5 s while it is.
- `d` on a rule or kept answer row: `Revoke <what>?` confirm, then
  `access.revoke`; a rule with no request id (hand-written) says to edit
  `credentials.toml`. Elsewhere `d` does nothing.
- Docs: `dashboard/tabs-and-actions.md` (*Tabs*: Credentials),
  `overview.md` (worker fetches), `docs/reference/api.md`, the `?` modal.

## Close

Plan content into the living docs, `docs/status.md` *In progress* line
removed, this file deleted.
