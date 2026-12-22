# The Inbox tab

The dashboard's view of the shared Inbox store: the thread list, the
thread pane, replies, forms and thread actions. UI only; the store, its
ops and wire views live in `src/inbox/`. Read this before changing how the
dashboard shows or mutates threads.

Code: `src/tui/app/inbox.rs` (`InboxView`, `InboxFocus`, `View` display
bits, `set_inbox`, `request_inbox`, `sync_inbox_selection`, `set_tab`,
`on_key_inbox_pane`, `pane_header`, `pane_feed`, `chip`),
`src/tui/app/forms.rs` (`FormEdit`, `pinned_forms`, `form_lines`),
`src/tui/app/thread_actions.rs` (`Deferred`, `starts_target`,
`thread_target`, `run_thread_action`, `run_after_start`,
`start_answered`, `answer_guard`, `take_pending_guard`,
`guard_answered`), `src/tui/app/claims.rs` (`answer_claim_ask`,
`claim_drop_confirmed`, `take_pending_claim`, `claim_answered`),
`src/tui/markdown.rs` (`render`, `inline_spans`,
`wrap`; input passed through `inbox::sanitize`), `src/tui/textarea.rs` (`TextArea`),
`src/tui/mod.rs` (store load/apply/reload, `open_link`,
`spawn_guard_answer`),
`src/tui/daemon.rs` (`op_call`, `DaemonUpdate::InboxChanged`/`Shown`,
`Cmd::ClaimDecide`, `DaemonUpdate::ClaimDecided`),
`src/inbox/view.rs` (`View`), `src/inbox/clock.rs`.

## Data flow

Reads are always local: the event loop loads `inbox.json`
(`inbox::ops::load`) at start and whenever its stamp (mtime/size) moves or
the daemon says `inbox.changed`; any dashboard, CLI or the daemon's notify
sink may have written it. The stamp is taken before loading: a write in
between costs one more reload, while stamping after could hide it.
`App::set_inbox` installs it, keeping the cursor on its thread.

Writes are `Op`s. `request_inbox` applies an op to `App`'s copy at once
(except ops that enqueue an owner event, whose ids and times are minted
under the store lock) and queues it. The event loop sends queued ops
through the daemon worker as API calls (`op_call`: `inbox.thread.*`,
`inbox.notify.*`, `inbox.form.*`) while connected, else applies them to
the store itself (`inbox::ops::apply`, actor `tui`); the worker does the
same for ops it holds when the connection drops. Both paths run the same
ops code. A reload follows, through the daemon only once the worker says
the op landed: an earlier one would undo `App`'s optimistic copy.

`inbox.shown` pushes (a container message's status line from the
daemon's notify sink) become the status line. Desktop popups are the
daemon's, not the dashboard's.

## List and views

One row per thread, newest change first, filtered by `View` (`NeedsYou`,
`Active`, `Done`, `All`; membership from `src/inbox/view.rs`, shared with
the API), stepped with `←`/`→` and clamped at the ends (wrapping would
jump from All back to Needs you on a held arrow key). The tab title
carries the needs-you count. `D` clears notify threads; `d` dismisses a
notify thread or marks a dispatcher thread done; `u` reopens. The
list/pane divider drags, its drag flag apart from the config modal's so a
drag in flight on one can't carry over to the other.

## Read semantics

A thread is read when it becomes the selected one, and again when it
changes while selected. The selected thread stays listed until the cursor
leaves it (`InboxView::shown`) so reading it doesn't slide the next row
under the cursor. Leaving the Inbox from a view that shows notify records
marks every notify read (`Op::MarkNotifyRead`), since a notify record has
no state to resolve it.

## Thread pane

Always the selected thread: a pinned header (`pane_header`: owner, state,
child and its status), the thread's open forms pinned under it, then the
feed newest first (`pane_feed`). Focus zones (`InboxFocus`): `List`,
`Thread`, `Form`, `Input`; all but `List` shadow the dashboard keys like a
modal (quit, `:` and `?` stay reachable). `m` toggles raw text for the
session, not as a setting: it's for the odd message the renderer gets
wrong.

Message text renders as markdown (`markdown::render`: headings, lists,
quotes, code, tables; `inline_spans` for one-line titles and cards),
sanitized first. Wrapping is the module's own, so the pane knows its exact
row count for scrolling and each row's `RowMeta` lets a selection copy a
wrapped paragraph as one line ([selection.md](selection.md)). Times use
`inbox::clock` with the UTC offset taken once at start.

`inline_spans` keeps only code, emphasis and links as text, folds
newlines to spaces, and keeps block syntax at its start (`1. `, `- `,
`# `, `> `) as literal text; the caller wraps it (`markdown::wrap`, the
pane) or truncates it (a card). Widths are display widths
(`Span::width`), so a wide glyph counts as the two cells it takes. Code
has an explicit foreground on a gray tint, so it reads on dark and light
themes alike and still stands out on the selected card's tint. Tables
follow GFM's column count, drop link URLs (a cell is a few columns) and
are separated by whitespace only, so they read like the rest of the pane
at the fewest columns; too wide, the widest columns shrink first but none
below `MIN_COLUMN` (a cut cell stops being readable there), and failing
that the table shows its source lines.

## Replies and forms

`r`/`i` opens the reply box (`TextArea`: wraps by character, grows to 6
rows) when the thread takes replies; `enter` sends `Op::Reply`,
`alt`/`shift-enter` inserts a newline. A thread's open forms are pinned;
in the `Form` zone keys pick options or edit a text answer, each finished
change an `Op::SaveDraft` applied locally at once, and a second `enter`
after the summary submits (`Op::Submit`). Archived threads (owner removed)
refuse every user op. Only the focused question shows its `context`: the
box stays short, and the context is what the user reads while answering.
Leaving the zone any way keeps a text edit in progress, as `esc` does
(`close_form_edit`). In the feed, a submitted form points up at its
submission when that is in the feed (the answers show there, newer, where
the user reads the outcome), else shows its answers read-only; a
submission whose message the feed cap dropped shows them by question id.

## Thread actions

In the thread pane `1`-`9` run the thread's buttons (in the list they
stay tab keys); `o`/`t`/`l`/`p` are fixed keys in both zones. A
button's dispatcher half is an `Op::Act` (the owner's event); a host verb
reuses the dashboard's own plumbing aimed at the thread's target:
`PromptAction::Code`, a terminal tab, the logs modal, a forward or the
`port` prompt, `pending_open`, `PromptAction::Rm`. The target is the
thread's `child` (resolved through the owner's `thread_children` entry
from the snapshot) or else the owner; nothing a container writes can aim
a host action elsewhere. The `vscode`, `terminal` and `forward` actions
and the `o`/`t`/`p` keys (`thread_code`, `thread_terminal`,
`thread_port_prompt`, through `when_up`) on a stopped target start it
first and run when a snapshot shows it up
(`after_start`); a failed start request drops the waiting action, and a
newer such action replaces it (the latest click is what the user wants).
`logs` and the `l` key don't start their target (logs of a stopped
container say why it stopped), nor do `open` and `rm`.
A missing container or one with a phase isn't started: a rebuild isn't
the dashboard's to run unasked, and a live run owns its instance. A
child that doesn't resolve is refused, never swapped for the owner (the
action was meant for the child's work); the owner is found by
`instance_id`, so a renamed one still resolves. A host verb that can't
run sends no event either: the click didn't do what the button says. A
`vscode` action's caveats (a dropped `--goto`, the queued event) ride
`App::code_note`, appended to the launch's status line. Marking
a dispatcher thread done (`d`) or reopening it (`u`) also sets or clears
its child's done flag (`instances.done`), and so does a button with
`done: true` (`send_act` → `mark_thread_child`); a thread without a
`child`, or one whose child doesn't resolve, leaves every flag alone (a
dispatcher is never marked done for its thread). That write's outcome
shows only on failure (`PendingDone::report`), so the thread's own
status, which names the child, stays. This is the dashboard's
doing: `inbox.thread.act`/`done`/`reopen` over the API or the CLI change
the thread only. Links open through `xdg-open`/`open` only
when they are URLs.

