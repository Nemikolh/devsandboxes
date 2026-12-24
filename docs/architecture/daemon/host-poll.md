# The host poll, snapshots and notifications

The daemon's one container poll and everything that reads it: bridges,
configured forwards, holders, `instances.changed`, and the watched roots'
`instances.snapshot` pushes. Read this before adding anything that asks
a runtime periodically: it should ride this poll, not start its own.

Code: `src/serve/host.rs` (`Host`, `poll`, `tick`, `POLL`, `QUIET_POLL`,
`Waker`, `Observers`, `expects_host`, `holds_host`, the `serve-autostart` and
`serve-updates` threads), `src/serve/runtimes.rs` (`Runtimes`, `Patience`,
`follow`, `list`, `absorb`, `sample`), `src/state.rs` (`Running`), `src/serve/guard/` (`GuardWorker`, `Watcher`,
`Os`, `Interest`, `Acts`, `DEBOUNCE`, `MAX_INOTIFY_WATCHES`,
`MAX_KQUEUE_WATCHES`, `MAX_WATCH_ACTS`, `JOIN_WAIT`; `inotify.rs`, `kqueue.rs`),
`src/serve/events.rs` (`EventWatcher`, `EVENTS_RETRY`),
`src/runtime/installed.rs` (`installed`, `installed_on`, `on_path`, `InstallCache`,
`INSTALL_TTL`),
`src/runtime/events.rs` (`parse`, `relevant`), `src/serve/snapshots.rs`
(`Snapshots`, `LISTING_INTERVAL`, `STATS_INTERVAL`, `stats_due`, `Join`,
`Remotes`, `merge`), `src/serve/daemon.rs` (`Watcher`, `Outbox`, `Pending`,
`subscribe`, `watch_root`, `unwatch_root`, `Shared::publish_*`,
`Shared::check_credentials`),
`src/serve/api.rs` (`Topic`, `watch_dir`), `src/devsbd/bridge.rs`
(`Bridges`, `BridgeBoard`, `BridgeBoard::settled`, `BridgeBoard::on_failed`,
`report_agent`).

## The poll

