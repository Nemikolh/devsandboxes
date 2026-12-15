# Git guard asks instead of instructing

Users can't tell why they'd run `devsandbox trust-origin` or
`devsandbox guard keep`: both make them learn the threat model first, and
the only time they matter is a false positive the user caused (switched
`origin` to ssh, renamed the repo, added a hook, ran `git lfs install`).
This plan folds the origin pin into the git guard, stops tripping on
harmless URL changes, and asks the user on the spot (terminal prompt or
an Inbox item) instead of naming a command. Making clones the default
(`checkout = "clone"`) is out of scope.

## Step 1: origin trust comes from the git guard

The origin pin (`State.trusted_origins`, `commands::trust_origin`, the
`trust-origin` verb) is a weaker second copy of check 6, which already
checks every `remote.*.url` against the record and the fence's fork
networks. Remove the pin; trust what check 6 trusts.

- `commands::run::origin::fetch_trusted_origin` keeps reading the URL as a
  file (`read_origin`) and fetching it by value with `fetch_args`. It
  fetches when:
  - the checkout's guard is off (`git-guard = false` on every binder of
    that base, as the guard already decides it: the user opted out, so
    the config's URL is trusted); or
  - no guard record holds the checkout yet (no sandbox ever bound it, so
    the config is the user's); or
  - check 6 passes that value at `remote.origin.url` in the common dir's
    `config`: the record holds it at that key and file, or it is a GitHub
    URL whose repo is a home or in a home's fork network, **from cached
    answers only** (a command never waits on the network: `lookup.rs`
    header). Expose this as one `git_guard` fn that reuses check 6's code
    (`git_guard::checks::urls`, `record::Checkout::holds_key`); don't
    re-implement its rules.
  - Otherwise nothing is fetched (`Fetched::Untrusted`), with a one-line
    note in plain words: the origin URL changed since a sandbox first
    used this checkout and devsandbox can't confirm the change is yours,
    so it isn't fetched; the guard's next pass sets it aside and asks
    (step 3). No command named.
- Delete `State.trusted_origins` (no migration: pre-1.0),
  `src/commands/trust_origin.rs`, `Command::TrustOrigin` in
  `src/main.rs`, its arm in `src/serve/machines/cli.rs`, and
  `trust_key` if nothing else uses it.
- Tests: port `pins_on_first_fetch_then_refuses_a_rewritten_url` and
  `fetches_the_pinned_url_not_the_config_refspec`
  (`src/commands/run/origin.rs`) to the new rule: a rewritten URL outside
  the record and fork networks is refused and leaves `refs/remotes`
  untouched; a recorded URL fetches; no record fetches; guard off
  fetches. Each test must fail when the rule it guards is removed.
- Docs: `docs/architecture/instances/mounts-and-state.md` *Trusted
  origin* (rewrite: origin trust is check 6's), *URLs* (mention the
  fetch). `docs/architecture/instances/decisions.md` *Host git*: rewrite
  "origin fetched by value from a URL pinned on first use" and say why
  (one mechanism, so one way to accept a change), rejected: a separate
  first-use pin (a second vocabulary and command for the same check).
  `docs/architecture/daemon/machines.md` drops `trust-origin` from the
  refused list. `skills/devsandbox-cli/SKILL.md`: nothing to remove
  (it never listed the verb); check.

## Step 2: same-repo URLs are the same value

Check 6 compares a value with what the record holds "at that key and
file". A user switching `https://host/o/r.git` to `git@host:o/r` (or
back), or dropping `.git` or a trailing `/`, is the same repo and must
pass.

