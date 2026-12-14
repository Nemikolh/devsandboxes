# Fleet: machines as one pool of capacity

Status: planned (step 13 on, waiting on the orchestrator interface).
Steps 1-12 shipped: one kind of machine, one peer link per pair, member
identity and an authority-signed membership log, routed and end-to-end
encrypted streams, trust per member, `run --place`, a swappable control
plane and code moved from each checkout with fetch-back. They are
described in [fleet](../../architecture/daemon/fleet.md) and
[machines](../../architecture/daemon/machines.md), their rules in the
[daemon decisions](../../architecture/daemon/decisions.md). What follows
is design for what isn't built. [machines-next](machines-next.md) item 3 folds into step 15 here (item
2, remote Inbox threads, is dropped with the Inbox).

## Goal

Add machines to run more containers. A new sandbox goes on any machine
with room; a dispatcher on an always-on server creates, queries and moves
children wherever they run, while laptops lend CPU, memory and disk when
they're awake. Configs live on any machine and are added freely; every
machine sees every machine's sandboxes. Where an instance runs is a
detail the user sees but rarely chooses.

Setting: every machine is the user's own, on one Tailscale tailnet; most
repos have a git remote, not all. A laptop need not accept ssh from
anyone: links go from whichever machine ran `machine add`, and what other
machines may do on a member through devsandbox is that member's own
setting.

## Where today stops

| # | Pain | Code |
|---|---|---|
| P3 | Dispatcher children live on the dispatcher's host: child ops are `--in-process` subprocesses that never reach a machine; ownership, `max-instances` and `state.toml` are per host. | `commands::dispatch` `Subprocess` |
| P8 | The Inbox is a per-host store. | `inbox::store` |
| P9 | Images are built per machine, no shared cache. | `run::image::base_image_for` |
| P10 | `scope = "global"` services are per host: children on two machines see two postgres. | `commands::services` |

## Design decisions

### Re-placement

With every path to a member down, it is `unreachable`: placement skips
it, and re-placement (step 14) may move its children. The control
plane's repo cache (the [control-plane mirror](../../architecture/daemon/fleet.md#moving-code))
receives periodic checkpoints in step 14, so a repo's latest WIP
survives its laptop going to sleep, which is what makes re-placement
possible.

### Swapping the control plane

