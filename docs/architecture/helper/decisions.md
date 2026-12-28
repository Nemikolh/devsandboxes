# Helper decisions

The rules that shape the in-container helper `devsbd` — how it ships, talks
to the host, and holds interactive work — each with why and what was
rejected.

## Embedded helper

Static musl `devsbd` binaries (x86_64 and aarch64 Linux) are built apart
from cargo (`scripts/build-devsbd.sh` or CI) and embedded in `devsandbox`
by `build.rs`; a missing blob leaves the helper unavailable so plain `cargo
build` works. Installation writes the binary into a running container
through `exec -i -u root … /bin/sh -c` stdin, a no-op when the recorded
build hash already matches. Mechanism: [overview](overview.md#embedding).

- Why: a relay process must exist in every container, offline, on any distro
  image, and on Apple `container` (no file binds, no `docker cp`); embedding
  version-locks helper and CLI by construction.
- Rejected: downloading in the image (no offline, drifts from the CLI);
  bind-mounting from the host (fails on Apple `container`); `docker cp`
  (not on every runtime); building the helper from `build.rs` (deadlocks on
  the target lock, leaks env, reruns every check, can't work from the
  crates.io tarball).
- Code: `devsbd::embedded`, `devsbd::install`, `devsbd::ensure_recorded`,
  `INSTALL_SCRIPT`

## Dependency-free helper

The `devsbd` crate has an empty `[dependencies]` table (std only) and a
size profile of its own (`[profile.devsbd]`: lto and panic can't be set
per package), and every format it shares with the host is a plain Rust
file included on both sides with `#[path]` rather than a shared crate.
JSON the helper only relays is syntax-checked in the helper and carried
opaque; the host owns the schema. Mechanism: [protocol](protocol.md).

- Why: `devsbd` is copied into every container, so its size is the product;
  serde and a shared crate would cost a lot of it. Without C dependencies,
  `rust-lld` cross-links both arches from any host.
- Code that both run is shared the same way, not only formats: the records of
  runs and sessions, and the sessions themselves (`records`, `pty_session`),
  so it takes no crate either and declares the libc calls it needs. What a
  container and this host do differently is a `records::Place`.
- Rejected: serde + a shared crate (the size); checking relayed JSON schemas
  in the helper (would pull in serde and duplicate the host's schema).
- Code: `devsbd::proto`, `devsbd::escape`, `devsbd::notify`,
  `devsbd::control`, `devsbd::bootfile`

## Additive protocol

The frame protocol `proto::VERSION` stays 1: new frame kinds and `caps` bits
are added, a reader skips unknown kinds and ignores unknown bits, and every
addition is gated on a cap or feature. In-container CLI capabilities are
reported apart, by `devsbd features`, from both `version` (build hash) and
the link's `caps`. Mechanism: [protocol](protocol.md#frames).

- Why: a running container keeps the helper it started with while the host
  binary upgrades; a version bump on every change would mismatch every
  running helper until its container restarts.
- Rejected: bumping `VERSION` per change (mass mismatches on upgrade). A
  truly incompatible change would still need a bump, so every addition must
  stay optional.
- Code: `proto::VERSION`, `proto::caps`, `proto::Frame`

## One helper daemon per container

One active `devsbd daemon` runs per container, holding a pidfile lock; a
starting daemon of a different build hash takes over ("last start wins",
disk always matches the active daemon — the test is hash *inequality*, not
newer, so a downgrade takes over too), and so does one of the same build
finding the broker file changed since the holder read it (a digest in the
pidfile, the file read under the lock). It takes the holder's listening
sockets over `devsbd.ctl` (`Handoff`, `SCM_RIGHTS`), and the old daemon
stays on as a lame duck for the bridges of drained hosts still carrying
streams, bounded by `LAME_DUCK_MAX` (10 min); an old daemon that doesn't
answer, or sockets the newcomer can't use, get `Quit` and a fresh bind.
The serve daemon owns the one long-lived host-side bridge per running
container; callers that need it ask with `bridges.ensure` instead of
spawning their own. Mechanism: [in-container](in-container.md#takeover),
[protocol](protocol.md#daemon-takeover).

- Why: a container is reached by host binaries of different builds over its
  life; two daemons accepting would fight over the agent and API sockets,
  and refusing the newcomer would leave a daemon serving a binary that no
  longer matches the one on disk. Moving the same sockets means a
  connection queued on one is accepted by the newcomer; the lame duck means
  an upgrade no longer cuts a model's stream or a push, which the host's
  own handoff keeps on its drained bridges. Only drained hosts' bridges are
  kept: a host attaches a new bridge only when its bridge ends, so a
  serving host's bridge kept on the lame duck would leave the newcomer
  without that host for as long as it carried a stream. The bound keeps an
  old binary from lingering. The broker digest: the boot hook starts a
  daemon on every container start, the host's `start` included, before the
  host rewrites the broker file, and a daemon sets up phantom files and
  listeners only at its start; same-build-exits alone left that daemon
  running on the previous start's file (or none) until the next upgrade.
  An unchanged file keeps the running daemon, so the many
  `ensure_recorded` calls (bridge heals, forward resolves) don't churn it.
- Rejected: `Quit` alone (every listener closes with the old daemon: open
  proxied connections cut, new ones refused until the newcomer binds);
  `SO_REUSEPORT` on the proxy ports (connections queued on the old listener
  are reset when it closes, and unix sockets can't use it); keeping every
  bridge with streams (the newcomer starved of a serving host, above);
  refusing a different-build newcomer (stale daemon); the host always
  replacing a same-build daemon after `sync_broker` (every bridge heal
  would cut the bridges); a daemon re-reading the broker file on a signal
  (rewiring live listeners and ports in place, which the handoff already
  does); the hook starting no daemon on a host's `start` (the container
  command can't tell who started it); "newest wins" by
  version compare (a reinstalled older build on disk wouldn't take over,
  leaving a mismatch); per-caller bridges (notify, control and agent
  reports would have no single place to go).
- Code: `devsbd::daemon::take_over`, `devsbd::daemon::hand_off`,
  `devsbd::daemon::kept_by_lame_duck`, `devsbd::handoff`, `serve::host`,
  `bridges.ensure`

## SSH agent relay

On unix with an embedded helper the host ssh-agent is relayed over the
bridge, never bind-mounted: the in-container daemon serves
`/run/devsandbox/ssh-agent.sock` (0666) and relays each connection to a host
agent chosen per stream. `SSH_AUTH_SOCK` is injected per `exec` at that one
fixed path, never via `run -e`. Builds with no embedded helper fall back to
a re-pointable bind mount. Mechanism: [ssh-agent](ssh-agent.md).

- Why: the private key must never enter the container, and bind-mounting the
  host socket fails on Apple `container`, breaks on agent rotation (new
  socket path), and hits uid mismatches between the socket owner and the
  container user.
- Rejected: bind-mounting `SSH_AUTH_SOCK` (no Apple `container`, breaks on
  rotation, uid mismatch); setting `SSH_AUTH_SOCK` on `run` (wouldn't follow
  a rotated host agent and would leak to processes that shouldn't have it).
- Code: `run::relay_first`, `devsbd::relay_mode`, `exec::ssh_auth_sock_env`,
  `bridge::AgentCandidates`

## Exec sessions

Every tty `exec` into an instance with the helper is a helper session: the
helper's supervisor owns the pty and the command, later clients attach, and
one client holds it at a time (a new attach takes the old one over). A
session ends only when its program exits, when it is ended explicitly, or
with its container — never for being idle. Piped execs, helper-less
instances and service terminals stay plain execs. Mechanism:
[in-container](in-container.md#sessions-devsbd-session-newattachlsrmprune).

- Why: a plain `<runtime> exec -it` was lost when its client went (ssh
  dropped, a tab closed): docker and podman can't re-attach to an exec and
  nothing sends it `SIGHUP`, so a long agent session died on a short outage.
  A reattach sees what comes next, not what it missed: a session may live
  forever, and so would its log.
- Rejected: plain runtime execs (unreachable after the client goes); a
  per-session output log (unbounded for a session that never ends); an
  idle timeout (idle can't be told from an agent working unwatched or a
  shell left overnight, which are exactly the sessions worth keeping — an
  opt-in timeout can come later).
- Code: `commands::exec::session_for`, `commands::exec::choose_session`,
  `devsbd::pty_session`

## Session client exit codes

A `devsbd session` client exits with its program's own status, or with a code
the helper reserves: `NO_SESSION_EXIT` (250) when there is no session to attach
to (unknown id, `lost`, or the connection to the supervisor went away without
an end), `DETACHED_EXIT` (251) when another client took the session over, and
`VERSION_EXIT` (252) when the session was started by a helper speaking another
session wire version. `session rm` reports a missing session as 250 too. An
attach is kept as an end value apart from exit codes until it reaches the CLI
or the RPC caller. Mechanism: [in-container](in-container.md#sessions-devsbd-session-newattachlsrmprune).

- Why: the codes sit above every status a shell reports for a program (0–125,
  126/127, 128+n for signals up to 64 → 192), below ssh's 255, and apart from
  the helper's own (`control::EXIT_*`, `proto::MISMATCH_EXIT`), so a caller
  can tell them from the program's own status (only a program choosing the
  exact code can't be told). `VERSION_EXIT` is not 250 because the session is
  still there and its program runs on: the supervisor keeps its binary while a
  newer helper is installed. `session rm` uses 250 so the host's `exec --end`
  tells "not there" from a failed end without reading stderr.
- Rejected: reusing 250 for a version mismatch (the host would report a live
  session as gone).
- Code: `pty_session::NO_SESSION_EXIT`, `pty_session::DETACHED_EXIT`,
  `pty_session::VERSION_EXIT`

## Mux never blocks its frame reader

The frame reader of a `Mux` (`serve_with`) never waits on the connection's
writer, a flow stream's local socket or a callback that takes long: replies
it owes go through a control queue drained by their own thread
(`Mux::send_ctl`), each flow stream has a write queue and a writer thread, and
`on_open`, `on_connect` and `on_close` must return at once. Mechanism:
[protocol](protocol.md#mux).

- Why: a pump can hold the writer while blocked on a full pipe that only the
  peer's reader drains; if the peer's reader sits in the same spot, neither
  pipe drains again. A reader that stalls also leaves `last_inbound` stale,
  so the keepalive would call a live peer dead. Identical queued `Pong`s
  coalesce so a peer flooding `Ping`s without reading can't grow the queue.
  The keepalive `Ping` uses `try_lock` on the writer for the same reason: a
  writer stuck on a wedged peer must not park the thread that decides the
  peer is dead. `last_inbound` starts at construction, so a peer that never
  sends a frame is still declared dead after `KEEPALIVE_TIMEOUT`.
- Why per-stream state is small: the per-stream threads run on 128 KiB stacks
  (`STREAM_STACK`; buffers are on the heap, and it still leaves room for a
  panic's message and backtrace). One condvar serves a flow stream's pump
  (waiting for credit) and writer (waiting for data), every change is
  announced with `notify_all`, so neither misses its wake-up. `recv_credit`
  mirrors the peer's send credit, so an inbound `Data` beyond it is an
  overrun and the write queue is bounded by the window by construction.
  Host-allocated ids count up and skip live ones: after a both-`Eof`
  teardown the peer may not have processed our last frame for an id yet, and
  reusing it at once could graft stale frames onto the new stream.
- Why the ordering rules: a stream is registered before its `Connect` or
  `Open` goes out so the peer's answer finds it, and its threads start after
  so no `Data` precedes that frame. `serve` sets `ended` before it clears
  pending queries and drains streams, so a `port_query` or `open_host` racing
  the end either sees `ended` or has its entry cleaned up. A refused duplicate
  id makes a misbehaving peer drop its existing stream with that id, which is
  acceptable: only a broken or hostile peer reuses a live id. Stream caps
  count peer-allocated streams apart from forwarded ones, so forwards can't
  crowd out the agent. An older peer never sends `Caps`, so `peer_caps` is
  `None` and the daemon treats it as agent-capable.
- Rejected: writing replies inline from the reader (the deadlock above); a
  trait object for `Conn` (the mux stays std-only and monomorphic).
- Code: `mux::Mux::send_ctl`, `mux::Mux::serve_with`, `mux::STREAM_STACK`,
  `mux::next_host_id`

## Host bridge ordering and caps

A host bridge publishes state in a fixed order and bounds what a container
can make it run. Mechanism: [bridges](bridges.md#lifecycle-of-one-bridge).

- Why the order: the handshake thread sets `done` before it records a
  failed `outcome`, so a caller that sees the failure also sees the bridge
  dead and an urgent reconcile respawns it; it publishes the mux and the
  daemon's caps before it reports `Ready`, so a caller that sees `Ready` finds
  `peer_caps()` and `connect()` ready, and likewise the board's link. A
  watchdog kills the child if no handshake result comes within
  `HANDSHAKE_TIMEOUT`, which unblocks the blocking read; `timed_out` makes the
  handshake thread report the timeout, not the EOF. A bridge exiting
  `MISMATCH_EXIT` is classified a version mismatch from the exit code, not
  its text. The bridge advertises `own & daemon` caps, so `daemon_caps` is
  what the whole path can serve.
- Why the board is keyed by spawn id: a replaced bridge's late news must not
  overwrite its successor's, and its late link must not outlive the
  successor's arrival. A spawn that fails (the `exec` can't start) does not
  wake the host poll: the wake would make the next pass retry at once, in a
  loop.
- Why the caps: handler threads are capped apart (`MAX_HANDLERS`,
  `MAX_BROKER_HANDLERS`) because the container controls its end of the mux and
  a peer `Close` frees the mux entry while our handler keeps going, so
  `mux::MAX_STREAMS` alone doesn't bound them; broker connections last
  (keep-alive, SSE) and must not starve notify and control. The numbers
  (`MAX_BROKER_HANDLERS` 128, `mux::MAX_STREAMS` 160) fit a package
  manager: it keeps up to 64 requests in flight plus its keep-alive pool,
  each a broker connection for its life, and every package cache host
  connection is an `HTTP_PROXY` stream; 32 streams stay for agent, notify
  and control. Their cost bound: a container that opens every stream can
  make the host buffer at most `MAX_STREAMS` × `proto::INITIAL_WINDOW`
  (256 KiB), 40 MiB per bridge. A control stream
  whose request doesn't end within its timeout is dropped, a wedged
  `events-follow` writer is cut well past `control::FOLLOW_PING`, so a healthy
  idle follower never is.
- Why a broker slot is released before its stream closes: the helper
  reopens as soon as it sees a stream end, and a slot still held then
  would refuse it. `open_stream` keeps a clone of the handler's socket
  past the slot's drop; a `shutdown` would close the socket under that
  clone, so the broker (`broker::serve::Service`) closes by dropping its
  handles (TLS `close_notify` first). Rejected: passing the slot into
  `Broker::serve`, which would make every exit path in the broker release
  it.
- Why control ops are serialized: each state-writing op is a `devsandbox`
  subprocess loading and saving `state.toml`; two at once would lose a write.
  Reads (`ls`, every run op) and non-dispatchers skip the lock so they never
  wait behind a long `ensure`.
- Why `NOTIFY`/`CONTROL`/`HTTP_PROXY` are advertised only with a sink or
  broker: short-lived sink-less bridges (forwards) must not take notify
  streams, whose records would be dropped with them, nor control requests,
  which must outlive a one-shot command; without a broker the helper answers
  its clients `503` itself rather than routing them to a bridge that refuses
  the stream. An `open` record's `ok` means taken, not opened: a refused URL
  isn't worth a resend.
- Code: `bridge::attach_with`, `bridge::BridgeBoard`, `bridge::own_caps`,
  `bridge::dispatch_control`

## The helper answers its client only after `Accept`

The receiver of a flowing `Open` answers it: `Accept` once attached, or
`Close` with `proto::REFUSED_BUSY` when a cap refused it. The helper's
`HTTP_PROXY` opens (`Mux::open_flow`, `broker::open`) wait for that answer
before the proxy port's `200` or before relaying a listener's client; a busy
refusal is retried with backoff for up to `BUSY_WAIT`, then any refusal or no
answer within `ACCEPT_TIMEOUT` sends a package cache host (`fallback`)
direct, uncached, and anything else gets a `503` saying why. No host-side
log line marks a refusal. Mechanism: [protocol](protocol.md#mux),
[in-container](in-container.md#proxy-ports).

- Why: without an answer, a refused stream reached the client as an EOF
  inside its TLS handshake (the `200` had already gone out), with no log on
  either side; a package manager's burst of connections hit exactly that.
  Now the client gets an HTTP status it reports, or is served direct.
- Why retry busy before falling back: under a burst, a direct tunnel at once
  would leave the burst's tarballs out of the package cache; slots free
  within milliseconds as connections end, so a short retry keeps them
  cached. It also covers a stream that ended a moment ago still counted
  against `MAX_STREAMS` until both `Eof`s and the drain.
- Why `Accept` comes from the stream's pump thread: it is written ahead of
  the stream's first `Data` without the frame reader writing inline. Bytes
  the peer sends after it wait in the opener's stream queue until the relay
  starts, so none is lost.
- Why no log line per refusal: the client now sees the failure, and a line
  per refusal would flood `serve.log` under exactly the load that causes
  them.
- Rejected: a direct tunnel on the first refusal (simpler, but skips the
  store under a burst); writing the `200` before `Open` and relying on the
  stream (the silent EOF above).
- Code: `mux::Mux::open_flow`, `mux::admit_open`, `proto::REFUSED_BUSY`,
  `broker::open`, `bridge::open_stream`

## Daemon routes by the host's caps

The daemon sends a stream to the newest attached bridge whose host serves its
channel, and keeps every attached bridge so one ending falls back to the
next. A bridge counts as capable by `daemon::known_host_caps`: a bridge whose
own `Hello` carries no caps is a pre-forwarding one whose host never sends
`Caps` (agent only); one with caps whose host `Caps` hasn't arrived yet is
pending, capable of nothing; once `Caps` arrives, exactly those, and a later
`Caps` replaces them (a draining host sends `Caps(0)` to take no new stream
while its open ones run on). Held agent and broker clients wait for a capable
bridge, not merely a non-empty list: `HOLD`, or `GAP_HOLD` while a bridge's
host has stopped serving the channel (a handoff's gap until the successor's
bridge attaches).
Mechanism: [protocol](protocol.md#frames).

- Why: the daemon registers a bridge right after the bridge↔daemon handshake,
  but the host's `Caps` comes a `docker exec` round trip later, so "no `Caps`
  yet" is ambiguous. Counting a pending bridge as agent-capable would route
  agent clients to a just-spawned `devsandbox port` bridge that refuses them,
  breaking ssh in the container whenever a forward reconnects. A bridge is
  registered before its mux starts reading, and notifiers take the list lock
  before waking waiters, so no wake-up slips between a route's predicate
  check and its wait. A client arriving with no bridge waits `HOLD`: the host
  starts a CLI `exec`'s bridge concurrently with the command, so a command
  using the agent at once can beat it.
- Why `GAP_HOLD` only in the gap: a handoff's successor attaches its bridge
  seconds after the old host's `Caps(0)`, which `HOLD` would answer with
  `503`s, while holding every client 5 s would slow each failure in a
  container no host serves.
- Why the keepalive: a wedged bridge stops reading, so it also stops sending;
  inbound silence is what catches it, `on_dead` shuts the control connection
  so `serve` returns and the bridge leaves the list. Without it a wedged
  newest bridge would stall every agent request routed to it.
- Why the daemon's `Hello` advertises `DAEMON_CAPS`: the bridge passes the
  host `own & daemon` caps, so the host only uses what this daemon can serve.
  `RPC` is always advertised; which methods a daemon offers is `rpc.methods`'
  answer. A `Connect` is dialed on its own thread so the frame reader never
  blocks on a slow TCP handshake.
- Why a bounded follow queue: an `events-follow` relay queues `FOLLOW_QUEUE`
  chunks for a slow client and drops the follower past that (it exits 75 and
  reconnects, getting everything unacked again) rather than backing the
  host's bytes up into the mux, whose frame reader writes legacy streams
  inline and would stall every stream on the bridge.
- Accepted gap: an older CLI exec'ing a newer helper sends no `Caps` behind a
  capable bridge, so that bridge is never used for agent routing and the
  daemon falls back to others. Mixed CLI builds already evict each other on
  takeover, so it is rare.
- Rejected: treating a pending bridge as agent-capable (the ssh breakage
  above).
- Code: `daemon::known_host_caps`, `daemon::route_index`, `daemon::Bridges`,
  `daemon::serve_bridge`

## Root writes into the container

The host writes the helper, the boot file and the broker file as root
through `exec -i -u root … /bin/sh -c` with `PATH` pinned
(`runtime::fixed_path`), each to a temp file renamed into place. Install
tries the recorded arch, else the host's, then the other, and keeps the
first whose `devsbd version` reports its hash. Mechanism:
[in-container](in-container.md#files-and-sockets).

- Why: the rename means a concurrent `devsbd version`, a hook firing
  mid-write or a starting daemon sees the old file or the new one, never half
  (the install's temp name is per shell, `$$`, so the daemon's install and
  `start`'s can't interleave). A container whose env puts a planted dir
  first on `PATH` must not get its fakes run by these root execs. The
  broker file is world-readable: `devsbd boot` may start the daemon as the
  container command's user, and it holds nothing secret (phantoms are on the
  container env anyway). It is rewritten on every ensure and before the
  daemon starts, since `/run` may be a tmpfs a restart emptied and the
  daemon reads it only as it starts. The binary survives a docker restart
  (`/run` is in the writable layer; the daemon doesn't, the bridge
  self-heals that); the reinstall on every `start` is for CLI upgrades and
  images that mount a tmpfs at `/run`. The arch retry is blind, not an
  `exec format error` match whose code and text differ per runtime, and not
  a `uname`/inspect probe: local runtimes run host-arch containers except
  emulated images, which the second try covers.
- The install script makes the outbox, runs and sessions dirs world-writable
  and sticky because `devsbd notify`, `run start` and `session new` run as
  the sandbox user. The dirs and the `/usr/local/bin` links are best-effort
  (read-only or missing dirs), each wrapped in `{ …; }` so none turns a good
  install into a failure. `/usr/local/bin/xdg-open` (ahead of `/usr/bin` on
  every default `PATH`, so it covers processes outside `devsandbox exec`'s
  env) is linked only when nothing is there, not even a dangling link: an
  image's own `xdg-open` is never clobbered, and one this script made already
  points at `devsbd`.
- Rejected: a plain `cat >` over the binary (a half-written helper is
  visible); resolving the shell or tools through the container's `PATH`.
- Code: `devsbd::install`, `devsbd::sync_boot`, `devsbd::sync_broker`,
  `devsbd::ensure_recorded`, `INSTALL_SCRIPT`

## Host → daemon RPC

The host asks a container's `devsbd daemon` for work over the bridge, one
request per host-opened `Open(RPC)` stream, length-prefixed records
inside, cancel = closing the stream. `RPC` is a flowing channel. One
choke point per side: every call goes through the serve daemon's
`HelperClient` (per-container queue, one log line per call,
`meta.caller` stamped) and the daemon's method table. The host picks per
method from `rpc.methods`; a method the helper doesn't offer (no
`caps::RPC`, or a `needs_root` method on a daemon not running as root)
keeps its `exec` path. Bootstrap (install, daemon start, the bridge), the
CLI's and dashboard's own interactive `exec -it`, non-unix hosts and
anything without `serve` stay `exec`. Mechanism:
[protocol](protocol.md#rpc), [bridges](bridges.md#host--container-requests).

- Why: as a fresh `<runtime> exec` each, host-initiated operations had no
  single place to queue, serialize, block, log or retry, and container
  work depended on the host process that started it. A stream per request
  gives concurrency without head-of-line blocking; records ride inside
  because `Data` frame boundaries mean nothing. `needs_root`: `devsbd
  boot` starts the daemon as the container command's user, who can't act
  as another. `session.*` over RPC: a fleet worker runs no CLI for the
  control plane, so its `PTY` needs a daemon-side attach; the daemon
  attaches as one more client, so the supervisor's one-client takeover
  applies to it.
- Rejected: legacy `Open` streams (their `Data` is written inline on the
  frame reader, so one slow consumer stalls the link, keepalive
  included); a `VERSION` bump (an old peer ignores the bit and the host
  keeps `exec` for it, [additive protocol](#additive-protocol)).
- Code: `proto::channel::RPC`, `proto::caps::RPC`, `proto::channel::flows`,
  `mux::Mux::on_host_open`, `mux::Mux::open_host`,
  `mux::Mux::close_stream`, `rpc::Record`, `rpc_server::METHODS`,
  `serve::helper::HelperClient`, `dispatch::run_op`

## Command endpoints

An `ENDPOINT` stream's request may name a command instead of a socket;
the daemon spawns it for that stream alone, its stdin and stdout the
stream, and kills its process group when the stream ends or it exits.
The form is gated on its own cap, `caps::ENDPOINT_COMMAND`, so a helper
from before it answers `unsupported` on the host instead of a parse error
([additive protocol](#additive-protocol)). Mechanism:
[in-container](in-container.md#devsbd-daemon),
[protocol](protocol.md#endpoints).

- Why: agents like Claude Code serve only stdio
  (`claude -p --input-format stream-json --output-format stream-json
  --verbose`),
  no socket; a command endpoint makes them reachable like any endpoint.
  The child's lifetime is the stream's: one stdio protocol has one client,
  and the stream is that client. It runs as `devsandbox exec` runs a
  command: the instance's `remote_user` (the identity plan's exec user,
  which may differ from the config's `remoteUser`), its workspace, and the env
  `commands::exec::exec_context` builds (remoteEnv, git's env, home, the
  ssh agent socket), computed by the host and sent in the request, since
  agents need remoteEnv and git's env. A non-root helper runs it only as
  itself, since it can't switch users. Its caller travels in the request
  and reaches it as `DEVSANDBOX_CALLER`, set last so the env can't
  override it: a stdio protocol owns its first bytes, so no caller line.
- Why not `io::copy` into its stdin: on Linux it splices a socket into
  the pipe, holding the pipe's lock while waiting on the socket, so the
  command couldn't exit until the host sent more.
- Why the hang-up check stops once stdout is done: a unix socket reports
  a hang-up once both halves are shut, with the host's last bytes still
  queued; ending then would cut stdin short. Cost: once stdout is done, a
  host that sent `Eof` and one that left look alike, so a hang-up seen
  while stdin's pipe is full ends the host's input there (a command that
  never reads would otherwise outlive its host).
- Why kill the group, after a grace, unreaped until then: an agent's
  tools are its descendants and must die with it; `SIGTERM` lets it save
  a session, `SIGKILL` bounds one that won't go; seeing its exit with
  `WNOWAIT` and reaping only after the kill keeps its pid, the group's
  id, from being reused by an unrelated group meanwhile.
- Why a failure rides the stdout's `Eof` as its reason: after `ok` the
  stream is the command's bytes, and a client like `claude -p` exiting 1
  over a missing flag otherwise only sees EOF. The stderr tail (bounded,
  drained while it runs: a full pipe would block it) says why, the host
  logs it; a kill on the stream's end isn't the command failing, so it
  says nothing. Not a `Close` reason: the receiver drops data it hasn't
  written out yet, and after the host's own `Eof` the daemon's ends the
  stream before a `Close` lands. Stdout's EOF waits `EXIT_WAIT` for the
  exit status, which a command closing stdout early pays once.
- Rejected: interleaving stderr into stdout (corrupts a stream-json
  protocol); the helper's own stderr (unbounded, nowhere visible); an
  in-band error frame after `ok` (the stream is the command's bytes).
- Rejected: a long-lived supervised process shared between streams
  (a turn in flight would survive the client), since a single-client
  stdio protocol can't be shared between two clients; folding the form
  into `caps::ENDPOINT` (a helper from before it would refuse the request
  as malformed, not as missing a feature).
- Code: `endpoint::Request`, `endpoint::check_command`, `endpoint::check_env`,
  `endpoint_server::spawn`, `endpoint_server::run_command`,
  `endpoint_server::failure`, `Mux::set_eof_reason`, `Mux::open_host_told`,
  `proto::caps::ENDPOINT_COMMAND`

## Agent keys by allowlist

Under a git-host claim the relay offers and signs with only the keys the
config names (`ssh-keys`, none by default), and a named key with
destinations signs only a login bound by `session-bind@openssh.com` to
one of those hosts' keys, read from the host's own `known_hosts`.
Mechanism: [ssh-agent](ssh-agent.md#key-filtering).

- Why: ssh to the git host through the relay would go past the repo fence
  with the user's key. Refusing sessions bound to the git host's keys
  can't stop that: the sandbox's own client can bind to a host key it
  made up, then have a plain `publickey` request signed, which names no
  host key. A forger can't bind the git host's session to a key it
  doesn't hold, so an allowlist holds where that denylist can't.
- Rejected: a denylist of the git host's keys (above); requiring
  session-bind for every key (Go's x/crypto/ssh, libgit2 and OpenSSH
  before 8.9 would break; without it a client loses named keys only);
  destinations' host keys from the container's `known_hosts` (the sandbox
  could plant its own key under the destination's name); confirm-on-sign
  (a named key is the user's explicit choice, and a sign carries no repo
  to show: an ask per fetch would be noise); VS Code attach without
  leaks (a socket reaper, a bridge-less attach): `devsandbox vscode`
  refuses on a claim, `--allow-credential-leak` the escape hatch.
- Code: `devsbd::agent_filter::Filter`, `devsbd::agent_filter::Gate::for_instance`,
  `devsbd::agent_filter::SshKeygen`

## Identity apply edits in place

`devsbd identity apply` rewrites `/etc/passwd` and `/etc/group` itself and
walks only the account's home and the volumes it claims, entry by entry,
never following symlinks nor crossing devices; the walk runs before the
`/etc` writes. Mechanism:
[in-container](in-container.md#devsbd-identity-apply).

- Why: images needn't have `usermod`. `/etc/shadow` and `/etc/gshadow` are
  keyed by name and nothing is renamed, so they stay as they are; a group
  added here has no gshadow line, which only `grpck` and
  `newgrp`/`gpasswd` notice (supplementary groups come from `/etc/group`).
  A run cut short leaves `/etc` naming the old ids, so the next run walks
  again and finishes the job; after the writes the old ids are gone and
  there'd be nothing left to compare to. Another account holding the new
  uid moves to a free one (never the account's old uid either: files
  outside its home keep it) without chowning its files, as scanning the
  whole filesystem is what this verb avoids: they now belong to the
  remapped account, on the images this targets a default one nobody uses
  (`ubuntu` in `ubuntu:24.04`). An existing group with the new primary gid
  is used as is. Named volumes start root-owned unless the image has the
  path, so an empty root-owned mount point is claimed; one the image
  seeded with the old ids is walked like the home, since the home's walk
  stops at its device. Other volumes (a dind root, say) are never walked.
- Rejected: `usermod` (not on every image); a blind `chown -R` of the home
  (slow on big homes, and it would take over mounts); chowning the
  displaced account's files (a whole-filesystem scan); renumbering a group
  that holds the new gid (a system group like `dialout` or `staff` would
  orphan its files).
- Code: `identity::run`, `identity::remap_passwd`, `identity::chown_tree`,
  `identity::claim_volume`

## libc by hand

The helper calls the libc that std links anyway (musl, static) through its
own `extern "C"` declarations rather than a crate or an external tool:
`kill` for `run rm --force` and `session rm`, the `pty`, `termios` and
socket calls of sessions, and the user switch (`rpc_runs::switch_user`)
of runs and sessions started over RPC, command endpoints and
`phantom-write`, one `pre_exec` hook (`setgroups`, `setgid`, `setuid`, in
that order, each needing the privileges the next drops, each checked).
Between fork and exec only async-signal-safe calls run: the groups are
allocated before the fork and the hook only reads them. Terminal size is
polled every `SIZE_POLL` rather than taken from `SIGWINCH`. Mechanism:
[in-container](in-container.md#runs-over-rpc),
[sessions](in-container.md#sessions-devsbd-session-newattachlsrmprune).

- Why: the crate takes no dependencies
  ([dependency-free helper](#dependency-free-helper)). `CommandExt::uid` /
  `gid` make std call `setgroups(0)`, `CommandExt::groups` is unstable,
  and a hook runs after std's own id switch, so it couldn't add the groups
  back. `Termios` is opaque and larger than any platform's `struct
  termios` (60 bytes on Linux, 72 on macOS), because its layout differs
  between libcs and only `tcgetattr`, `cfmakeraw` and `tcsetattr` touch
  it. A `SIGWINCH` handler needs `sigaction`, whose struct layout differs
  per libc, plus a self-pipe to wake anything; polling is one ioctl.
- Rejected: `/bin/kill` (a minimal image may lack it, and its group syntax
  differs between procps, util-linux and busybox); `CommandExt::uid` /
  `gid` (drop the supplementary groups); a `SIGWINCH` handler (above).
- Code: `rpc_runs::switch_user`, `runs::signal_group`, `pty_session::sys`,
  `pty_session::sys::Termios`
