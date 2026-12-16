# Helper RPC: host → in-container daemon requests

Status: steps 4-5 planned, waiting on the orchestrator interface, which
isn't planned yet ([order](#order-across-plans)). Steps 1-3 and 8
shipped: the `RPC` channel, the host's `HelperClient`, runs and sessions
over RPC. They are described in
[protocol](../../architecture/helper/protocol.md#rpc),
[in-container](../../architecture/helper/in-container.md#runs-over-rpc),
[bridges](../../architecture/helper/bridges.md#host--container-requests)
and [dispatchers](../../architecture/automations/dispatchers.md#ops), their
rule in
[Host → daemon RPC](../../architecture/helper/decisions.md#host--daemon-rpc).
Steps 6-7 (worktree stand-ins, container → host `RPC`) and interactive or
untracked processes moved to
[helper-rpc-methods](../explore/helper-rpc-methods.md), not agreed.
What follows is design for what isn't built.

## Problem

Runs are still owned by no one in the container:

- **No owner in the container.** A run is files under
  `/var/lib/devsandbox/runs/<id>/` plus a detached `devsbd run supervise`
  (`devsbd/src/runs.rs`); the daemon serves `run.*` but keeps no registry,
  nobody reports a run's end.
- **The dispatcher polls through the host.** The host reaches a child's
  helper with one held `run.wait`/`run.logs` stream, but the dispatcher's
  own `devsbd run wait` and `logs --follow` are loops of short `CONTROL`
  requests (`devsbd/src/ctl.rs` `wait_once`, `follow`). `serve` dying
  mid-`wait` ends the call with `EXIT_NO_HOST` (75) and the dispatcher
  must reissue it, though the run continues.
- **No resume.** A container restart leaves runs `lost`; nothing restarts
  them.
- **No queue or gate.** Ops on a child are independent calls; limits or
  ordering ("one agent at a time") can only be bolted on in `dispatch.rs`.

Target: the daemon works like VS Code's extension host, a long-lived agent
owning its container's processes and state, which the host talks to with
messages. Helper binary size is best effort, not a hard limit.

## Goal

**Daemon-owned runs**: started, tracked, reported and restarted by the
daemon. Host death changes who listens, never what runs.

## Design

Handlers are pure where possible (request → actions), like `dispatch.rs`
and `runs.rs`, so they unit-test without a container.

### Envelope additions

`meta` (`rpc::Call`) carries `caller` today; to add: `deadline`, and an
`idempotency` key (a retried `run.start` doesn't run twice).

### `run.start` additions

Params: a restart policy and a `queue` key.

### Queueing

The daemon is the final authority on what runs in its container: a
scheduler. `run.start` with a `queue` key ("agents") is
serialized/limited per key, the queue persisted in the runs dir. Queued
runs are `queued` (new state); `run.rm` of one just drops it.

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
  reconnects instead of exiting 75.

## Steps

Each ships alone.

4. **Daemon-owned runs**: registry and adoption, run-state events (stream,
   else outbox), `queued` state with per-key scheduling.
5. **Restart policy**: `restart`/`max-restarts`/backoff, relaunch of
   `lost` runs at boot, `DEVSBD_RUN_ATTEMPT`, `resume-argv`; surfaced in
   `devsbd exec` flags and the control op.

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

- **Event delivery with no host attached**: reuse the notify outbox
  (persisted, acked; open-routing's `open` kind rides it too) or a
  separate run-events queue?
- **Scheduler policy source**: per-call `queue` key only, or sandbox
  config (`[sandbox.*].runs.max-concurrent`) passed at `run`?
