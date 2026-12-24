# Daemon decisions

The rules that shape the host daemon, its machines and the fleet, each
with why and what was rejected.

## One daemon per user

One `devsandbox serve` per user, started lazily or by the service
manager, listening only on a unix socket (0700 dir, 0600 socket) whose
path carries no config root. Others reach it through the `api --stdio`
relay. Unix-only; elsewhere verbs run in-process.

- Why: file permissions are the access control, like `docker.sock`; no
  tokens, no ports; remote access is ssh to the relay.
- Rejected: a TCP listener: its own auth and an exposed port; a daemon
  per config root: the root in the socket path, which macOS caps near
  104 bytes; daemons reaching each other directly: remotes go through
  the local daemon.
- Code: `serve::endpoint`, `serve::client::connect`,
  `serve::relay::stdio`

## Newest binary wins

A client whose `hello` is newer (semver, then its own binary's build
stamp) makes the daemon drain and exit for it. Spawns re-resolve the
binary path; a process's stamp stays its own. Machine links say `0.0.0`.
The one exception is a forced hello, honored only from a local client of
the daemon's uid, sent after installing the [pinned fleet
build](#pinned-fleet-build). The user service restarts on failure only.

The two daemons overlap only on streams already open. The old one gives
up its start lock, socket, forward ports, links, host poll and
publisher before any open stream ends, so the successor starts at once
and takes every new one; what it keeps (a lame duck) is the bridges
carrying an open broker connection, endpoint stream or terminal session,
told `Caps(0)` so the helper opens nothing new on them, and its channels,
until they end or `LAME_DUCK_MAX` (10 min) passes. A state-writing
control op in flight (`ensure`, `stop`, `rm`, `done`) finishes before the
start lock goes, its reply flushed to the helper, within
`SETTLE_TIMEOUT` (4 s, its own budget after the drain); one that outlasts
it keeps the lock until the process, exiting at once, ends.

- Why: users upgrade while a daemon runs; the upgrade takes effect at
  the next command, no stale semantics, no manual restart. An upgrade
  mustn't cut a model's streamed answer, a long push or an agent's
  endpoint session, and the helper already keeps several bridges and
  routes each new stream by the host's caps, so the overlap stays inside
  open streams: forward ports, links, the poll and notify (`inbox.json`)
  keep one owner, and so does the control lock (`dispatch_control`'s, one
  per process), as no state-writing op runs once the successor can start.
- Rejected: restarting by hand: error-prone; semver only: a rebuilt dev
  binary never takes over; a local daemon handing off a remote one: the
  remote isn't the caller's to restart; `Restart=always`: a handoff
  exits 0 and would respawn the stale binary; cutting open streams at the
  drain (the old rule, no overlap at all): every upgrade broke what was
  in flight and the tools had to retry; the successor adopting the old
  bridges' streams: they are mux state in the old process, not fds; a
  lame duck without a bound: an old binary lingering for good; releasing
  the lock with a state-writing op still running: its CLI's retry reaches
  the successor, whose control lock is free, and two `ensure`s of one
  instance run at once; waiting it out with no bound: an `ensure` may
  build an image while every client's start waits on the lock.
- Code: `exe::own_build_stamp`, `exe::devsandbox`,
  `serve::proto::Version`, `serve::install`, `serve::daemon::lame_duck`,
  `serve::host::Host::quiesce`, `devsbd::bridge::Bridges::shed`,
  `devsbd::bridge::Bridges::settle_writes`

## Verbs as subprocesses

Each verb request spawns `devsandbox --in-process <verb> …`, its argv
built from typed params, in its own process group, with the caller's
whole env, null stdin and output spooled to files; a successor daemon
adopts live verbs. Prompts happen client-side first. `--in-process`
never lazy-starts a daemon nor fans out; with no daemon the CLI runs the
verb itself.

- Why: a panic or hang costs one request, a handoff never waits for a
  build, and `${localEnv:…}`, `SSH_AUTH_SOCK`, `GIT_*` are the caller's.
- Rejected: daemon threads: a crash kills the daemon and the env is the
  daemon's; an env allowlist: only the caller's whole env is right;
  output pipes: a daemon exiting mid-verb EPIPEs them; an env var for
  in-process: it leaks to host commands; raw argv requests and prompts
  in the daemon: the daemon owns the argv and a verb never reads stdin;
  a user-facing job concept: one connection per request is enough; lazy
  start from `--in-process`: it races a draining daemon's successor.
- Code: `serve::verbs::argv`, `serve::verbs::InFlight::adopt`,
  `serve::verbs_client`, `serve::client::set_in_process`

## Hang-up cancels

Closing a verb's connection SIGINTs its process group and the verb rolls
back; a second SIGINT kills. CLI Ctrl-C sends `instances.cancel` first
and streams the rollback. `detach: true` waives the cancel; the
dashboard always detaches. A drain or slow reader isn't a hang-up: a
local verb runs on and is adopted; a non-detached forwarded one is
cancelled.

- Why: crashed CLIs orphan no half-done verbs, and the dashboard's
  `stop` or `rm` outlives a quit.
- Rejected: running on after a hang-up: Ctrl-C stops meaning cancel;
  always cancelling: the dashboard can't quit mid-action; a drain as a
  hang-up: an upgrade would cancel every build.
- Code: `serve::verbs::serve`, `serve::verbs::detach_at`,
  `commands::run::cancel`

## Shared host poll

One loop lists the devsandbox containers of each runtime in use once per
pass and feeds
bridges, forwards, holders and watched roots' snapshots. Container
events wake it at once; it sleeps 2 s while a root is watched, 60 s
while events are live and bridges settled, else 5 s. Watchers get
coalesced pushes, stats at most every 7 s; a slow client is cut off.
`instances.list` stays per request.

- Why: runtime load is independent of the number of dashboards, and an
  idle daemon costs one blocked `events` child per runtime in use.
- Rejected: each dashboard polling: N listings and N `docker stats`,
  each up to a second; a fixed 5 s poll: mostly learns nothing changed;
  events with no timer: missed events and a new host agent announce
  nothing; waking on `exec` events: the bridges' own `exec`s loop it;
  buffering slow clients: unbounded memory.
- Code: `serve::host::tick`, `serve::events::EventWatcher`,
  `runtime::Backend::events_argv`, `serve::snapshots`

## CRED sync on its own thread

A placer's `state` pushes and a worker's `wire` re-sends run on one
`serve-cred-sync` thread, every 5 s and on the link graph moving; the
placer recomputes a placement's state only when its own inputs moved
(`credentials.toml`, its config files, its entry), sends it only when its
digest isn't the one the worker last took, and retries an unreachable
worker with a backoff of its own.

- Why: a `CRED` request waits up to 30 s per read or write for a peer,
  and a re-sent wiring up to 2 min for its answer, which the host poll's
  thread must never do; stamps and a digest keep an idle fleet at a few
  `stat`s per pass, and a per-placement backoff keeps one unreachable
  worker from costing the others anything.
- Rejected: the host poll: a slow peer would stall bridges; the daemon's
  `watch` thread: a slow peer would delay every notification it
  publishes; pushing on every pass: a request per placement every 5 s.
- Code: `serve::fleet::cred_sync`, `serve::fleet::cred_state::digest`

## Forwards through the helper

A forward binds a host listener and tunnels each connection over the
helper's frame channel to `127.0.0.1:<port>`, or to a service through an
instance referencing it (the helper injected into the service when none
does), re-resolving the route on every reconnect. The daemon owns
configured and Ports-tab forwards and saves their ports; the foreground
`devsandbox port` is the exception.

- Why: works on every runtime, on running containers, for dev servers
  bound to `127.0.0.1`, and heals across restarts and a successor
  daemon.
- Rejected: `-p`: can't be added to a running container, and recreating
  loses state; a socat sidecar: reaches only `0.0.0.0` binds; CLI-owned
  forwards: they die with the CLI.
- Code: `devsbd::forward::Forward`, `serve::forwards::Registry`,
  `serve::forward_store`

## Forward engine supervises one bridge

A `Forward` owns one bridge on a supervisor thread; a connection never
`exec`s. While the bridge is `Connecting`, an accepted connection waits
(bounded) for its handshake; in `Error` or the retry gap it is closed at once
with a note. Mechanism: [forwards](forwards.md#the-engine-forward).

- Why: re-exec'ing per connection would hammer a broken container. The retry
  gap is short so a transient outage (daemon restart) heals fast, and long
  after a version mismatch, which only a helper rewrite (instance restart)
  fixes. The handshake is awaited in `HANDSHAKE_SLICE` slices and sleeps wake
  on `stop`, so dropping a `Forward` never waits out `HANDSHAKE_WAIT` or a
  gap; an opener that bails on `stop` records no note.
- The listening-process probe runs on the supervisor thread at most every
  `PROBE_REFRESH`: a helper query is a bridge round trip and the `lsof`
  fallback an exec of ~100 ms, and 10 s still catches a dev server restarting
  under a new pid. `LOOKUP_TIMEOUT` is short because the liveness poll waits
  behind it; a timeout does not fall back to the probe, since a wedged
  helper's container wouldn't serve an `exec` much better.
- Accepted sockets are set blocking again: macOS (BSD) sockets inherit the
  listener's `O_NONBLOCK`, Linux ones don't, and the relay reads blocking.
  Every accept resets the idle clock, even for a connection the bridge then
  drops, so a short one between two registry polls still counts. The bridge
  sits in a `Mutex` because it is `Send` but not `Sync`.
- Rejected: a per-connection `exec`; a keepalive of the engine's own (the
  mux's and the supervisor's liveness poll suffice).
- Code: `forward::Forward`, `forward::supervise`, `forward::accept_loop`

## Agents behind instance endpoints

An agent runs in its instance and its clients reach it only through one
of the instance's endpoints, a stream the daemon authorizes per stream
from what it knows itself (a local client of its user, or a link peer
the instance is lent to), never by the agent or its own pairing. Over
the fleet the stream is a routed one; the instance's host sees it in
the clear. devsandbox never stops an instance for being idle, and an
open wakes a stopped one.

- Why: the agent loop, the part prompt injection steers, stays in the
  container, away from the user's model keys, `gh`, ssh-agent and other
  sessions' transcripts, and keeps running with the laptop closed on
  whichever member runs the instance. Only devsandbox knows each
  instance's profile and isn't the agent. The routed session already
  keeps relays and the control plane out; the host runs the container,
  so it can read the agent's memory and files anyway: whom you let run
  an agent is answered by `worker` trust and `[allow]`, not by
  encryption.
- Rejected: the agent loop on the host, the container for commands
  (zidane's devsandboxes extension): its file tools bounded by zidane's
  rules, not the container, it lives as long as the laptop, and its
  host-side file reads stop working once the instance is on another
  machine; an agent server on an always-on box (zidane's machines): a
  second fleet with its own pairing and placement beside devsandbox's
  member identity, trust, signed config and placement, one store holding
  every session behind no wall but its own checks, and no profiles; a
  port forward: TCP to loopback, anyone who can connect is in.
- Code: `endpoints::Endpoint`, `serve::endpoint_open::resolve`,
  `serve::fleet::endpoint::gate`, `serve::daemon::open_woken`

## Endpoint caller line

An endpoint stream starts with a line the instance's host daemon writes,
`{"caller":"user"}`, before any of the client's bytes, so the agent
behind it serves the caller devsandbox authorized, never one the client
claims. The host writes it whether the open is a local client's
`endpoint.open` or a fleet `ENDPOINT` stream; the origin of a fleet
stream never does. An endpoint whose server owns the first bytes (Codex's
app-server expects a WebSocket upgrade) declares `"caller": "none"` and
gets no line. A command endpoint gets no line either: the daemon sends
the caller in the helper's request, which spawns the command with it in
`DEVSANDBOX_CALLER`, out of the stdio protocol's way.

- Why: the daemon is the only party that knows who opened the stream;
  the agent authenticates no one.
- Cost: a `none` endpoint can't tell callers apart, so only the user may
  open one.
- Rejected: the line for every endpoint: it breaks servers whose
  protocol starts with a handshake; the caller in a header of each
  agent's protocol: devsandbox would speak every agent's protocol.
- Code: `endpoints::Caller::line`, `endpoints::Caller::word`,
  `endpoints::CallerLine`, `endpoints::Endpoint::writes_caller_line`,
  `serve::daemon::open_endpoint`, `serve::fleet::endpoint::serve`

## Endpoints over the fleet

An `ENDPOINT` stream from a link peer is gated like a `PTY`: it opens an
endpoint of an instance lent to that peer (`lent::lent_instances`, under
`worker` and `full` alike). Its request names the instance by exact name
or id, without a root. The instance's host writes the caller, never the
origin. The origin's end is the user's daemon (`endpoint.open
{machine}`), so a GUI reaches a remote agent with the call it uses for a
local one. A remote open wakes a stopped instance as a local one does,
the start being the host's own (its env, its wake: `daemon::open_woken`).

- Why: an endpoint gives no more than a `PTY` into the same instance
  does; names and ids are unique in the host's `state.toml` and
  `lent_instances` already confines by root, so a client holding only an
  instance's row can open it.
- Rejected: `full`-only: it refuses what a `PTY` allows; a `root` in the
  request: it adds nothing the lent set doesn't check; the origin writing
  the caller line: the destination judges who opened the stream; the CLI
  dialing the link socket itself, as `pty_client` does: only the CLI
  could use it.
- Code: `serve::fleet::endpoint::gate`, `serve::fleet::endpoint::serve`,
  `serve::endpoint_open::target`, `serve::daemon::open_remote`,
  `serve::daemon::open_woken`

## Links over plain ssh

A machine's link is the user's own `ssh` to `fleet-link --peer` through
the login shell: no ControlMaster of ours, no `-A`, `~/.ssh/config`
decides; ssh is only the link's transport and the add-time path.
`PROTOCOL` must match; semvers only warn. Links are held from the start;
quick calls share it, each verb gets its own `API` stream. One link per
machine pair, whichever end dialed: both ends bind `fleet-<other>.sock`
and open the channel each connection names, so every use of a machine
(verbs, a CLI command's API calls, terminals, forwards, the agent,
transfers) is a channel on it, within the machine's trust. Only the
daemon writes `machines.toml`.

- Why: no network service or credential store of ours: auth, jump hosts
  and multiplexing are the user's ssh config; one held link is one
  place for the far end's trust table to apply, and every client
  reaches every machine the same way.
- Rejected: our own ControlMaster: users set it in `~/.ssh/config`; a
  non-login ssh: too thin an env; equal semvers: only the protocol
  matters; verbs on the shared call path: a build would hold up the
  link; fanning out every `instances.list`: snapshots are pushed and
  merged; a fresh ssh per use (`devsandbox …` re-run there, terminals,
  forwards, the agent relay): each bypassed the machine's trust table;
  links held only while a client wants them: a fleet member must stay
  reachable; binding sockets on the dialer only: who dials says nothing
  about who uses the link.
- Code: `serve::machines::ssh`, `fleet::transport::Transport::ssh`,
  `serve::machines::link::handshake`

## Machine agent relay

No ssh to a machine passes `-A`. This host's agent reaches a member only
while `member.toml` grants it by member key (`[[agent]]`, none by
default): the member opens `AGENT` streams over its link or a routed
stream, and this host serves each only while the proven key is granted.
On the member, `agent-*.sock` files are found by liveness, not
registered ([machines](machines.md#agent)).

- Why: forwarding keys is an explicit, per-member, revocable choice; a
  withdrawal refuses the next stream, and a key grant follows rotations
  and ends at revocation.
- Rejected: `ssh -A`: root on the machine signs with your keys while any
  link is up, unrevocable mid-session; an `agent` flag per
  `machines.toml` entry: names hosts, not keys, and misses inbound and
  routed members; inheriting a relay's grant: consent is per
  destination; registering the socket: needs an instance to report
  through.
- Code: `fleet::agent::serve`, `fleet::agent::answer`,
  `fleet::grants::granted`, `fleet::agent_routes`

## Pinned fleet build

The authority pins its own build as `Op::Build` in the membership log (a
dev pin by sha256 and platform, a published one by its signed
`SHA256SUMS`) at daemon start and at its control-plane link-up. Every
other member follows it, older or newer: a dev build received hop by hop
from a linked peer (`dev-builds` or trust `full`), a release
[verified](#signed-release-checksums), each checked against the pin
before it runs, then a forced hello. A host that can't follow stays
linked as `behind`, so the update path stays compatible across versions.

- Why: the authority already makes members run [signed
  configs](#signed-configs), so its code adds no trust; upgrading it
  first never locks it out or reverts it.
- Rejected: following the control plane's `Hello`: upgrading the laptop
  first cut it off or reverted it, and a control plane could push any
  binary; newest wins fleet-wide: newer semantics than the rest; a
  standalone signed statement: replay checks in memory, per key; pushing
  over routes: waiting members deadlock it; refusing behind hosts: they
  leave the fleet; delegated pinning: arbitrary code again.
- Code: `fleet::update::decide`, `machines::changes::sign_build`,
  `fleet::update::install_received`, `fleet::update::pushes`

## One fleet

Every machine is a member of one user's fleet; the control plane is a
role (member list, link graph, placement), movable with `machine
control-plane`. `machine add` joins either end to the other's fleet or
makes one of two, and refuses two control planes and a name already in
the fleet; each link's hello names its end's control plane, and a link
whose ends name different ones is refused. `--control-plane` makes the
target the control plane of a new fleet. A link is an ssh pair
held by the adder, carrying streams both ways. Trust is the member's own
setting: `worker` (default) runs its own configs as they say and placed
work under the [worker policy](#worker-policy); `full` is the whole API.

- Why: one way to add, configs on any machine seen by all, a swappable
  control plane; a laptop joins without accepting ssh, and with
  `--control-plane` a laptop holding the configs makes an always-on
  server the control plane with no ssh into the laptop.
- Rejected: ssh machines plus workers joining a hub: two ways to add,
  workers' configs invisible; trust carried by a link: a peer could
  claim more than the member gave; ssh as the trust boundary: a linked
  machine already has a shell, which the tool says; fleets shared
  between users: out of scope.
- Code: `machines::join::plan`, `fleet::update::same_fleet`,
  `fleet::member::Trust`, `fleet::lent`, `worker_policy::Policy::detect`

## Member file written by the daemon

`member.toml` (`control_plane`, `name`, `trust`, `[caps]`, `[allow]`,
`dev-builds`, `roots`, agent grants) has one writer, the daemon, through
`member.get` / `member.set`; `machine` is its client. No link's trust
table carries `member.*`, so trust, allowances and grants change only on
the member (`machine add` sets the target's allowances over its own
ssh, a local client there). `control_plane` is written only from an accepted
membership log. A machine's registry name is its member name, unless
`--name` renames it at the add that joins it.

- Why: one writer, as `machines.toml` has, so the daemon keeps what it
  reads in memory; what a member lends is its own consent; the name
  `machine add` checks against the fleet is the one the fleet knows.
- Rejected: `member.*` over a link: a peer could raise the trust it
  gets; a `control_plane` any caller sets: the role is the authority's
  to sign; a registry name apart from the member name: the add's fleet
  check would test a name the fleet doesn't use.
- Code: `fleet::member::call`, `fleet::lent::admit`,
  `fleet::membership_api::adopt`

## Worker policy

A config under a fleet root (`fleet/<peer>/`, placed work) runs under the
worker policy unless the member is `full`: denied by default, each item
(privileged, runtime sockets, host network, `global` services,
`dispatcher`, `inbox`, `initializeCommand`, `${localEnv:…}`, binds
outside the fleet root, ports published beyond loopback, GPUs) allowed
per member in `member.toml`'s `[allow]`. A config is under it by its
path, whatever process runs it, and the final runtime argv is the
authority: a flag not on its allow list is refused. `shared-volumes/`
binds pass, resolving to the worker's own dirs under the fleet root;
`worktree-link` is skipped there with a warning.

- Why: another member's config runs on this host as that member wrote
  it; features, identity and caches join the argv after the config, so
  only the argv sees everything, and a path leaves no flag to forget.
- Rejected: checking the config only: what the pipeline adds escapes
  it; denying `shared-volumes` (the first rule): the placed instance
  gets the worker's own dirs, under the fleet root; running
  `worktree-link` on a worker: it moves and links files through those
  dirs, and a placed repo has no ignored files to share.
- Code: `worker_policy::Policy::for_dir`,
  `worker_policy::Policy::check_run`, `worker_policy::Policy::check_build`,
  `worker_policy::Policy::check_config`, `worker_policy::Allow`

## Fleet authority

Every member holds an ed25519 `member.key`, never reachable from a
container nor loaded into an agent. The member that made the fleet is
its authority: its key alone signs the hash-chained membership log every
member verifies. Changes typed elsewhere are proposed and wait for
`machine approve` there; a non-authority add signs a capped
introduction, and a capped member introduces no one. Every peer link
proves both keys against the log, no fallback. The key sits behind a
`KeyStore` seam, a 0600 file.

- Why: ssh vouches for one hop, so membership needs keys every member
  agrees on, before anything is routed through other members; the
  control plane can withhold the log but not rewrite it.
- Rejected: the control plane as authority: the most exposed machine
  could hand the fleet to anyone; announced names: any relay could claim
  another member; free adds: introductions are capped; signing on a
  remote request: only the user there approves; migrating keyless
  fleets: pre-1.0, made again.
- Code: `fleet::identity::FileKeyStore`, `fleet::membership::apply`,
  `fleet::membership::check_introduction`, `fleet::proof::prove`,
  `lent::admit_fleet`, `fleet::identity::KeyStore`

## Routed streams

A member reaches one it has no link to over `ROUTE`: spliced hop by hop
along a path the origin names in a bounded header, each hop checking it;
the requester tries paths in turn over the whole link graph: each
member's own signed link report, flooded by every member and verified by
its signer's key whoever carried it. The ends run SIGMA over the opening
(ephemeral x25519 keys signed with member keys, per-direction
ChaCha20-Poly1305 keys, authenticated end records), and the destination
serves the origin as a direct peer. Relaying isn't access; direct links
carry no session.

- Why: the destination judges the stream's opener, never a relay, and a
  relay can't read, change, inject, replay or reflect it.
- Rejected: relaying through the control plane only: the role and the
  routing centre needn't be one machine; the control plane alone
  publishing the graph: a member with no link to it goes stale;
  per-hop proofs only: the relay's trust gets served; proving
  only the opening: a relay drives the origin's calls; widening
  `Frame::Open`: a channel of its own; relays picking paths: source
  routing lets each hop check; a Noise crate or static DH key: member
  keys sign the ephemerals, no extra round trip; one key both ways:
  reflection; bare EOF: truncation; sessions on direct links: ssh
  secures them.
- Code: `fleet::route::Header::check`, `fleet::route::origin_side`,
  `fleet::route::dest_side`, `fleet::session::Keys::derive`,
  `fleet::routes::first_open`, `fleet::graph::Graph::apply`

## Control-plane swap

`machine control-plane <m>` is a `control_plane` entry in the membership
log, signed by the authority only: typed there it's signed at once, typed
elsewhere it's proposed and approved there. Its target is a member of the
log, not an introduced one, and needn't be reachable; naming the current
control plane is `invalid`. A host follows (`control_plane` rewritten,
every link cycled so both ends redial saying it) only once the change
has left it; one the push missed learns it at its next link's proof. The
swap moves the role only: links stay, and the new control plane's
federated view is the machines it links to.

- Why: the control plane is availability, not authority, so it can't
  hand its role over by itself; a dead control plane can be replaced
  while the authority is up; cycling first would cut the links carrying
  the change.
- Rejected: the control plane moving its own role: the most exposed
  machine could hand the fleet to anyone; requiring a reachable target:
  a dead control plane could never be replaced; following before the
  push: the change stops at the first host.
- Code: `machines::changes::control_plane`,
  `machines::changes::plan_control_plane`, `fleet::proposals::check`,
  `fleet::proof::control_plane_moved`, `daemon::Shared::set_control_plane`

## Signed release checksums

Releases carry a `SHA256SUMS` signed with an ed25519 key whose public
half, `release-signing.pub`, is compiled in. The signature is pure
ed25519 over `SHA256SUMS`'s bytes. A member verifies the signature, then
the archive's sha256 by its exact asset line, before unpacking; unsigned
releases have no path. The release workflow (`Sign the checksums`)
verifies the signature against the committed `release-signing.pub`
itself, not a key derived from the secret, before publishing.

- Why: proof that the project's release process built the archive must
  come from something the member already holds; checking the committed
  key checks what members will.
- Rejected: TLS plus the version check: TLS says GitHub, the hello what
  the binary claims; an unsigned checksum file: replaceable with the
  asset; a key fetched at runtime: same trust root; an unsigned
  fallback: a downgrade path.
- Code: `fleet::update::RELEASE_KEY`, `fleet::update::verify_sums`,
  `fleet::update::fetch_verified`

## Signed configs

For a root the authority signs (`Op::Config` in the membership log),
every member builds only the latest signed version, from its copy under
`mesh/tree/` while it hashes to the log's head, authority online or not.
The authority signs on its own local verbs and a local `machine add`
(`~/.devsandboxes`, `member.toml`'s `roots`), never on a remote request;
the first sign binds a name to a path for good. No worker policy covers
the copy: the signature is the consent; `key_guard` still runs.

- Why: a server runs a desktop's sandboxes while the desktop is off, and
  a new member has the configs once added.
- Rejected: each host's own config only: no writer offline; hashing
  config text: formatting would change it; signing remote requests,
  `full` ones too: the key is worth root on every member; signing every
  `state.toml` dir on add: bindings are permanent; a worker policy over
  copies: it refuses what the authority meant to run.
- Code: `machines::changes::sign_config`,
  `machines::changes::sign_configs`, `fleet::mesh::install`,
  `fleet::mesh::check_root`, `fleet::mesh::bind`,
  `daemon::follow_configs`

## Kubernetes terms

Fleet roles take Kubernetes names: the coordinating role is the control
plane, its placement its scheduler function; the authority keeps its
name, the cluster CA's analog. New fleet concepts default to Kubernetes
terms.

- Why: Kubernetes users don't learn a second vocabulary for the same
  shapes.
- Rejected: `scheduler`: kube-scheduler only binds pods, ours federates
  views, saves rows and never idles out; keeping `hub`: a vocabulary of
  our own; renaming the authority: its own role, maybe elsewhere;
  reading old names: fleets are made again.
- Code: `fleet::member::ControlPlane`, `commands::machine`

## Rows name their config root

Each host tags its rows with `mesh_root`, the name the log signs their
root under (none for unsigned); federation passes it through. The
dashboard groups by it: a signed root's sandbox is one group across
hosts, an unsigned one its host's (machine, path); rows with no recorded
root are backfilled at display time.

- Why: a fleet running one config shows each sandbox once, not once per
  host.
- Rejected: grouping by (machine, sandbox): repeats per host; by root
  path: differs per host; ids computed by the dashboard or control
  plane: only the owning host knows its bindings; rewriting old records:
  backfill leaves disk alone.
- Code: `fleet::mesh::root_id`, `serve::api::InstancesList::of`,
  `tui::data::group_key`

## Placement on request

Only a `run --place` is placed; any other run the user types runs on
the member whose config it names, `--machine` or a qualified name picking
the machine. The control plane decides: a member asks `fleet.place` with
its spec, capacity and the machines it reaches, the control plane's
daemon answers from its fleet-wide view with the pure `place`, and the
member moves the code and forwards over its own paths; with the control
plane unreachable it runs here, with a note. Soft caps never refuse: an
over-cap machine scores low, and with every one over the best is used
and the output says so. A sandbox tied to its host (`placement = "home"`,
or what the worker policy with no allowances would refuse of its merged
config) runs here with a note before the control plane is asked,
whatever a worker's trust or allowances; `shared-volumes/` paths and
`worktree-link` aren't ties.

- Why: the user's own sandboxes stay on their machine and nothing waits
  on the control plane; the control plane holds the fleet-wide view, the
  member the code and its links; a tie known up front beats a worker's
  refusal after the code moved.
- Rejected: placing every run by default with a `--here` opt-out: the
  user's sandboxes moved and waited on the control plane; caps that
  refuse: nothing was limited before placement; satisfying ties per
  worker: it waits on named host resources.
- Code: `fleet::placed::asked`, `fleet::placed::by_control_plane`,
  `fleet::placed::for_member`, `fleet::placed::tied`, `fleet::place::place`,
  `fleet::code::ties`, `config::Placement`

## GPU placement

A worker's capacity report says whether it has a usable GPU and lends it
(`[allow] gpus = true` or trust `full`). A run requiring one goes only
to a lender or stays on the requester; an optional one scores a bonus.
Allowances are set only on the worker (`member.set {allow}` is local;
`machine add` applies them over its ssh), and the worker policy still
enforces them.

- Why: a GPU needs no host path, so placement can reason about it per
  worker.
- Rejected: a required GPU as a tie keeping runs home: wastes lenders;
  waiting for named host resources: blocked on config design, and can
  fold it in; peers setting allowances: lending is the worker's consent;
  enforcing in placement only: the worker checks its own runs.
- Code: `serve::capacity::GpuReport`, `fleet::place::gpu_check`,
  `fleet::placed::gpu_need`

## Code moves from the checkout

A placement sends each folder from its own checkout on the placing
host, never from a remote: its branch and a WIP snapshot (tracked
changes plus untracked, non-ignored files, committed through a temp
index on a transient ref) bundled `--not` the receiver's haves. A repo is
known by the first 16 hex of the sha256 of its sorted root commit ids; an
unborn one first gets `refs/devsandbox/root`. The receiver keeps a bare
cache per repo and sender under that sender's fleet root and cuts the
checkout from it, the WIP applied to a new checkout or to one no
instance mounts (recut); a mounted one keeps its working tree. A config
root moves as a tar (its `.git` left out). A placing host that isn't the
control plane, placing on another member, also sends the refs into the
control plane's cache, best effort.

- Why: a third-party remote would push unfinished work, and a repo
  started locally has none; a worker never needs credentials; root
  commits name a repo across clones with no remote, and caches per
  sender keep the id from being a trust boundary; a mounted checkout may
  be in use; the control plane's copy outlives a laptop going to sleep.
  Bundles sit behind the `Transfer` seam, so a sync layer for what git
  doesn't carry can replace them without changing callers.
- Rejected: cloning `origin` on the control plane (the first transfer):
  only pushed, committed work moved; touching the user's index, branch
  or stash for the snapshot; moving an existing checkout as `land` does:
  a repeat placement's fast-forward hit the WIP's files.
- Code: `fleet::code::offer`, `fleet::code::repo::identity`,
  `fleet::code::wip::snapshot`, `fleet::code::repo::land_from`,
  `fleet::code::haves_of`, `fleet::code::mirror`

## Fetch-back by the placer

A placed instance's work comes back by a pull from the host that placed
it: the worker snapshots the instance's `folder` onto
`refs/devsandbox/wip/<instance_id>` and bundles it with the branch
`--not` the asker's haves, admitting it only for an instance under the
asker's fleet root unless `full`; the asker lands it in the checkout its
own `placements.json` records as `refs/devsandbox/<machine>/<instance>/…`,
never the user's branches, index or working tree. An `rm` typed there
fetches back first and refuses when that fails (`--force` skips it); a
`done` fetches back best effort.

- Why: the user's branches are never rewritten silently; the worker
  doesn't get to name a path on the placing host; an `rm` would
  otherwise drop the placed work.
- Rejected: the checkout the worker names: the worker would pick what
  the placing host writes into; landing on the user's branches: a
  silent rewrite.
- Code: `fleet::code::fetch::fetch_call`, `fleet::code::fetch::fetch_back`,
  `fleet::code::fetch::check_local`, `fleet::code::fetch::before`,
  `fleet::placements`

## Daemon-written package store

A sandbox's npm and crates.io traffic for its `caches` goes through the
daemon by intercepting registry hosts, no tool config or lockfile
touched. Only the daemon writes the store, from its own TLS fetch of a
credential-less `GET` `200` on an immutable tarball URL; the rest passes
through, and clients' integrity checks are the second line. No route to
the daemon: the helper tunnels direct. A placed instance's store fills
from its placer first ([package cache](package-cache.md)).

- Why: warm installs for new instances without any sandbox writing
  something another trusts.
- Rejected: sharing or copying an instance's cache: whatever it writes,
  it can poison; per-tool registry config: rewrites user config; parsing
  metadata or caching everything: more surface, private packages in the
  store; failing without the daemon: the cache never breaks an install.
- Code: `config::cache_hosts`, `broker::packages::Cache`,
  `broker::packages::tarball::is_tarball`, `serve::fleet::packages`

## Pass-through stays encoded and kept alive

What the package cache passes through (packuments, the sparse index,
everything not kept) goes upstream with the client's `Accept-Encoding`,
its answer streamed back as encoded, and a bodiless `GET`/`HEAD` reuses
pooled upstream connections. Kept tarballs and every credentialed call
stay on `identity` and one connection per request
([package cache](package-cache.md#upstream)).

- Why: pnpm 12 fetches full packuments for every dependency; forced to
  `identity` they crossed the link and the bridge 4-13x larger (a cold
  800-package install moved ~580 MiB of JSON instead of ~130), which is
  what made installs through the cache minutes slower than direct. A
  fresh TLS handshake per packument added a round trip on each.
- Rejected: decoding for the client (the broker reads nothing in these
  bodies, so it would only cost CPU and bytes); raising the bridge's
  connection caps or an async runtime (measured: at 16, 64 and 200
  parallel requests the proxy kept pace with direct, the bytes were the
  cost); pooling credentialed calls (a connection's state is the
  upstream's, and those calls are few and need `identity` for masking).
- Code: `broker::upstream::Request::passthrough`, `broker::upstream::pool`,
  `broker::packages::pass`

## Notifications over our own D-Bus client

The broker's permission and login popups go to the desktop notification
spec over the session bus through devsandbox's own D-Bus client
(`src/dbus/`), Linux only, owned by one notifier thread in the daemon.
The client is the fixed subset those popups need: `Hello`,
`AddMatch`, `GetNameOwner`, `GetCapabilities`, `Notify`,
`CloseNotification`, and the `ActionInvoked`, `NotificationClosed`
and `NameOwnerChanged` signals. A signal counts only from the server's
current unique name, or for `NameOwnerChanged` from the bus driver
(`org.freedesktop.DBus`). No bus or no server falls back to `notify-send`; every
other popup keeps it.

- Why: an answer from the popup needs its actions' signals, which GNOME
  Shell sends only to the connection that called `Notify`, and a popup
  must be closable once its request is answered elsewhere. That subset
  is small, with no new dependency and nothing for musl, macOS
  or Windows; the tree already hand-rolls HTTP and WebSockets. Any peer
  can send us a signal, so one counts only from the server's owner or
  the bus driver. Other popups keep `notify-send`: their CLI-process
  callers would hold a bus connection for nothing.
- Rejected: `zbus` 6 (no blocking API; an async runtime and its own
  helper thread in a daemon built on std threads, +16 crates, +2 MB);
  `zbus` 5's blocking API (+43 crates, +3 MB, a major version no longer
  developed); shelling out to `gdbus` or `dbus-send` (a short-lived
  child never sees the signals); `notify-send --action` (libnotify
  0.7.10, newer than Ubuntu 22.04's; one child per popup, and no way to
  close a popup whose request was answered elsewhere).
- Code: `notifier::Notifier`, `dbus::Conn`, `dbus::wire`,
  `broker::serve::Service::with_notify`