- One normalizer in `git_guard::checks::urls` (`remote_url`): for remote
  URLs over an encrypted transport only (`https://`, `ssh://`, scp-like
  `[user@]host:path`), reduce to (ssh user, `git` counting as https's
  none and no user as its own, host lowercased, path without leading or
  trailing `/` and one trailing `.git`); https userinfo and the scheme are dropped. It fails closed:
  `http://`, `git://`, an explicit port, a `%`, `?`, `#`, `\` or `[`
  anywhere, a path ending in `/.git`, local paths, `file://` and anything
  unparsable aren't normalized (exact match only, as now).
- Use it where check 6 matches a value against the record's value at the
  same key and file (`Collect::held_at`), except `remote.pushDefault`,
  which stays exact as host_git's class (c) compares it. A URL under a
  bound path never passes, as now.
- GitHub renames already pass through the fork-network lookup; leave it.
- Tests: table test of the normalizer (equal pairs and unequal ones: other
  host, other path, `file://` vs path, a local path vs scp-like); one
  check-6 test where a recorded https origin and a current ssh origin of
  the same repo find nothing, and step 1's fetch accepts it.
- Docs: `mounts-and-state.md` *URLs* (the comparison);
  `decisions.md` *Git guard*: why a scheme switch isn't a finding.

## Step 3: ask on a terminal, in plain words

- Each set-aside item gains an answer in its manifest
  (`git_guard::acts::Manifest`): none yet (pending), kept (what `guard
  keep` does now), or left set aside (dismissed: never asked again).
  `guard keep` sets kept; a new `git_guard::keep::dismiss` sets dismissed.
  `guard ls` shows the answer.
- After a command's guard pass (`git_guard::guard`, called from `run`
  `src/commands/run/mod.rs` (`guard`, `After`), `start`, `stop`, `rm`,
  `run/clone.rs`, `run/progress.rs` via `guard_instance`), when stdin and
  stderr are terminals and stdout isn't owed to `--json`: ask about every
  pending item of the checkouts this instance binds, those the daemon's
  watch set aside included, oldest first, with `ask::review`. The details
  are in the fold: path, what changed (findings), what was put back, the
  instance. The choices are "Keep it: I made this change" (runs
  `keep::keep`) and "Leave it set aside" (dismiss), plus a cancel that
  leaves it pending for the next prompt. A keep refusal (path changed since)
  is shown and the item stays pending. Never prompt off a TTY, under `--json`, or with
  `--in-process` (daemon subprocesses).
- The message (`git_guard::acts::tell`) is rewritten for someone who
  doesn't know the guard: what was changed, in which checkout, by which
  instance, what devsandbox did about it, and only then the fallback
  `devsandbox guard keep <id>` for off-TTY use. The daemon's desktop
  notice (`serve::guard::notice`) says the same in short form.
- Tests: the prompt decision (TTY, json, in-process) is a pure fn, tested;
  `dismiss` and the answer on the manifest round-trip; `guard ls` renders
  the answer; existing tell tests (`src/git_guard/tests.rs`,
  `hooks/tests.rs`, `serve/guard/tests.rs`) updated to the new wording.
- Docs: `mounts-and-state.md` *Git guard* (the answer, the prompt);
  `decisions.md` *Git guard*: rewrite "Why the record is the hatch" (the
  hatch is now the prompt and the Inbox, with `guard keep` as the
  fallback); `docs/architecture/cli-prompts.md` if it lists prompts.
  `skills/devsandbox-cli/SKILL.md` *guard* entries (the answer column).

## Step 4: an Inbox item for each pending item

A new thread kind, `inbox::Kind::Guard`: one thread per pending
set-aside item, owned by the instance that bound the checkout (so `rm`
archives it like the instance's other threads), keyed by the item's
`G-…` id.

- Host-written only. It is never created from a container record, never
  returned by `threads_for`/`events_for` (both filter on `Kind::Thread`
  today; a test must pin that), and never makes an owner event.
- The guard pass that sets an item aside (command or daemon watch) puts
  its thread, under the store lock, through `inbox::ops`. Its title and
  body use step 3's wording, and it counts as needing the user
  (`needs_you`). An answer from any place (CLI prompt, `guard keep`,
  dashboard) marks the thread done.
- Its two actions, "Keep it: I made this change" and "Leave it set
  aside", are fixed by the kind, not by any `Action` list a container can
  write. In the dashboard (`src/tui/app/thread_actions.rs`, thread pane
  `1`/`2`) they run `git_guard::keep::keep` / `dismiss` on the host,
  locally. That works because the dashboard keeps the Inbox store local, so
  no new daemon wire is needed. `devsandbox inbox` and the API don't run
  them: point at `devsandbox guard keep` like a host-only action. Show a
  keep refusal as the status line.
- Tests: the kind's isolation from owners; put on set-aside; done on
  answer; the TUI state machine (`app/`) runs the keep/dismiss and
  reports a refusal.
- Docs: `docs/architecture/inbox/model.md` *Threads* (a third kind);
  `docs/architecture/inbox/decisions.md` *Thread ownership*: rewrite to
  allow host-written guard threads, which owners can't see, and say why
  (the user answers on the host, where the actions run). Rejected: a
  dashboard modal (a second place to look, unlike the permission
  requests). `docs/architecture/dashboard/inbox-tab.md` *Thread actions*.
  `docs/architecture/instances/decisions.md` *Git guard*: delete the
  rejection of "keeping a set-aside item from the notice or a dashboard
  modal" and record the Inbox route instead.

## Close

`CHANGELOG.md` Unreleased: one user-facing entry (no more `trust-origin`;
changes are asked about at the terminal or in the Inbox). Update
`docs/status.md`, then delete this file and its status line.
