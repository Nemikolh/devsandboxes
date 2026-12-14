# Helper RPC: host → in-container daemon requests

Status: steps 4-7 planned (fleet step 4, their prerequisite, shipped).
Steps 1-3 and 8 shipped: the `RPC` channel, the host's `HelperClient`,
runs and sessions over RPC. They are described in
[protocol](../../architecture/helper/protocol.md#rpc),
[in-container](../../architecture/helper/in-container.md#runs-over-rpc),
[bridges](../../architecture/helper/bridges.md#host--container-requests)
and [dispatchers](../../architecture/automations/dispatchers.md#ops), their
rule in
[Host → daemon RPC](../../architecture/helper/decisions.md#host--daemon-rpc).
What follows is design for what isn't built.

## Problem

Runs are still owned by no one in the container:

- **No owner in the container.** A run is files under
  `/var/lib/devsandbox/runs/<id>/` plus a detached `devsbd run supervise`
  (`devsbd/src/runs.rs`); the daemon serves `run.*` but keeps no registry,
  nobody reports a run's end.
- **The dispatcher polls through the host.** Its own `devsbd run
  ls/logs/wait`, `logs --follow` and `wait` are loops of short `CONTROL`
  requests (`devsbd/src/ctl.rs` `wait_once`, `follow`). `serve` dying
  mid-`wait` breaks the dispatcher's call though the run continues.
- **No resume.** A container restart leaves runs `lost`; nothing restarts
  them.
- **No queue or gate.** Ops on a child are independent calls; limits or
  ordering ("one agent at a time") can only be bolted on in `dispatch.rs`.

Target: the daemon works like VS Code's extension host, a long-lived agent
owning its container's processes and state, which the host talks to with
messages. Helper binary size is best effort, not a hard limit.

## Goals

1. **Daemon-owned runs**: started, tracked, reported and restarted by the
   daemon. Host death changes who listens, never what runs.
2. **Interactive and untracked processes on the same wire shapes**
   (`run.attach`, `proc.spawn`): PTY, resize, signals, stdin.

## Design

### Envelope additions

`meta` (`rpc::Call`) carries `caller` today; to add: `deadline`, and an
`idempotency` key (a retried `run.start` doesn't run twice).

### Methods not built

| Method | Shape | Replaces |
|---|---|---|
| `run.start` additions | params: restart policy, `queue` key | — |
| `run.attach` | live run I/O (`stdin`/`stdout`/`resize`/`signal`) | — (interactive runs) |
| `proc.spawn` | untracked process, I/O + `exit`, optional PTY | lifecycle / `vscode-goto` exec (optional) |
| `fs.write` | path, mode, owner, atomic; body in `stdin` | boot file, workspace file (optional) |
| `worktrees.sync` | result: created/removed stand-ins | — (see below) |

Handlers are pure where possible (request → actions), like `dispatch.rs`
and `runs.rs`, so they unit-test without a container.

### Queueing and blocking

- **Host policy** in `HelperClient`: e.g. no `proc.spawn` for
  dispatcher-originated calls.
- **Daemon: a scheduler.** `run.start` with a `queue` key ("agents") is
  serialized/limited per key, the queue persisted in the runs dir. Queued
  runs are `queued` (new state); `run.rm` of one just drops it.
- The daemon is the final authority on what runs in its container; host
  policy is about who may ask.

### Daemon-owned runs

- **Ownership**: the daemon spawns supervisors and keeps a registry (runs
  dir stays the truth). On start, including a takeover by a newer build,
  it adopts runs whose supervisor is alive (the existing pid + cmdline
  check) and marks the rest `lost`. Supervisors stay separate processes,
  so replacing the daemon doesn't kill runs.
- **Reporting**: on state change, an `event` on an open host subscription,
  else a queued outbox record like `notify`. The host publishes it on the
  daemon API for the owning client (the orchestrator), which stops
  polling. Not an Inbox/events entry: the Inbox is frozen and goes with
  the in-repo dispatcher ([fleet](fleet.md#rollout)), so step 4 waits for
  the orchestrator interface that says what that subscription is.
- **Restart policy** on `run.start`: `restart = "no" | "on-failure" |
  "always"`, `max-restarts`, backoff. Applied on exit, and at boot to runs
  a restart left `lost` (`devsbd boot` already starts the daemon on every
  container start). Resume = relaunch the argv; attempts recorded
  (`attempt <n>` in `meta`, a log marker), the command sees
  `DEVSBD_RUN_ID` and `DEVSBD_RUN_ATTEMPT`; an optional `resume-argv` for
  attempts after the first (agent CLIs' `--resume`).
- **Host-independent**: `run.start` returns once the run is persisted and
  its supervisor spawned. `serve` dying drops only open `logs`/`wait`
  streams; clients reopen at the last offset and `devsbd run wait`
  reconnects instead of failing.

### Worktree stand-ins (`worktrees.sync`)

Worktrees devsandbox didn't make stay unlocked, so `git worktree prune` in
a container still deletes their records
([worktrees](../../architecture/instances/worktrees.md)). The daemon finds
repo `.git` dirs from `/proc/self/mountinfo` and keeps stub `.git` files at
the other worktrees' recorded paths. `serve` calls it on bridge attach and
when `run`/`rm` add or remove a worktree of a repo the container mounts. No
watcher, no host file.

### Container → host `RPC`

The container may open `RPC` streams to the host with the same envelope,
so `CONTROL` can migrate later.

## Steps

Each ships alone.

4. **Daemon-owned runs**: registry and adoption, run-state events (stream,
   else outbox), `queued` state with per-key scheduling.
5. **Restart policy**: `restart`/`max-restarts`/backoff, relaunch of
   `lost` runs at boot, `DEVSBD_RUN_ATTEMPT`, `resume-argv`; surfaced in
   `devsbd exec` flags and the control op.
6. **`worktrees.sync`** (moot if clones replace worktrees, weighed in
   [A clone per checkout](../../architecture/instances/decisions.md#a-clone-per-checkout)
   and not planned).
7. **Container → host `RPC`**, only if `CONTROL` migrates (the
   [broker](../../architecture/credentials/broker.md) uses the
   `HTTP_PROXY` channel instead).

## Order across plans

1. The orchestrator interface (to plan): run and instance events on the
   daemon API, the capability replacing `dispatcher =`. It replaces the
   Inbox's `events`/`thread-ls` for the dispatcher.
2. Steps 4-5 here (daemon-owned runs, restart policy), reporting to
   that interface, before fleet step 13 so children on workers don't
   poll across machines.
3. The dispatcher moved onto the interface, then the Inbox and the
   dispatcher's thread/event ops removed, with fleet step 13 rewritten
   for the orchestrator.
4. Fleet steps 14-18.

## Open questions

- **PTY for `proc.spawn` / `run.attach`**: the helper already opens ptys
  through `extern "C"` libc calls without a dependency
  (`devsbd/src/sessions.rs`); `run.attach` in TTY mode and `proc.spawn`
  with a PTY reuse that.
- **Event delivery with no host attached**: reuse the notify outbox
  (persisted, acked; open-routing's `open` kind rides it too) or a
  separate run-events queue?
- **Scheduler policy source**: per-call `queue` key only, or sandbox
  config (`[sandbox.*].runs.max-concurrent`) passed at `run`?
- **Lifecycle commands via `proc.spawn`?** Central log and queue, but makes
  `run` depend on `serve`. Probably not.