A guard thread (the git guard asking about an item it set aside,
[model](../inbox/model.md#threads)) shows its title and message from
`devsandbox` as plain text, never markdown (they hold sandbox-written
paths and values, which markdown could show as something else), and,
until answered, two buttons fixed by its kind, never by anything a
container wrote: `1` "Keep it: I made this change" and `2` "Leave it set
aside" (`inbox::GuardAnswer`). No target keys, no reply box, and neither
`enter` nor `d` answers it: keeping a change takes a numbered button on
the open thread. A button queues the answer (`App::take_pending_guard`);
the event loop runs `git_guard::keep::keep` or `dismiss` on a thread of
its own (`spawn_guard_answer`: it waits on the guard's record lock, which
the daemon's watch holds for a pass), locally, no daemon call needed
since the guard's files are this host's, and `App::guard_answered` shows
the outcome as the status line: what was put back or left, or the
refusal, adding "…; G-… stays set aside" only while the item is still set
aside (not after "kept already"). A second press for an id whose answer
is still running is ignored (`App::guard_running`). The overflow thread
(more items than the Inbox lists at once) has no buttons. The
answer itself marks the thread done, so every dashboard, the CLI's
question and `guard keep` agree. A pending guard thread outlives its
owner (`rm` leaves it live) and is answered the same way: the answer is
the host user's, not the removed owner's.

An ask thread (a permission request, a web pairing request or a pending
claim version the host mirrors, [model](../inbox/model.md#threads)) shows
like a guard thread:
its title and message from `devsandbox` as plain text, never markdown,
no target keys, no reply box. Until its source closes it, its buttons
are the answers its `HostAsk` fixes (`HostAsk::answers`), never anything
a container or a browser wrote, at most one answer in flight per
request, and neither `enter` nor `d` answers it. A permission request's
number sends that answer through the registry's own decide
([Permission requests](tabs-and-actions.md#permission-requests)); a
pairing request's `1` opens the modal where the device's code is typed
and `2` denies it ([Pairing requests](tabs-and-actions.md#pairing-requests)).
A claim version's message is its review tree as `devsandbox access
approve` prints it off a terminal; its `1` approves it and `2`, once a
`Drop pending claim version <short> of <credential>?` confirm is
answered yes, drops it (it is deleted), both sent as `Cmd::ClaimDecide`
to the daemon's `access.claimDecide`, whose reply line (the CLI's
`approved claim version …`, a no-orgs note after `; note:`, or the
refusal; `claim: needs devsandbox serve` disconnected) is the status line
(`DaemonUpdate::ClaimDecided`) and frees the version for another answer.
A pairing or claim thread's owner is `inbox::HOST_OWNER`, no instance, so its
`from` is `devsandbox` and the target keys say there is no instance to
open. A closed one has no buttons: the source's next sync records how it
ended.

Limitations: [status.md](../../status.md#dashboard)