`machine control-plane <m>` moves the role only
([Control-plane swap](../../architecture/daemon/decisions.md#control-plane-swap)): `m` starts empty, rows
and the graph come back as members report, the repo cache refills as
code moves. Handing the control plane's state over (repo cache, saved
rows, dispatcher records, checkpoints) is step 17, once steps 13-14 make
that state matter; the pointer swap stays for a dead control plane. A
dead control plane can be replaced only while the authority is up, so
not in a fleet made without `--control-plane`, where they're one
machine (step 18).

**A fallback control plane** (step 18, later). An ordered list of members that take
the role when the control plane has been unreachable for a while (minutes to hours,
a setting), so a fleet whose control plane is a laptop keeps placing. Open: who
decides the control plane is gone (the fallback itself, or a majority of the
members that can see each other), and what happens when the old control plane
comes back (it rejoins as a member, or takes the role back) without two
control planes placing at once.

### Short term git, long term a sync layer

Git bundles are right for starting and moving work: content-addressed,
incremental, already on every host. They don't cover state outside git:
ignored build outputs, `node_modules`, named volumes, caches, a
database's data, or live two-way editing of a placed instance's files
from the laptop. Those need a real sync layer (content-defined chunks,
rsync-style deltas or a mutagen-like live session), which the
`Transfer` seam must allow without changing its callers: the git
implementation is v1.

## Rollout

Each step is usable on its own. Order with the other plans is in
[helper-rpc](helper-rpc.md#order-across-plans): step 13 waits for its
daemon-owned runs and for the orchestrator interface that replaces the
Inbox's events.

The Inbox is frozen (no new work) and goes once the dispatcher has
moved off it: the in-repo dispatcher and its thread/event ops are
replaced by an orchestrator, a client of the daemon API running in its
own sandbox. Step 13 as first written (children placed by a dispatcher
authorized on its host, events through each worker's Inbox, P8) would
either federate the Inbox or leave a worker's events where the control plane
can't see them; both invest in what is being removed.

13. **Dispatcher children on any machine** (M; re-scoped, to be
    rewritten as *orchestrator children on any machine* once the
    orchestrator interface is decided: what it subscribes to in place
    of `events`/`thread-ls`, the API capability that replaces
    `dispatcher =` authorization, what it places and forwards. Mostly
    built already: `run --place`, forwarded calls, verbs over the link.
    Ships with the Inbox's removal). As first written: instances carry
    `origin_host` and repo identity; `ls`/the dashboard show where they
    run. The dispatcher (on the control plane) keeps authorizing on its host
    ([Dispatcher control on the host](../../architecture/automations/decisions.md#dispatcher-control-on-the-host));
    `dispatch::Executor`'s subprocess becomes a placed, forwarded verb;
    the control plane's `state.toml` records child → machine; `exec`/`run-*` ops go
    through forwarded calls; `branches` reads the control plane's repo cache.
    `max-instances` stays per dispatcher, fleet-wide.
14. **Checkpoints and re-placement** (M–L). Placed instances checkpoint
    WIP to the control plane's mirror (on idle, every few minutes while dirty, at
    stop). A child whose member is unreachable past a grace period, or
    `machine rm`'d, is re-ensured on another machine from its last
    checkpoint: same name and `instance_id`, the old copy fenced (its
    member, when back, is told the instance moved: stop it, keep its WIP
    ref, no auto-delete). Process state is lost, committed and
    checkpointed work isn't. `devsandbox move <instance> [--to m]` is the
    manual form. Fencing a copy ends its sessions: live or detached
    sessions extend the grace period (or at least warn), and an attach to
    a moved instance says `moved to <machine>`, not `no session`.
15. **The rest of the fleet view** (M). Nameless commands across the
    fleet (machines-next §3). The Inbox behind the daemon on every
    member (machines-next §2) is dropped with the Inbox.
16. **Sync layer** (L, later). A second `Transfer` for state git doesn't
    carry: ignored outputs, volumes, caches, live editing. Then build-cache
    sharing (a registry on the control plane, `--cache-from`) and services that span
    machines (P10) can be revisited.
17. **Control-plane handoff** (M). `machine control-plane <m>` with the old control plane alive ships
    its state to `m` over `TRANSFER` (repo cache, saved rows, dispatcher
    and placement records, checkpoints) before the role moves; the
    pointer swap (step 11) stays for a dead control plane.
18. **Fallback control plane** (M, later). [A fallback control plane](#swapping-the-control-plane):
    settle who decides and the old control plane's return first.

## Decisions

What shipped is in the [daemon decisions](../../architecture/daemon/decisions.md); these wait on steps
13, 14 and 16.

- **Dispatcher on any member.** A dispatcher runs on any member and has
  no notion of where its config lives: it reads its home member's config
  from the mesh. While the home member is up, an edit there reaches it at
  once; while it is down, the last copy the mesh holds is the current
  config
  ([Dispatcher control on the host](../../architecture/automations/decisions.md#dispatcher-control-on-the-host)'s
  check runs against it). When the member running a dispatcher goes
  down, a per-dispatcher setting says what the control plane does: move
  it to another member, or notify that it is down.
- **Member-list pins.** Beyond `placement = "home"`
  ([Placement on request](../../architecture/daemon/decisions.md#placement-on-request)), a config may pin
  the members a sandbox may run on: explicit and self-documenting, even
  where inference would let it move.
- **Named host resources.** A config names what it needs (a mount of
  resource `gh-auth`, say), each member maps names to its own paths,
  and a sandbox is placeable on members that provide all of its names.
  Secrets never move: each host supplies its own (a worker's own scoped
  token, never the home member's). The worker policy's `binds` /
  `local-env` allowances become which resources another member's
  configs may use there. Until then any tie keeps a sandbox home, GPUs
  excepted ([GPU placement](../../architecture/daemon/decisions.md#gpu-placement)); this waits on the open
  question below.
- **Dispatcher state is mesh state.** A dispatcher's state (leader, log,
  its records) is mesh state, not a bind on the host it runs on, so it
  moves with the dispatcher (**Dispatcher on any member**). A dispatcher
  is its own sandbox config, not part of a development sandbox whose
  binds tie it to one host.
- **Shared volumes as mesh state.** `shared-volumes` that aren't secrets
  (skills, agent state) are mesh state, carried by step 16's sync layer;
  until then each host has its own.

## Open questions

- Withholding (parked): a control plane that hides a member's newer signed
  snapshot can't be told from "there is none" while that member is
  offline, and a dispatcher on another member runs the last copy
  meanwhile. Pushing heads
  directly to every linked member, or a snapshot lifetime, are the
  candidates if it matters later.
- Fencing in step 14: is "the member stops the stale copy when it
  reconnects" enough, or must a placed instance hold a lease it renews
  with the control plane and stop itself when the lease lapses (laptop offline but
  awake, e.g. off the tailnet)? Either way it ends that copy's sessions,
  which a user may still mean to reattach to (step 14).
- Checkpoint cadence and size: big untracked files in WIP commits; a size
  cap with a warning, or `.devsandboxignore`?
- Control-plane mirror retention: when are WIP refs and repo caches of removed
  instances pruned?
- Services: does a placed child's `global` service move with it, or must
  `global` services pin their dependents to one machine?
- Worker policy defaults: per-member allowances for now
  ([Worker policy](../../architecture/daemon/decisions.md#worker-policy));
  per-sandbox allowances if docker-in-docker features make that too
  coarse.
- Authenticating peers without ssh (later): a transport over the
  tailnet, say, where no ssh login vouches for the link
  ([Links over plain ssh](../../architecture/daemon/decisions.md#links-over-plain-ssh)).
- A dispatcher's down-host setting (**Dispatcher on any member**): in its sandbox config
  or the control plane's `member.toml`, and after how long a member counts as
  down? And the worker policy denies dispatcher sockets: a
  dispatcher moved onto another member runs under that member's trust
  for its home member, so does each member that may run it need the
  `dispatcher` allowance (or `full`) for that home member, set ahead?
- **Blocks Named host resources.** They need: an opt-in way to
  move a config to resource names (a config keeps its host paths until
  its user moves it), and a way for the user to see and set a member's
  resources, since `member.toml` is written by the daemon only
  ([Member file written by the daemon](../../architecture/daemon/decisions.md#member-file-written-by-the-daemon))
  and not something a user opens.