A `serve-poll` thread. Each pass lists the devsandbox containers of every
runtime in use, each runtime once ([below](#several-runtimes)), then from
the running ones (`Running`: `ContainerRef`s, a runtime and a name):

1. bumps `Host::changes` when the set moved (→ `instances.changed`);
2. counts the `live_instances` holders (`expects_host`: a credential
   claim or package cache hosts, which the broker serves, a bound
   checkout, which the git guard watches (`git_guard::binds_checkout`),
   else `holds_host`: `dispatcher` or `inbox = true`);
3. hands the list to the forward registry (configured `forwardPorts`
   follow it, [forwards.md](forwards.md));
4. hands it to the git guard watch ([below](#the-git-guard-watch));
5. hands it, with urgent containers, to the bridge worker
   (`Bridges::spawn_worker`, its own thread owning every bridge, given
   the credential broker `daemon::run` built once before `Host::start`,
   the one `CRED`'s `call` and `open` serve with too:
   [broker](../credentials/broker.md));
6. while any root is watched, collects snapshots (below).

The bridges get the list before any stats or snapshot work, so a
`bridges.ensure` never waits on them.

Every pass, a runtime or not, then prunes the permission requests past
their late window (`Registry::prune`).

The poll thread also runs an event stream per runtime in use
(`EventWatcher`, a `serve-events` thread following `Backend::events_argv`: `docker events` /
`podman events`, container events only). Each relevant event (a
`devsandbox-` container created, started, stopped, died, removed, renamed,
paused; never the bridges' own `exec_*` events) wakes the poll at once, as
does the stream coming up (events before the subscribe are lost) or going
down. The sleep between passes is `tick`:

- `LISTING_INTERVAL` (2 s) while anything is watched;
- else `QUIET_POLL` (60 s) while every event stream is live
  (`Runtimes::quiet`) and the bridges
  are settled (`BridgeBoard::settled`: none `Pending` or `Failed`);
- else `POLL` (5 s). A pending handshake and a dead bridge's retry
  (`retry_decision`, `RETRY` 10 s) are only acted on by a pass, so they
  keep this cadence. A bridge turning `Failed` during a quiet sleep (its
  handshake failed, its helper died) wakes the poll
  (`BridgeBoard::on_failed`), which then sleeps `POLL`. A bridge the
  worker hasn't spawned yet isn't on the board; it settles to `Ready` with
  no pass needed, or fails and wakes the poll. A bridge whose `exec`
  can't even start (`BridgeBoard::set` from `reconcile`) doesn't wake it:
  with no live entry there's no retry gap, so a wake would loop.

The pass reads whether the streams are live before taking the sleep's lock,
and the stream going down sets `refresh` under that lock, so a stream lost
after that read still cuts the sleep: a stale reading never holds it at
`QUIET_POLL`.

With a stream missing the poll is the plain `POLL` timer: Apple `container` has
no `events_argv`, and podman with `events_logger = "none"`, a runtime
that's down or a child that died all leave the stream not live; the
watcher respawns it every `EVENTS_RETRY` (10 s), logging the loss and the
recovery once each in `serve.log`. `QUIET_POLL` is the safety net for what
no event announces: a missed event, a host agent appearing without a
`bridges.ensure`. Config edits don't wait for it: `serve-watch` stamps
every known root's config files and wakes the poll on a change
([Notifications](#notifications)), and each pass re-reads them
(`holds_host`, the snapshots).

```
                       poll thread sleeping
                              │
     ┌────────────────────────┼─────────────────────────────┐
     │ container event        │ client call                 │ nothing
     │ (docker events)        │ (bridges.ensure, watch)     │
     ▼                        ▼                             ▼
 devsandbox run/start/   run/start/exec/TUI           timer expires:
 stop/rm, docker restart  report agent + wake          5 s  if no stream,
 at boot, crash (die)                                       or a bridge is
     │                        │                             Pending/Failed,
     └──────────► wake NOW ◄──┘                        2 s  if a TUI watches,
                     │                                 60 s otherwise
                     ▼                                      │
          list containers, reconcile bridges,  ◄────────────┘
          forwards, holders, instances.changed
```

A `Waker` cuts the sleep short too: `wake(container)` for
`bridges.ensure` (that container urgent), `refresh()` for a new watch or a
`state.toml` change while watched; a container event takes the `refresh`
path. Dropping `Host` stops the poll (which drops the watcher, its child
killed), joins the git guard watch and the other threads, then drops the
bridge worker.

With a runtime unreachable its last list stands (bridges and holder
count kept, not torn down on a blip); the outage and the recovery are one
`serve.log` line each, naming it. Watched roots still get a snapshot,
saying which runtime is down.

## Several runtimes

The runtimes in use are the default one and those the instances in
`state.toml` are recorded on (`snapshot::runtimes_in_use`); no other is
probed. Each pass re-reads them, so an instance's first record on a
runtime starts its listings and its event stream, and the last one leaving
stops both (`Runtimes::follow`). A state that can't be read keeps the last
set. With one runtime in use a pass asks what it is asked alone: one
listing, and stats when due.

Each call runs on its own thread, all of a pass at once, and the pass
waits only so long (`Patience`):

| | in all | after the first answer | one runtime installed |
|---|---|---|---|
| listing | 2 s | 500 ms | 10 s |
| stats | 4 s | 3 s | 10 s |

The pass goes on with what came. A call still in flight isn't repeated;
its answer wakes the poll, which takes it in without asking anybody else
again (`Runtimes::absorb`). So a runtime that is slow, hung or down never
delays another's rows, bridges or events by more than those waits:

- it keeps its last list; never listed, its containers are `unknown`, not
  `missing`
  ([decision](../decisions.md#a-silent-runtime-doesnt-make-its-instances-gone)),
  and its entry in the snapshot's `runtimes` has an `error` naming it;
- a dead event stream is respawned on its own timer, the others untouched;
- its instances' live bridges are kept, but none is spawned or healed
  there until it answers (`Running::answering`): an `exec` on a hung
  runtime would block the one thread that owns every bridge;
- a container `bridges.ensure` asked for waits for a listing of its own
  runtime started after the call, and tickets are counted per runtime
  (`BridgeBoard::handled`);
- the git guard counts every instance on a runtime never listed as
  running (`Running::may_have`);
- while the default one's listing is in flight, the capacity report isn't
  refreshed: its `info` call would hang too.

Everything keyed by a container is keyed by its `ContainerRef`: two
runtimes can each hold a container by one name.

## A host with no runtime

A host where no runtime in use is installed is a driver: it drives other
machines (`run <machine>/<sandbox>`, terminals, forwards) and runs
nothing itself. `runtime::installed::installed_on` tells for each: the
backend's binary (`Backend::bin`) resolves to an executable on `PATH`
(`installed::on_path`, no spawn), the answer cached for `INSTALL_TTL`
(60 s, `InstallCache`) so a runtime installed later is picked up without
a daemon restart. The poll asks it each pass (`Engines::installed`). While
none is, a pass asks nothing of a runtime:

- no listing, version or stats call; the bridges, forwards, holders and
  `instances.changed` stay as they are; urgent containers are dropped
  (their `bridges.ensure` waits out its timeout);
- no `EventWatcher`: it starts on the first pass that finds a runtime,
  and is dropped if the runtime goes;
- `tick` takes the quiet branch as if the stream were live (`QUIET_POLL`
  when nothing is watched), since nothing but the config changes;
- watched roots are joined against `RuntimeView::unasked` (a `Disk` view):
  the snapshot's `runtimes` are all `installed: false` and no `error` says
  anything about
  the runtime; a new watch's first push is that view too;
- the capacity report has no engine facts and lists no default runtime
  ([fleet.md](fleet.md#capacity)).

The absence, and a runtime appearing, are one `serve.log` line each.
On a host with one runtime installed and another in use that isn't, only
the second is left alone, and its entry's `error` says it isn't installed.
Outside the daemon, `RuntimeView::gather` (`instances.list`, `ps`)
answers the same driver view.

## Bridges

One bridge per running instance with a helper: it relays the host
ssh-agent, drains the container's outbox into `inbox.json` (the notify
sink), shows desktop popups, and serves in-container control ops
(dispatcher child ops, `events`, `thread ls`). Only the daemon bridges;
neither the dashboard nor CLI commands do (a forward has its own,
[forwards.md](forwards.md)). Bridge internals: [helper/bridges.md](../helper/bridges.md).

`bridges.ensure {instance, agent, wait?}` puts the caller's
`SSH_AUTH_SOCK` first among the agent candidates (`report_agent`, up to
`MAX_AGENTS` = 8 newest, then the daemon's inherited one), wakes the poll
with that container urgent, and answers at once, or with `wait` (capped at
`MAX_ENSURE_WAIT`, 15 s) once the bridge's handshake is decided
(`BridgeBoard`). `run`'s and `start`'s lifecycle chains wait up to 12 s.

A message the sink stores that earns a status line goes to `inbox`
subscribers as `inbox.shown` (latest line only).

## The git guard watch

A `serve-guard` thread (`GuardWorker`, spawned by `Host::start`) runs the
git guard ([mounts and state](../instances/mounts-and-state.md#git-guard))
moments after a sandbox writes a bound checkout's `.git`, not only at
`run`, `start`, `stop` and `rm`. The poll hands it the running list
(`Feed::send`: the latest list replaces an unread one, and a pipe wakes
the thread); the thread maps it to the running instances that bind a
checkout (`git_guard::binds_checkout`) and keeps one watch set each
(`Watcher`): armed when an instance appears, with a guard pass at once
(`git_guard::watch_pass`, the instance's `.git` dirs held open
(`git_guard::Held`) before it), dropped when it leaves. Each pass returns
what it read (`git_guard::Watch`), which becomes the set: a path two
instances watch is one watch, dropped with its last user. A pass that
armed a watch it didn't hold (the first, a dir rebuilt) is followed by
another, so a write between the pass and the arm isn't missed.

The set is what the pass read, each path with an `Interest`: a git dir
(the common dir, admin and submodule git dirs, `hooks/`, `worktrees/`, the
`modules/` walk) whole; a bound root or gitlink path only for the names the
checks read there (`.git`; for a bound folder recorded with no git, also
`HEAD`, `objects`, `refs` and `commondir`; and the name of any file the
pass read there, a gitfile or an included file), so an editor saving or a
log written in the work tree runs no pass. The OS layer is `Os`:

- inotify on Linux (`inotify_init1`, dirs only, `IN_DONT_FOLLOW`, an
  event's name joined to its dir): a git dir takes every change, a
  name-filtered dir only entry changes (`IN_CREATE`, `IN_DELETE`,
  `IN_MOVED_*`, `IN_ATTRIB`), plus `IN_CLOSE_WRITE` when a file the pass
  read is among its names; a shared dir's mask only grows
  (`IN_MASK_ADD`). At most `MAX_INOTIFY_WATCHES` (1024) per instance.
- kqueue on macOS (`EVFILT_VNODE`, each fd opened `O_EVTONLY | O_NOFOLLOW
  | O_NONBLOCK` and kept only for a dir or regular file): each dir and each
  file read, and each file's dir, so a file made later is seen. kqueue
  names no entry, so nothing is filtered by name there. Each watch is an
  fd: at start the daemon raises its soft `RLIMIT_NOFILE` toward the hard
  limit, at most 10240, and the cap is `MAX_KQUEUE_WATCHES` (256) per
  instance.

Events coalesce per instance: the first schedules a pass `DEBOUNCE`
(200 ms) later, and those before it ride along. A change to an index the
last pass read (`Watch::indexes`) makes that pass deep: check 8 runs, and
check 9's enclosing-repo part; a lost queue (`IN_Q_OVERFLOW`) does the
same for every instance. A watched dir moved or deleted is dropped and
watched again by path after its pass. Passes run on this thread, never the
poll's. The guard's own set-asides and put-backs are events too; the pass
they cause finds nothing and writes nothing under the watched paths (last
good copies, the record and the set-aside items are in the data dir), so
it ends there. A sandbox that plants again and again is acted on
`MAX_WATCH_ACTS` (20) times per `ACTS_WINDOW` (10 min), then left to the
commands for the rest of the window (`Acts`), told once in `serve.log` and
once as a desktop notice; the commands' passes have no cap, and the
instance stopping ends the pause. An instance whose set passes the OS
layer's cap, whose watches the system refuses (`ENOSPC`: inotify's
per-user limit; `EMFILE`, `ENFILE`: kqueue's fds), or whose pass panics
(caught, `catch_unwind`), is told once in `serve.log` and left to the
commands until it next starts running; the others go on.

Each pass's tells go to `serve.log`, a standing warning only when it first
appears (`fresh_tells`: what the instance's last pass didn't tell), and
each act it makes is a desktop notice
([mounts and state](../instances/mounts-and-state.md#git-guard), *Tells*),
a repeat at the same path dropped for a minute (`RateLimit`'s key), and
each item it sets aside an Inbox guard thread the dashboard answers, at
most `MAX_PENDING_GUARD` (10) pending per instance with one more counting
the rest ([mounts and state](../instances/mounts-and-state.md#git-guard), *The
Inbox*). The thread stops with the host: a drain's `Host::quiesce` tells it to stop
after the poll stops; then no pass starts, and a running one reads no
more indexes, skips its URL check and its second lookup pass, and acts on
what it found. Dropping `Host` waits up to `JOIN_WAIT` (3 s) for the
thread; past it, the pass is left running and `serve.log` says so, and the
process may end under it. A host where the OS layer can't start, or on a
unix with neither, has no watch: the commands guard.

## Snapshots

A client that shows a config root continuously sends `instances.watch
{dir, machines?}` (after `subscribe` to `instances`). While at least one
connection watches anything, each pass:

- builds this host's capacity report (`Snapshots::set_capacity`;
  the runtime's `info` at most once a minute,
  [fleet.md](fleet.md#capacity)), carried by every root's push;
- asks the runtimes that answered for stats (`<runtime> stats --no-stream`,
  the expensive call) when
  `stats_due`: at most every `STATS_INTERVAL` (7 s), at once for a root
  that never had them. A newly watched root is pushed first without stats
  (Disk → Listing → Full);
- joins every watched root against those listings (`Join`:
  `snapshot::collect_from` + `thread_children`), carrying each running
  container's last cpu/mem between stats passes so every push is complete;
- pushes the result as `instances.snapshot` to that root's watchers.

So N dashboards on M roots cost one listing per pass and one stats call
per 7 s, for each runtime in use. The cache (`Snapshots`) keeps the last push per watched root and
drops roots nobody watches. A new watch gets the cached snapshot at once,
or a disk-only one (no runtime call) and a `refresh` of the poll. With
`machines: true` every push is merged with the machines' rows
(`snapshots::merge`, [machines.md](machines.md)), but not their
`thread_children`: the Inbox is this host's only. `instances.list` stays
per request and uncached, for the CLI and scripts.

## Notifications

`subscribe {topics}` / `unsubscribe`: `inbox`, `instances`, `forwards`,
`opens` (`Topic`). A connection's first `subscribe` starts its `serve-notify-<n>`
thread. One daemon-wide `serve-watch` thread (`Watcher`) notices changes
(this process's store writes at once, other processes' within `WATCH`,
500 ms, by file stamp; `state.toml` by its stamp; the poll's `changes`) and
only *flags* them on each subscribed connection's `Outbox`; it does no
I/O, so a slow client can't stall the others. Flags coalesce in `Pending`:
one `inbox.changed {generation}` however many writes, latest `inbox.shown`,
one `instances.changed`, latest `instances.snapshot` per root,
`forwards.changed`, latest `forwards.status`, the last 8 `opens.done`
(`OPENS_KEPT`; each open is its own line). Every write to a connection
goes through its one writer lock; a client that doesn't drain its socket
for `WRITE_TIMEOUT` (5 s) is disconnected. Exiting, the daemon sends
`closing {reason}` ([role.md](role.md#drain)).

The same thread stamps the config files of every root `state.toml` records
plus every watched root (`config_stamps`: each `config::candidates` path,
present or not, so an edit, a new file and a rename between names all
count). A stamp that moves under an already-known root wakes the poll
(`Waker::refresh`); a root that's merely new gets its pass from the
`state.toml` write or the watch that added it.

Each round it also runs `Shared::check_credentials`: it stamps
`credentials.toml` and `access.json` (the kept answers), both next to
`state.toml` (`CredentialStamps`), and, when either stamp moved,
publishes `access.changed`; when `credentials.toml`'s moved, it also
wakes the `serve-asks` thread to mirror the pending claim versions into
the Inbox ([inbox model](../inbox/model.md#threads)). The first round
only wakes the mirror, so a daemon's first sync closes what changed
while none ran. Another process's `devsandbox access approve`, `revoke`
or `run` recording a version, or an instance's `rm` forgetting its kept
answers, is seen within `WATCH`; `access.claimDecide` and
`access.revoke` check the stamps right after their write, so the
dashboard's answer closes its thread, and its Credentials tab refetches,
at once.

Watches live with the connection: a hang-up drops them, and
`unsubscribe` from `instances` clears them.

Federated pushes (`machines: true`) merge a root's last local params
(`Shared::locals`) with the machines' rows. Why the locks nest as they do:
`publish_machines` holds `publishing` throughout, so a later call posts
later remotes (two at once could post in the other order and, under
latest-wins, leave the older remotes standing until the next change); it
clones `locals` before reading the remotes, so a root `watch_root` adds
meanwhile has its first push merged with remotes read after the change
that called it. `watch_root` inserts the root's params, its watch and the
first push's merge under `locals`, and `watched_roots` holds `locals` from
collection to prune, so a watch is seen whole or not at all and its params
are never pruned before it lands.

## Autostart

At start a `serve-autostart` thread runs the `autostart = true` pass once
for every config root recorded in `state.toml`; its notes go to
`serve.log`, and it's an `autostart` holder while it runs (an idle exit
killing it mid-`run` would leave a half-made instance), counted from
before its thread starts (`Host::start`) so the first idle check sees
it. The pass is once per boot per root and runtime (`State.autostart_boot`), so
`run`/`rebuild`/`start` calling it too is harmless. Detail: the
automations docs.

A `serve-updates` thread runs the scheduled feature updates beside it
(`updates_loop`, not on the poll): [updates.md](updates.md).

Limitations: [status.md](../../status.md#daemon)
