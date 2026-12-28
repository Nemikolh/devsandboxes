# Inside the container: daemon, boot, outbox, control, runs, sessions

What `devsbd` does once installed: the long-lived `devsbd daemon`, the boot
hook, and the verbs scripts and dispatchers call. Read when changing
helper-side behavior or debugging a sandbox from the inside.

Code: `devsbd/src/daemon.rs` (`run`, `take_over`, `hand_off`,
`Bridges::route`, `flush`, `control_exchange`, `control_follow`),
`devsbd/src/handoff.rs`, `devsbd/src/bridge.rs`,
`devsbd/src/boot.rs`, `devsbd/src/outbox.rs`, `devsbd/src/ctl.rs`,
`devsbd/src/runs.rs`, `devsbd/src/sessions.rs`, `devsbd/src/vscode.rs`,
`devsbd/src/json.rs`,
`devsbd/src/identity.rs`, `devsbd/src/userns.rs`, `devsbd/src/browser.rs`,
`devsbd/src/open.rs`, `devsbd/src/broker.rs`, `devsbd/src/proxy.rs`,
`devsbd/src/credential.rs`, `devsbd/src/gitcheck.rs`,
`devsbd/src/rpc_server.rs`, `devsbd/src/rpc_runs.rs`,
`devsbd/src/endpoint_server.rs`;
`src/devsbd/httpproxy.rs` (the proxy protocol, which the daemon's
[login listener](../credentials/host.md#the-listener) speaks too),
`src/devsbd/brokerfile.rs`, `src/devsbd/endpoint.rs`;
`src/commands/run/mod.rs` (`container_command`, `BOOT_HOOK_LABEL`).

## Files and sockets

| path | what |
|---|---|
| `/run/devsandbox/bin/devsbd` | the binary (symlinked as `/usr/local/bin/devsbd`) |
| `/run/devsandbox/bin/chrome`, `chromium`, `chromium-browser`, `google-chrome`, `google-chrome-stable` | symlinks to `devsbd`: the browser wrapper |
| `/run/devsandbox/bin/xdg-open`, `sensible-browser`, `x-www-browser`, `www-browser` | symlinks to `devsbd`: the opener |
| `/usr/local/bin/xdg-open` | symlink to `/run/devsandbox/bin/devsbd`, made only when nothing was there |
| `/run/devsandbox/devsbd.ctl` (0600) | bridges attach here (root only) |
| `/run/devsandbox/ssh-agent.sock` (0666) | agent socket for container processes |
| `/run/devsandbox/api.sock` (0666) | in-container clients: first byte `n` = outbox poke, `c` = control request |
| `/run/devsandbox/devsbd.pid` | flock + `<pid> <build hash> <broker digest>` |
| `/run/devsandbox/boot`, `boot.log` | boot file (host-written) and its commands' output |
| `/run/devsandbox/broker` (0644) | broker file (host-written): listeners, proxy ports, git hosts' phantoms and phantom files |
| `/etc/gitconfig.d/devsandbox` (0644) | git's settings under a git-host claim (host-written as root, included from `/etc/gitconfig`; [git](../credentials/git.md#the-system-copy)) |
| `/var/lib/devsandbox/outbox/` (1777) | queued notify/thread/open records |
| `/var/lib/devsandbox/runs/` (1777) | tracked runs |
| `/var/lib/devsandbox/sessions/` (1777) | interactive sessions; `<id>/sock` (0600) is a session's socket |

`/run` content is lost when an image mounts a tmpfs there; `/var/lib` sits in
the writable layer, so outbox, runs and sessions' records survive a restart, not a rebuild (a
session's processes don't: it reads `lost`).

## `devsbd daemon`

One active per container per build and broker file ([why](decisions.md#one-helper-daemon-per-container)),
started by the host (`exec -d -u root …
devsbd daemon` on install), by `devsbd boot`, or by a `devsbd bridge` that
finds no daemon listening. A second daemon of the same build exits 0 when
the running one read the broker file as it is now (the pidfile's digest,
`daemon::broker_digest`, `-` for none); one of a different build, or of the
same build finding the broker file changed since, takes the running one's
listening sockets over and leaves it a lame duck ([Takeover](#takeover)).
An owner holding the lock with no pidfile line yet is waited for up to
`TAKEOVER` (3 s), then judged the same way (it may be setting up a broker
file older than ours); one still silent is left alone. The lock is held
for the active daemon's lifetime and the kernel drops it with the
process, so a stale pidfile never blocks.

It sets umask 022 ([why](../decisions.md#exec-umask)), then binds
`devsbd.ctl`, `ssh-agent.sock` and `api.sock` (removing stale socket files
first), except those its predecessor handed over. Binding the agent socket fails in mount mode, where the
host agent is bind-mounted at that path; the daemon then serves no agent
streams and everything else as usual.

- **Bridges**: each `devsbd bridge` connection is a `Hello` then a mux; the
  daemon keeps a list, oldest first, and routes every new stream to the
  newest bridge whose host serves that channel. A short-lived bridge ending
  falls back to an older one. Keepalive drops a wedged bridge.
- **Agent clients**: each connection on `ssh-agent.sock` becomes an
  `Open(SSH_AGENT)` on the newest agent-capable bridge, held up to 1 s
  (`HOLD`) for one to appear; none → the connection closes (ssh sees a
  refusing agent).
- **`Connect`**: dials `host:port` inside the container for port forwards.
- **RPC**: each host-opened `Open(RPC)` stream gets a thread of its own
  (`rpc_server::accept`, behind the mux's `on_host_open` hook; host-opened
  channels other than `RPC` and `ENDPOINT` are refused): it reads the `call`, runs the method
  from `rpc_server::METHODS` and writes the reply records
  ([protocol.md](protocol.md#rpc)). A handler (`rpc_server::Handler`)
  writes its intermediate records (`stdout`, `event`) through
  `rpc_server::Out` as it goes and returns the last one, so a streaming
  method holds its one stream; `Out::gone` (the stream's peer shut both
  ways: a `Close`, or the bridge gone) stops a waiting one early; one that
  takes the caller's input records (`session.attach`) reads them from the
  stream `Out::take_input` hands it, once (`None` in-process or after the
  first take), and may write records to it from other threads as long as
  none still writes when it returns. Each stream's thread has a small
  stack, as it holds one record at a time on the heap. `rpc.methods` lists
  what this daemon offers as `name@version`, in table order; a method's
  `version` bumps when its params or reply change shape, and the host
  picks per container from that list. Methods flagged `needs_root`
  (acting as another user) are offered only when the daemon's euid is 0,
  since `devsbd boot` starts it as the container command's user; one not
  offered answers `unknown-method`. The daemon always advertises `caps::RPC`
  (`DAEMON_CAPS`).
- **Endpoints**: each host-opened `Open(ENDPOINT)` stream gets a thread of
  its own (`endpoint_server::accept`): it reads the host's request line
  (within 10 s) and checks it again ([protocol.md](protocol.md#endpoints)).
  A socket request `connect`s the socket as the daemon's user, answers `ok`
  or why not (`no such socket (<path>)`, `connection refused (<path>)`, …),
  then splices the stream and the socket until both directions end. A
  command request spawns the command (`endpoint_server::spawn`) in a
  process group of its own, as the request's `user` (the instance's
  `remote_user`, the identity plan's exec user `devsandbox exec` runs as,
  which may differ from the config's `remoteUser`:
  [identity](../instances/identity.md#the-plan); `rpc_runs::lookup` /
  `switch_user`, the groups `docker exec -u` would give), entering the
  request's `cwd` after the switch (`enter_after_switch`), so a dir that
  user can't enter refuses it as `docker exec -u` would. Without a `user` (the instance has no `remote_user`) it runs as
  the daemon's own user, root when `devsbd boot` started it as root, as
  `_REMOTE_USER` falls back to `root`. A daemon not running as root runs
  it only when that user is its own, else refuses (`the helper runs as uid
  <n>, not as `<user>``), as the broker's file writer does. Its env is the
  daemon's, then the request's `env` (`devsandbox exec`'s), then the
  user's `USER` and `LOGNAME` from passwd, and `HOME` from passwd unless
  the request set one (the instance's `home`), then `DEVSANDBOX_CALLER`
  (the request's `caller`), last so no other source overrides it; stdin
  and stdout are the stream, stderr a pipe drained on a thread of its
  own into its last `endpoint_server::TAIL` (2 KiB) bytes, so a chatty
  stderr never blocks the command, and read for at most
  `endpoint_server::EXIT_WAIT` past the kill, so a writer that left the
  group can't hold the stream. The answer is `ok` once it
  spawned, or why not (`no user `<name>` in this container`, `cannot run
  `<program>`: no such directory <cwd>`, `…: permission denied entering
  <cwd>`, `cannot run `<program>`: no such file or directory`, `…:
  permission denied`, …; the cwd's failures reach the parent as reserved
  errnos, `CWD_MISSING` / `CWD_DENIED`, since a `pre_exec` error is only
  an errno). The host's `Eof`
  closes the command's stdin, its stdout's EOF is the daemon's `Eof`,
  sent once the command exited or `endpoint_server::EXIT_WAIT` (500 ms)
  passed (a failure later than that goes untold): a command that exits
  nonzero or by a signal on its own (seen by `waitid` before the daemon's
  kill, `endpoint_server::failure_seen`) has
  that `Eof` carry `exited <code>: <tail>` or `killed by signal <n>:
  <tail>` (`endpoint_server::failure`: the tail trimmed, control
  characters escaped (`escape::escape_controls`), cut from the front to
  `endpoint::MAX_REASON` (1 KiB)), handed
  to the mux by the `tell` that `accept` gets (`Mux::set_eof_reason`),
  which the host logs ([bridges.md](bridges.md#host--container-requests)); a
  command that closes its stdin gets nothing more, the host's further bytes
  dropped. The stream ends when the command exits (seen by
  `waitid(WNOWAIT)`, so it stays unreaped and its group's id can't be
  reused before the kill), when the host is gone (a failed read, or a
  hang-up while stdout still flows), or when both directions are done,
  which gives the command `endpoint_server::GRACE` (3 s) to exit on its
  own first. Then its group gets `SIGTERM`, and `SIGKILL` once that grace
  passes with a member still alive (`/proc/<pid>/stat`, zombies aside);
  stdout's remaining bytes go to the host for at most that grace again,
  and the command is reaped. Writes to its stdin wait for room a tick at a
  time and stop at the kill, or when the host hangs up meanwhile (its
  input ends: stdin closes, then the usual grace and kill), and stdout
  stops once idle after it, so a process that left the group holding
  either pipe holds nothing. One open
  is one command and four threads beside its own, bounded by the
  bridge's host-opened stream cap like any endpoint. The daemon always
  advertises `caps::ENDPOINT` and `caps::ENDPOINT_COMMAND`.
- **Outbox flusher**: sends queued records oldest first, one `Open(NOTIFY)`
  each, deleting a file only after the host's `ok` and stopping at the first
  failure so order holds. Woken by a poke on `api.sock`, a bridge attaching
  or its `Caps` arriving, and every 30 s. A file it can't parse is renamed
  `*.bad` and left for a human, so it can't block the queue. The bridge is
  chosen per record, as the last one's may be gone. A file gone since the
  listing (`devsbd thread put` coalesced it) or before its delete is
  routine; one delivered but undeletable stops the flush rather than being
  resent forever. The record goes out with `Mux::send` then `Eof`, not
  through the socket pair that carries the reply: on a legacy stream a
  local EOF sends `Close`, which would drop the reply. The outbox dir is
  the installer's; the daemon, as root, makes a missing one, best-effort.
- **Control relay**: a `c` client on `api.sock` sends one encoded request
  and shuts its write side; the daemon relays it on `Open(CONTROL)` to the
  newest `CONTROL`-capable bridge and returns the host's response verbatim.
  Each API client has a thread of its own, so a silent one can't stall the
  others and a control request can take its time without holding up pokes
  or the flusher. No such bridge → `no-host` at once, with no hold (the
  script retries); no reply within `CONTROL_REPLY_TIMEOUT` (30 min: an
  `ensure` may build an image and create a worktree before it answers) or
  a dying bridge (the mux closes every stream, so the reply ends short) →
  `failed`. A request that doesn't decode takes this one-reply path, and
  the host answers `usage`. `events-follow` and `access-wait` are relayed
  as a stream, with no reply timeout or size cap, until either side closes
  or 90 s of silence (`FOLLOW_SILENCE`; the host's pings keep it alive).
- **Broker listeners** and **proxy ports**: set up once at start from the
  broker file ([below](#broker-listeners)).

Every accept loop (`handoff::incoming`) sleeps in `poll` on its listener,
nonblocking, and on the registry's stop pipe, and ends as soon as the
daemon turns lame duck, dropping its copy of the socket.

### Takeover

A daemon of another build, or of its build with another broker digest,
finding the pidfile locked connects to
`devsbd.ctl` and sends `Handoff` (`take_over`, `handoff::request`;
[protocol](protocol.md#daemon-takeover)). The running daemon answers with
every listening socket it registered (`handoff::hold`): `devsbd.ctl`,
`api.sock`, `ssh-agent.sock` when it bound it, and each broker listener
and proxy port by its TCP port (`Registry::serve_request`, `hand_off`).
Only a requester running as root or as the daemon's own user
(`SO_PEERCRED`) gets them; any other, or one asking once the daemon
handed off already, is refused, and the `Quit` it sends next is ignored.
The registry's lock is held from that check through the answer to the
stop, so two concurrent requesters can't both be answered, and the fd
numbers it lists are cleared with the stop, before any accept loop closes
them. A refused
requester (or one whose fallback `Quit` drew a refusal, or no answer and
no close within `TAKEOVER`) never competes
for the lock the lame duck frees: it waits up to `TAKEOVER` for the
pidfile to name a new owner, then exits 0 if that owner is its own build
and read the current broker file, or asks the new owner in turn (`take_over`, `ask`, at most
`MAX_REFUSALS`, 2, refusals). The one answered blocks on the lock
(`lock_within`) rather than polling it. A first-frame `Quit` is obeyed
only from root or the daemon's own user, like a `Handoff`. The
newcomer checks each is a listening socket bound where the manifest says
(`handoff::adopt`), confirms, and serves on them: the socket files are
never unlinked, so a connection queued on any of them is accepted by the
newcomer. The broker file it reads at start says what each port serves; a
port handed over that the file no longer names is closed, one it names
that wasn't handed over is bound. Both daemons accept on the shared
sockets until the old one has stopped, so a connection racing the
takeover reaches one of them, never neither.

Once confirmed, the old daemon stops accepting, releases the pidfile lock
(the newcomer waits up to `TAKEOVER`, 3 s, for it, then writes its own pid
and hash) and turns lame duck: it flushes no outbox, and every
`LAME_DUCK_TICK` (100 ms) it ends each bridge but those whose host drained
(`Caps(0)`) and still carries a stream (`kept_by_lame_duck`,
`Mux::open_streams`, `Bridges::shed`). An ended bridge's host attaches a
new one, which reaches the newcomer; a kept one's streams (a broker
connection's SSE, a push, an endpoint stream, a session attach over RPC)
run to their end. The old daemon exits when its last bridge is gone, or
when `LAME_DUCK_MAX` (10 min) passes, cutting what is left.

An old daemon that answers nothing within `HANDOFF_WAIT` (1 s; one from
before `Handoff` skips the unknown frame), an answer the newcomer can't
use (an fd missing, misnamed or not listening), or a failed fd pass (more
than `MAX_FDS`, a `sendmsg` error: the old daemon logs it and still reads
the next frame) is logged, and the newcomer sends `Quit` on that same
connection: the old daemon exits at once, and the newcomer binds every
socket afresh.

An outbox record the old daemon was sending at the takeover may be sent
again by the newcomer (it is deleted only after the host's `ok`). Thread
records are idempotent on the host (an identical `put` changes nothing, a
`send` with a known id edits in place); a plain notify record or an
`open` is delivered twice.

Sessions and runs aren't the daemon's: each has its own supervisor
process, and their dirs under `/var/lib/devsandbox` are read and written
by whichever daemon serves a call, so a `session new` or `attach` after
the takeover reaches the newcomer (over the new bridge, or by `devsbd
session` directly), and a session attached through the old daemon's kept
bridge stays attached until that stream ends.

## Broker listeners

The credential broker's container side. The host writes the broker file
(`brokerfile::PATH`, format: [protocol](protocol.md#the-broker-file):
`listen`, `proxy-listen`, `proxy-fallback`, `credential` and `file`
lines, plus the container's own proxy env as `proxy` lines) with
`devsbd::sync_broker`, atomically, from the instance's claims and
intercept side, package cache hosts included
(`credentials::instance::broker_spec`): at `run` between the install and
the daemon's first start (`devsbd::prepare`), and before every daemon
start `devsbd::ensure_recorded` makes (`start`, a bridge's heal, a
forward's resolve); every daemon start reads it under the pidfile lock
(`daemon::take_over`, then `broker::start`), and the host's daemon start
replaces a running daemon that read another one, so a changed broker file
applies at the next `ensure_recorded` and an unchanged one changes nothing.
No file: nothing to do. A file that doesn't parse is logged and ignored.

- **Phantom files** first, each written by `devsbd phantom-write <path>
  <phantom>` (`broker::write_main`, content on stdin) run from
  `/proc/self/exe` (the running binary, even if an install replaced the
  file since) as the file's owner (resolved against the container's
  passwd now, so an identity remap is followed), so a link the user
  planted can't steer a root write. It writes only where nothing is or
  where a regular file already holds that phantom (`broker::replaceable`):
  a file the user or the image put there, a link or a dir is left alone
  and logged. Missing parent dirs are made as the owner; the file goes
  through a temp file and a rename, mode 0600. A daemon that isn't root
  writes only its own user's files.
- **Listeners**: each `listen` binds `127.0.0.1:<port>` (a failure is
  logged and skips that port). Each connection gets a thread: it waits up
  to `HOLD` (1 s) for a bridge whose host serves `HTTP_PROXY`, like agent
  clients, or up to `GAP_HOLD` (5 s) while an attached bridge's host
  served it and no longer does (a draining host's `Caps(0)`, its successor
  not attached yet: `Bridges::route_held`, `daemon::in_gap`), then becomes
  an `Open(HTTP_PROXY)` on it with the listener's
  `ProxyHeader` (`base-url <upstream> <port>`) as the stream's first bytes
  (`broker::open`, over `Mux::open_flow`), the client's bytes relayed
  after it, flow-controlled, once the host sends `Accept`. A host refusing
  busy (`proto::REFUSED_BUSY`: its capacity, or a draining host's late
  open) is retried on a new stream id on the bridge routed again,
  backing off 25 ms doubling to 250 ms (`BUSY_BACKOFF`,
  `MAX_BUSY_BACKOFF`), for up to `BUSY_WAIT` (5 s). No such bridge → a
  fixed `503 Service Unavailable` (`broker::NO_HOST_BODY`); any other
  refusal, no answer within `ACCEPT_TIMEOUT` (10 s), or still busy after
  `BUSY_WAIT` →
  a `503` whose body says which (`broker::refused_body`). A `503` is valid
  for a request and a `CONNECT` alike; `broker::respond` drains the
  client's unread bytes for up to `REFUSE_LINGER` (500 ms) before the
  close, as unread bytes would make the kernel reset the connection and
  discard the answer.
  The one `listen <port> lfs` line (an instance whose claim pins `lfs`)
  is the LFS transfers' listener, served the same way with `lfs <port>`
  as its header: the broker maps each request's path to a transfer it
  handed out ([git](../credentials/git.md#lfs)).
- **Proxy ports** ([below](#proxy-ports)): each `proxy-listen` line, with
  its `proxy-fallback` line if any.
- `credential` lines aren't the daemon's: `devsbd credential` reads them
  ([below](#devsbd-credential-getstoreerase)).

### Proxy ports

The `HTTPS_PROXY` the container's tools use (intercept mode,
`devsbd/src/proxy.rs`). Each `proxy-listen <port> <host>…` line binds
`127.0.0.1:<port>` with its own set of bound hosts: the shared proxy port
and git's own, whose set holds the hosts a claim's `git` field names and
which only git's URL-scoped `http.proxy` points at
([git](../credentials/git.md#gits-proxy-port)). A `proxy-fallback <port>
<host>…` line names, of that port's bound hosts, the ones dialed instead
of refused when no bridge takes them or the host doesn't accept the
stream (`ProxyPort::fallback`): the package cache's hosts ([package cache](../daemon/package-cache.md#wiring)), so a
missing daemon leaves an install uncached rather than broken; a claim's
host is never dialed past its broker. Each connection gets a
thread that reads the request head (`proxy::read_head`: one byte at a
time, so what follows stays in the socket; at most `MAX_HEAD`, 8 KiB,
within `HEAD_TIMEOUT`, 10 s) and parses it strictly
(`proxy::parse_request`: ASCII, CRLF, `HTTP/1.0|1.1`, token header names,
no folded lines). The target's host is case-folded and one trailing dot
dropped before matching; IPv6 literals keep their brackets.

| request | answer |
|---|---|
| `CONNECT <bound host>:443` | after a bridge serving `HTTP_PROXY` is found (`HOLD`, as listeners): `Open(HTTP_PROXY)` with `ProxyHeader::Intercept { host, port }` first (`broker::open`, busy retried as listeners); on the host's `Accept`, `200 Connection Established` and the client's bytes after it; no bridge, a refusal, no answer, or still busy → `503` saying why, or for a fallback host the direct dial of the next row |
| `CONNECT <other host or port>` | dialed from the container (its resolver, each address with a 10 s connect timeout), or through the container's proxy with `CONNECT` (and `Proxy-Authorization: Basic` from its userinfo); `200` and a byte relay; any failure, or the proxy answering non-2xx → `502` |
| `<METHOD> http://host[:port]/…` | never to the broker (bound upstreams are https): dialed as above with the target rewritten to origin-form, or sent to the container's proxy as is; `Proxy-*` and `Keep-Alive` dropped, the container proxy's credentials added, and `Connection: close` unless the client asks to upgrade (the relay carries one destination, so a kept-alive client's next request must come on a new connection); dial failure → `502` |
| anything else (origin-form, `https://` targets, malformed, oversize) | `400` and close |

The `200` to a bound `CONNECT` goes out once the host accepted the stream
(`Mux::open_flow` writes it before relaying), so a refused stream still
gets an HTTP answer and the `200` precedes anything the broker sends.
After the head, a connection is a byte relay with no idle timeout: git transfers and SSE streams sit quiet for minutes;
half-closes are passed on.

The container's proxy is the broker file's `proxy` entries
(`proxy::Upstreams::from_env`): `https_proxy`, `HTTPS_PROXY`,
`all_proxy`, `ALL_PROXY` for `CONNECT` targets, the `http_proxy`
family for `http://` requests, the first non-empty in that order, as curl
reads them (lowercase beats uppercase, an empty value is unset, a name set
twice takes the later);
`no_proxy` / `NO_PROXY` exempts `*`, a domain and its subdomains (a
leading `.` or `*.` optional), an IP, or a CIDR (IP literals only), each
optionally `:port`. Only `http://` proxies (port 80 by default, as Go,
Node and Python read it); another
scheme is logged at start and gets each dial it would carry a `502`,
never a direct dial past it. Errors never echo the proxy URL (it may hold
a password).

## `devsbd bridge`

Run by the host over `exec -i`. Connects to `devsbd.ctl` (spawning a daemon
once if nothing listens: the self-heal for containers restarted outside
devsandbox), handshakes with the daemon, then with the host, then copies bytes
both ways. Exits `MISMATCH_EXIT` (3) when the daemon speaks another protocol
version. Details: [protocol.md](protocol.md#transport-path).

## `devsbd boot`

The container command is `sh -c '[ -x <BIN> ] && <BIN> boot & exec sleep
infinity'` (containers created with it carry the label
`devsandbox.boot_hook=1`; on first create the helper isn't installed yet, so
the hook is a no-op). On every container start, the runtime's own restarts
and the host's `start` alike, `boot` starts a detached daemon (its stderr
appended to `boot.log`), then, if `/run/devsandbox/boot` exists, runs
its `cmd`s in order (`cwd`, `env`, and `user` when running as root), stopping
at the first failure like the host's lifecycle chain, appending output to
`boot.log`. The `cmd`s are every feature's `postStartCommand` in install
order, then the sandbox's (`devsbd::boot_spec`). The host writes the boot
file only for `autostart = "runtime"` on a backend with restart policies
and at least one `postStartCommand` ([bridges.md](bridges.md#boot-hook-host-role)).
On a host's `start` the hook's daemon reads the broker file before the host
rewrites it; the daemon `start` then starts replaces it when that file
changed ([`devsbd daemon`](#devsbd-daemon)).
In that mode `start` leaves `postStartCommand` to the hook; a container
without the label (created before it) gets it from the host, with a warning
to `rebuild --force`.

## Outbox: `devsbd notify`, `devsbd thread put|send|withdraw|rm`

Queue a record (format: [protocol.md](protocol.md#notify)) as one file in
the outbox, named `<secs>-<nanos>-<pid>` so name order is queue order, then
poke the daemon. Works with no host attached: records wait. A record is
written to a dot-prefixed temp file (skipped by the flusher's listing)
and renamed into place. The outbox is world-writable and sticky, as
`notify` runs as the sandbox user and only root can create it under
`/var/lib` (the installer and the daemon do); the helper's chmod of it is
best-effort, as a non-root user fails it on a root-owned dir that is
already right.

`notify`'s flags are recognized anywhere before `--`, so `notify "done"
--level warn` doesn't fold the flag into the message. `thread put` and
`thread send` take JSON (`--json` or stdin), verbatim even with a leading
`-`; `json.rs` syntax-checks it and extracts `key` / `thread` + `id`,
nothing more ([why](protocol.md#notify)). The check is strict RFC 8259:
numbers as its §6 has them (no leading `+` or zeros, no bare `.5`, no
`1.`, no hex), no unescaped control characters, a lone surrogate escape
refused rather than turned into U+FFFD, nesting at most `json::MAX_DEPTH`.
A message is held to `notify::MAX_SEND_BODY`, so it always fits a record
with room to spare; the host checks it again.

Thread records coalesce with queued ones they supersede
(`Message::supersedes`: a newer put of the same key, an rm over that
key's put/send/withdraw, a send/withdraw over the same `(thread, id)`).
A put carries the whole header and a send the whole
message, so only the newest matters, and a dispatcher re-asserting every
pass with no dashboard open doesn't pile up files. A put never replaces a
queued rm: rm then put is a fresh thread with an empty feed, not the old
one re-headed. Plain notify records are a log and, like opens, are never
dropped, even keyed (two opens are two tabs); a file that can't be read or
parsed is never coalesced, as guessing could drop an unrelated record.
`thread ls` is a control request instead (below).

The new record takes the oldest replaced one's position, not the tail's:
the host inserts a new message at the end of the feed when it first sees
it, so moving `send a` behind a later `send b` would swap them in the
feed, and moving a put behind the sends that need its thread would get
them rejected. Its name is the replaced one's base with the next counter,
`<base>+<n:06>`, which sorts right after it and before any other record
(`+` sorts below the digits every other name continues with). Racing the
flusher is harmless: the new file is in place before the old one goes,
the flusher skips a file that vanished before it could read it and
tolerates one vanishing after the host's `ok`, and the worst case is the
host applying the older record, then the newer one.

## Control verbs (`ctl.rs`)

`ensure`, `ls`, `branches`, `stop`, `rm`, `done`, `exec`, `run
ls|logs|wait|rm|prune <key>`, `events [--wait|--follow] [--thread]`,
`events ack`, `thread ls [--feed]`, `access wait <request> [--timeout
SECS]`: each builds one `control::Request`, sends it over `api.sock`,
prints the body, and exits with the status's code (0 ok, 1 failed, 2
usage, 75 no host, 77 denied). Child ops need the sandbox to declare
`dispatcher`, thread/event ops `inbox = true`; the host decides
(`src/commands/dispatch.rs`, via [bridges.md](bridges.md)). `access wait`
needs neither: it waits for the answer to one of this instance's
permission requests
([broker](../credentials/broker.md#permission-requests)), the id a `403`
`pending` refusal names, and prints it: `once`, `instance` or `always`
exit 0 (retry the call), `deny` 3, `pending` 4 (the timeout, at most and
by default 300 s, passed), `unknown` 5 (no such request for this
instance, or it expired).

Each verb is the op of the same name, a space made `-` (`run ls` is
`run-ls`, `events ack` `events-ack`). Flags take `--flag value` or
`--flag=value`; the host validates the rest (key charset, authorization).
`--wait` and `access wait --timeout` are capped at `control::MAX_WAIT`, as
the host caps them, so a longer one waits the most the host would instead
of failing.

Long operations loop over short requests rather than holding one stream:
`exec` without `--detach` and `run logs --follow` poll in 5 s steps,
`run wait` in 60 s steps. The step (`ctl::FOLLOW_WAIT`) bounds how long
each host round trip holds a bridge thread and a `docker exec`, and how
late output arriving mid-wait shows; the host caps `run wait`'s
(`WAIT_STEP`) too. `events --follow` is the exception, one held-open
`events-follow` stream copied to stdout, and so is `access wait`, one
`access-wait` stream read past its pings to its one response
(`ctl::relay_wait`). A followed or waited stream that ends without its
terminator (the bridge dropped, the daemon died, or silence past
`control::FOLLOW_SILENCE`, as the host pings) exits 75: reconnect.

## Runs: `devsbd run start|ls|logs|wait|rm|prune`

Tracked commands in this container, one dir per run under
`/var/lib/devsandbox/runs/<id>/` (`argv`, `out.log`, `meta`). `start`
spawns a detached `devsbd run supervise <id>` (std has no `fork`, and the
helper takes no libc crate), which
runs the command in its own process group and records `ended` + `exit` or
`signal`. States: `running`, `exited N`, `killed N`, `lost` (supervisor gone
without an end, e.g. container restart). Runs stay until `rm`/`prune`.

`runs::is_local` routes: with a child `<key>` positional (`run ls <key>`,
`run logs <key> <id>`, …) the verb is a control request to the host, which
calls the child's daemon's `run.*` method, or execs the same `devsbd run …`
inside the child as its remote user where that daemon doesn't offer it
(`dispatch` `exec`/`run-*` ops,
[dispatchers](../automations/dispatchers.md#ops)); without one it acts on
this container. `is_local` decides by positional count: `ls` and `prune`
take none here and a `<key>` remotely, `logs`/`wait`/`rm` take `<id>` here
and `<key> <id>` remotely, `start`/`supervise` exist only here.

### Run records

The format, its caps and its states are `src/devsbd/records.rs`, shared with
devsandbox, which keeps the same records for
[an instance with no container](../instances/lifecycle.md#what-still-runs).
What is a container's own (the root, `/proc` to tell who a supervisor is)
is `runs::Container`, its `records::Place`.

A run's dir (`runs::DIR`, id: `control::valid_run_id`, starting with the
start time) holds:

- `argv`: the command, one `arg <escaped>` line per word
  ([`escape`](protocol.md#escape));
- `out.log`: its stdout + stderr, appended as written;
- `meta`: `started <unix>`, `supervisor <pid>`, `pid <pid>` + `pgid
  <pgid>`, and at the end `ended <unix>` + `exit <code>` or `signal <n>`
  (one write, so both or neither). `start` and the supervisor append to it
  with one `write` per line on an `O_APPEND` file, so lines never
  interleave mid-line, but their order isn't fixed; only `\n`-terminated
  lines count (a torn last line is ignored), and unknown keys are skipped,
  as a newer helper may add some.

`DIR` sits next to the notify outbox in the writable layer, so runs
survive a restart (not a rebuild), and is world-writable and sticky like
the outbox (`INSTALL_SCRIPT`): runs start as the sandbox user. As anyone
in the container can fill it and the host reads `ls` often, `ls` lists
only the newest `MAX_LS_RUNS` (50), picked by name before anything is
read, and skips an unreadable run or an entry that isn't a real dir
(never a symlink to one); an argv is cut at `MAX_LS_ARGV_CHARS` so a run
stays one line. `argv` and `meta` are read capped, and a bigger file or
anything not a regular file (a planted FIFO, a link) makes the run
unreadable rather than parsed from a cut-off prefix. `MAX_CHUNK` keeps a
`run-logs` response (up to 3x after U+FFFD replacement) under
`control::MAX_RESPONSE`.

`start` exits right after spawning its supervisor (so it needs no
reaping) and records it; a bad `cwd` fails there, before anything runs.
The supervisor runs the command with stdin null, output to `out.log`, cwd
and env inherited from `start`, as the leader of a new process group (what
`rm --force` kills: the command and whatever it forks, while the
supervisor survives to record the end); a command that can't be spawned
ends at once with exit 127, its error in the log, as a shell would. The
supervisor is identified by its pid *and* its cmdline naming the id, since
pids restart from 1 with the container; a zombie's cmdline is empty, so a
finished unreaped supervisor doesn't count as alive. A run with neither
`supervisor` nor `ended` is still starting for `STARTING_GRACE` (10 s),
then `lost`; a `lost` verdict is re-read once before it stands, as the
supervisor may have written `ended` and exited between the read and the
liveness check, or be mid-exec (spawn returns before exec sets up its
cmdline).

`rm` refuses a running run unless `--force`, which kills its group first
and waits `KILL_WAIT` (5 s) for the end to be recorded, so the supervisor
isn't writing into the dir as it's deleted, and one whose `meta` can't be
read, which `--force` deletes as is; `remove_dir_all` never follows
symlinks, not even a dir swapped for one in between. `meta` is written by
the run's user, so its numbers alone don't pick what gets killed:
`runs::kill_target` checks them against the live process table (the
command's group while its leader is still the supervisor's child leading
it; for a supervisor that never spawned, the supervisor's own group), and
never a group of 0 or 1 (`kill(-1)` would signal everything we may).
`/proc/<pid>/stat` fields are counted from the last `)`, as comm may hold
spaces or `)`. `prune` deletes ended and `lost` runs but the newest
`keep`; running and unreadable ones stay, and one that can't be deleted
(another user's, in the sticky dir) doesn't stop the rest but makes the
result an error naming it.

### Runs over RPC

The daemon serves the same operations as RPC methods (`rpc_runs.rs`, over
the `runs.rs` functions), answering what the CLI prints as JSON:

| method | params | records |
|---|---|---|
| `run.start` | `argv`, `cwd?`, `env?`, `user?` | `result {id}` |
| `run.ls` | — | `result {runs: [line…]}`, `run ls`' lines |
| `run.logs` | `id`, `offset?`, `follow?` | `stdout`…, `result {offset[, state]}` |
| `run.wait` | `id`, `timeout?` (s, default 60) | `event {state}` while running, `result {state}` |
| `run.rm` | `id`, `force?` | `result {}` |
| `run.prune` | `keep?` | `result {removed}` |

A failure is `error failed` with the CLI's message, bad params
`bad-request`. `run.logs` without `follow` is one chunk (`MAX_CHUNK`) from
`offset`; with it, one held stream of chunks until the run ended and its
log is drained, then its end state. `run.wait` holds its stream until the
run isn't running or the timeout passes (`running` then). Both poll the
runs dir inside the container, never across the host.

Who they act as: `run.start` runs the command as `user` (what `exec -u`
gives the exec path): the fresh run dir and its files are `lchown`ed to
that user (`rpc_runs::hand_over`), then the supervisor is spawned with its
uid/gid, its supplementary groups from `/etc/group`
(`boot::supplementary_groups`, set in a `pre_exec` hook:
`rpc_runs::switch_user`; so a run needing, say, the `docker` group's
socket works on both paths) and `HOME` (+ `USER`) from passwd, over the
daemon's env plus `env`; the daemon reaps it (`rpc_runs::reap`). `run.rm`
and `run.prune` delete the user's dirs in the sticky runs dir (and kill its
groups), which a daemon running as someone else can't. Those three are
`needs_root`: a daemon `devsbd boot` started as the container user doesn't
offer them, and the host execs them as the user instead. `run.ls`,
`run.logs` and `run.wait` only read, and are offered by every daemon.

## Sessions: `devsbd session new|attach|ls|rm|prune`

Interactive commands that outlive their client, dtach's shape. The verbs are
`devsbd/src/sessions.rs`; the supervisor, the wire and the client
(`Supervisor`, `terminal`, `relay`, `join_end`, `Record`, `Modes`) are
`src/devsbd/pty_session.rs`, shared with devsandbox, which uses them for
[sessions on the host](../instances/lifecycle.md#sessions-on-the-host). One dir per session under
`/var/lib/devsandbox/sessions/<id>/`: `argv` and `meta` in the runs format
(the bookkeeping is `records.rs`'s, over this root), `sock` (0600) while the
command runs, `client` while a client is attached. The id is the caller's
(`control::valid_run_id` rules). The sessions dir sits next to the runs
dir for the same reasons ([Run records](#run-records)) and apart from it,
so `run ls` (dispatchers) never lists sessions.

The host starts them: `devsandbox exec` on an instance with the helper runs
every tty exec as `<runtime> exec -it … <container> /run/devsandbox/bin/devsbd
session new --id <id> -- <cmd>...` (`commands::exec::session_for`,
`session_new_command`), with a fresh id (`mint_session_id`) or
`--session`'s; the runtime exec's `-w`/`-u`/`-e` give the supervisor the
cwd and env the command gets, so `new` needs no `--cwd`. `exec --attach
[<id>]` runs `session attach`, `exec --sessions` `session ls`, `exec
--end <id>` `session rm <id>` (`commands::exec::session_argv`, as the
instance's user, without `-i`/`-t`). A caller
that runs no CLI in the container (the serve daemon, for a fleet control plane)
attaches over RPC instead ([Sessions over RPC](#sessions-over-rpc)), the
daemon then being the session's client.

- `new --id <id> [--cwd DIR] -- <cmd>...` (`create_with`) creates the dir
  and spawns a detached `devsbd session supervise <id>` (its own session,
  null stdio, in `DIR` with the caller's env), then attaches; an id that
  already exists attaches instead. `attach <id>` only attaches. Before it
  creates the dir, `new` quietly prunes (`prune_settled`, over
  `records::prune_ended_before`; errors ignored, as the caller's user, so
  other users' dirs stay): every `lost` session, and every ended one
  whose `ended` is more than `ENDED_GRACE` (5 min) old. Recently ended
  ones stay so an attach still gets their code: the ssh reconnect loop
  (`serve::machines::cli` `Reconnect`) re-dials after an outage and reads
  the end of a program that exited meanwhile. Nothing else prunes on its
  own (not the daemon, `boot` or `ls`). `meta`'s first line is `proto
  <N>`, the session wire's `WIRE_VERSION`.
- The supervisor (`supervise`) binds `sock`, opens a pty (`open_pty`,
  libc through `extern "C"`, per-OS ioctl numbers in `pty_session::sys`),
  waits for its creator, and runs the command on it as a session leader
  with the pty as its controlling terminal, so its pid is its pgid. The
  wait (`Supervisor::await_creator`) is why the creator sees the program's
  first output: output with no client is dropped, so a program spawned
  before the creator connected would lose what it prints first (all of it,
  for a quick `echo`). It serves connections as later and spawns once a
  client's `hello` matched and its first `size` came (the client sends
  both in one write; `SIZE_WAIT`, 50 ms, for one that sends none), that
  size applied first so the program starts at it; input sent meanwhile
  waits for the program. With no `hello` within `CREATOR_WAIT` (10 s, the
  creator's own patience in `connect`: it died between creating and
  dialing) the command is spawned anyway. Until then the session is
  running by its supervisor (`meta` has `supervisor`, no `pid`): `ls`
  lists it, an attach connects, `rm` signals the supervisor's group
  (`runs::kill_target`). One `poll` loop over
  non-blocking fds (`Supervisor::relay`): the pty is always read, its
  output queued for the client up to `OUT_CAP` and dropped past it or with
  no client, so neither the program nor the supervisor ever waits on a
  client. Client input queued for the pty is bounded by `INPUT_CAP`: past
  it the supervisor stops reading the client until the program takes some,
  backpressure on the client, never a block in the supervisor. Queued
  frames stay whole, so dropping queued output never cuts a frame the
  client has half-read. `sock` is 0600 from the start (umask around the
  bind, while the supervisor is single-threaded). A command that can't be
  spawned waits `FAILED_WAIT` for a client to collect the error. One
  client at a time: an accepted connection waits as `Pending` (polled,
  non-blocking) for its first record, a `hello`; a matching one takes over
  (`Supervisor::take_over`: the previous client gets `detached`, the new
  one the supervisor's `hello`, written to a blocking, bounded socket off
  the supervisor thread, as a non-blocking write into a full buffer would
  lose `detached`). A `hello` of another version gets the supervisor's
  `hello` back and is closed, any other first record is closed, and so is
  a connection with no `hello` after `HELLO_WAIT` (2 s); none of them
  displaces the attached client (`hello_verdict`,
  `Supervisor::serve_pending`). Once the program runs, a client's first
  size is applied one row off, held `NUDGE_HOLD` (100 ms), then applied as
  is (`held_size`, released by the relay loop), so the program gets
  `SIGWINCH` and redraws (there is no output log). Applying both at once
  would not do: a shell reads the size when it handles the signal, finds
  it unchanged and skips the redraw. A redraw doesn't repeat the DEC
  private modes the program set once, so the supervisor tracks the ones a
  terminal needs back
  (`Modes`, `REPLAYED_MODES`: alternate screen, mouse tracking and
  encodings, focus events, bracketed paste, application cursor) across
  all pty output, client or not, and `take_over` sends those still on as
  the new client's first `data` record. When the command exits, the
  supervisor forwards what it left in the pty for a bounded time (a
  background process still writing there can't keep it), then ends in
  order: `sock` removed (no new attach), `ended` + `exit` / `signal`
  appended to `meta`, and only then `exit` sent to the client and the
  listener closed, so a client that loses the race reads `ended` from
  `meta`.
- The client (`terminal`, `relay`) puts its stdin terminal raw (restored on
  return and by a panic hook, as the helper's profile aborts on panic so
  `Drop` wouldn't run; a client killed by a signal leaves it raw, which
  only happens when its terminal is going away anyway), sends its size at
  once and whenever a `SIZE_POLL` check sees it change, relays bytes both
  ways, and exits with the command's code (`128 + n` for signal `n`).
  Without a terminal on stdin it relays plain bytes and sends no size. An ended session's attach
  exits at once with its recorded code; an unknown or `lost` one, or a
  connection that ends without a record, exits `NO_SESSION_EXIT` (250);
  one taken over exits `DETACHED_EXIT` (251). A session started by another
  devsbd (a supervisor keeps its binary while a newer helper is
  installed) exits `VERSION_EXIT` (252) without displacing anyone: `join`
  reads `meta` before dialing and refuses a `proto` other than its own, or
  none, and a supervisor `hello` of another version ends the relay the
  same way. Each with a note on stderr.
  A terminal nobody reads (ssh gone, the runtime keeping the exec's pty)
  never stops the client: `relay` writes output on a thread of its own,
  fed through a queue of `OUT_QUEUE` records (the supervisor's `OUT_CAP` in
  16 KiB reads) that drops output when full, so the socket reader
  (`read_records`) still gets `detached` or `exit`; the thread is owned,
  not borrowed, as it may never return.
  At the end, queued output and then the note each get `TERMINAL_WAIT`,
  and `main` exits with the code (`std::process::exit`), ending a writer
  still stuck on that terminal.
- Socket records (`Record`): `u8 tag | u32 len | payload`; `hello` (`u8`
  `WIRE_VERSION`, each end's first record, its encoding fixed across
  versions), `size` (`u16 cols, u16 rows`) and `data` from the client,
  `data`, `exit` (`i32`) and `detached` from the supervisor. Only the
  helper speaks it, and `WIRE_VERSION` is bumped on any change to the
  records. A bad length (over `pty_session::MAX_PAYLOAD`, 64 KiB), an
  unknown tag or a wrong-size payload drops the peer, so a bad peer can't
  make a reader buffer without bound.
- `ls`: `<id> <state> <attached|detached|-> <started, UTC> <argv…>`, the
  newest `records::MAX_LS_RUNS`, states as in `run ls`. `attached` means a
  client is connected, not that anyone watches it: the client a runtime
  leaves behind after its exec's terminal went (docker keeps the exec
  running) stays connected, and nothing in the container can tell (its
  stdin gets no EOF and no signal) until the next attach displaces it.
  So an attach without an id (`commands::exec::attach_candidates`) takes
  the one detached session, else the one running one, else offers them
  all, detached first. `rm <id>`: a running
  session's command group gets SIGHUP, then SIGKILL after `HUP_WAIT`
  (verified with `runs::kill_target`), the supervisor records the end, the
  dir is deleted; an unknown id exits `NO_SESSION_EXIT` (`rm_code`), which
  `exec --end` reports as no such session (`commands::exec::ended`), any
  other failure `EXIT_FAILED`. `prune [--keep N]` (`runs::prune`, as `run prune`):
  deletes every ended or `lost` session but the newest `N` (default 0),
  never a running one, and prints `removed <n>`.

A session ends three ways: its program exits; `session rm` ends it,
reached from the host by `devsandbox exec <instance> --end <id>`, the
API's `sessions.rm` (`session.rm` over RPC) and the dashboard's `K` on a
session row; or its container stops (its processes go, `ls` then reads it
`lost`). Nothing ends one for being idle
([why](decisions.md#exec-sessions)). An abandoned one shows instead, in
`exec --sessions`, the dashboard's session rows and `instances.procs`'
count.

### Sessions over RPC

The daemon serves sessions as RPC methods (`rpc_sessions.rs`, over
`sessions.rs`' `create_with`, `join_end`, `ls`, `rm`):

| method | params | records |
|---|---|---|
| `session.attach` | `id`, `create?` `{argv, cwd?, env?, user?}` | → `stdin`, `stdin-eof`, `resize`; ← `stdout`…, then `exit` or `error` |
| `session.ls` | — | `result {sessions: [line…]}`, `session ls`' lines |
| `session.rm` | `id` | `result {}` |

`session.attach` with `create` is `session new --id <id>`: the dir is
created (after the same quiet prune) and `lchown`ed to `user`
(`rpc_runs::hand_over`), and the supervisor started as them exactly as
`run.start`'s (`rpc_runs::switch_user`, `HOME`/`USER`, the daemon's env plus
`env`, `cwd`), so the session, its dir and its `sock` are the user's; the
daemon reaps the supervisor. An id that is already a session attaches to
it. Without `create`, attach only. The daemon is then a client like any
other (`pty_session::join_end`, without `terminal`'s raw mode): `meta`'s
`proto` and the `hello` are checked, and a later attach (CLI or RPC) takes
over. The stream's `stdin` records go through a pipe into the relay's
input, `stdin-eof` closes it, `resize` sets what the relay's size fn
answers (sent on the next `SIZE_POLL` check; when this attach created the
session, its first size read waits up to `FIRST_SIZE_WAIT` for the first
`resize`, so the program starts at the caller's size; a caller that sends
none costs this once), the session's output comes back as `stdout`
records (`rpc_sessions::Stdout`, whose `close`, before the last record,
waits out a write in progress and drops later ones, so no `stdout` lands
after it). `signal` and any other record are ignored (a session's program
gets signals from its terminal, as input bytes).

The end (`pty_session::End`, kept apart from exit codes so a program's own
250 stays an exit): `exit <code>` (`128 + n` for signal `n`; an ended
session's at once), else `error` `no-session` (unknown, `lost`, or the
connection gone without an end), `detached` (taken over) or `version`
(another session wire), the CLI's note as `message`. A caller that hangs up
(`Close`, or the bridge gone; its `Eof` alone is not one, watched every
`HANGUP_POLL` once its input ended) has the daemon shut the session socket
(`Link`, whichever of connect and hang-up comes second), so the relay ends
as a lost connection: the supervisor drops its client and the session runs
on for a later attach. All three methods are `needs_root` (they act as, or on, another
user's session); a daemon started as the container user doesn't offer
them.

## `devsbd identity apply`

`devsbd identity apply <user> [--remap UID:GID | --expect UID:GID |
--root-home] [--socket-gid GID] [--volume PATH]...` (`identity::run`) fits
the adopted account to the identity plan, as root, once per container; the
edits live in the container layer and a repeat run changes nothing. `<user>`
is an account name, else a uid. At most one mode:

- none: ids kept;
- `--remap UID:GID`: the account moves to those ids (`remap_passwd`,
  `remap_group`). `/etc/passwd` and `/etc/group` are rewritten directly, no
  `usermod`. Another account holding the uid moves to the lowest free uid
  from 1000 (not the account's old one); its files keep their numeric owner.
  A group that already has the gid becomes the account's primary group as
  is, else the account's own group is renumbered, else one is added. uid 0,
  or an account that is uid 0, is refused. `/etc/shadow` and
  `/etc/gshadow` are name-keyed and nothing is renamed, so they're left alone;
- `--expect UID:GID`: ids kept, a warning on stderr when the account's real
  ids differ (keep-id: workspace files would be owned by a subuid);
- `--root-home`: ids kept, the home goes to `0:0` (rootless docker: root is
  the host user).

The home (from `/etc/passwd`) is walked (`chown_tree`, per entry `step`):
only entries owned by the account's old uid change owner, their group too
when it's the old gid; symlinks are `lchown`ed, never followed; an entry on
another device than the home (a bind mount or volume) is skipped and not
entered. The walk runs before the `/etc` writes, so a run cut short is
finished by the next. `--socket-gid` puts the account in the group with that
gid, adding `docker` (or `docker-<gid>` when the name is taken) if none has
it (`add_member`). `--volume PATH` hands a root-owned, empty mount point to
the account (`claim_volume`); one the account's old uid owns (the image
seeded it from a path the account had) is walked as the home is, from the
volume's own device, when the account's ids move; a missing one is a
warning. `/etc` files are
replaced by a temp file renamed over them, keeping mode and owner
(`write_replacing`), and only when their content changes.

Stdout is one line, `home=<path>`, the account's home. Exit 0 on success
(warnings on stderr), 1 with `devsbd: identity: <why>` on stderr when it
fails (no such account, a refused remap, an I/O error), 2 on a usage error.

## `devsbd userns check [--as-root]`

`devsbd userns check` (`userns::run`) tells whether a process here can
create the namespaces Chromium's sandbox needs, under the container's real
seccomp profile, user and AppArmor. It runs in a forked child, so the
caller's namespaces stay as they are, and follows Chrome's zygote:
`enter_userns` (`unshare(CLONE_NEWUSER)`, `deny` to `/proc/self/setgroups`,
one-line `uid_map`/`gid_map` mapping the current euid/egid to themselves),
then a raw `clone(CLONE_NEWPID|SIGCHLD)` whose child exits 0. The `clone`
is the syscall itself, not `unshare(CLONE_NEWPID)`: docker's seccomp rule
is on `clone`, which is what Chrome calls. `--as-root` first enters a
single-uid namespace as uid/gid 1001 (`WRAPPED_ID`), the browser
wrapper's non-root euid over container root, then runs the same sequence
nested; any fixed non-root id works, as nothing is looked up.
`enter_userns` needs a single-threaded process and writes `deny` to
`setgroups` first because an unprivileged `gid_map` requires it; the
forked child is single-threaded too and only makes syscalls, writes
stderr and exits. The raw clone passes a null stack, which makes it
fork-like (the child returns on a copy of this stack), and its remaining
args are all 0, so their per-arch order doesn't matter; the grandchild
only `_exit(0)`s, so any other status is the clone's.

Exit 0 with no output when every step passes; 1 with one stderr line
`devsbd: userns: <step>: <errno>` (`outcome_line`) where `<step>` is
`unshare(CLONE_NEWUSER)`, `setgroups`, `uid_map`, `gid_map` or
`clone(CLONE_NEWPID)` (or `fork`/`waitpid` for the check's own plumbing)
and `<errno>` is `EPERM`, `EACCES`, `EINVAL`, `ENOSPC`, `ENOSYS` or the
number (Linux values, the same on x86_64 and aarch64). A grandchild that
doesn't exit 0 (a non-zero code or a signal) reports `devsbd: userns:
clone(CLONE_NEWPID): 0`; the check's own child killed by a signal reports `devsbd: userns: check killed by signal <N>`,
also exit 1. 2 on a usage error. Off Linux it always exits 1 with
`devsbd: userns: Linux only`. Without
`--as-root` at euid 0 it fails up front with `devsbd: userns: euid: root`
(`ROOT_LINE`): Chromium refuses its sandbox there, whatever namespaces
could be made.

## `devsbd credential get|store|erase`

git's credential helper for a git-host claim's hosts
(`credential::run`; git runs it as `!/run/devsandbox/bin/devsbd
credential <op>`, as whoever runs git). `get` reads git's `key=value`
lines up to a blank line (at most 64 KiB) and, for `protocol=https` and a
`host` with a `credential <host> <phantom>` line in the broker file
(`:443` dropped, case-folded), prints `username=x-access-token` and
`password=<phantom>` (`credential::answer`). Anything else, a missing or
unparsable broker file included, prints nothing: git asks its next
helper. `store` and `erase` read stdin and do nothing. Exit 0 always, 2 on
a usage error. The phantom comes from the broker file, never the env
([git](../credentials/git.md#the-credential-helper)).

## `devsbd git-check`

`devsbd git-check --proxy <url> --ca <path> --host <host>…
[--no-signing-key] [--] <dir>…` (`gitcheck::run`, `gitcheck::check`):
the boot check of git's settings under a git-host claim, run by the host
as the exec user. One warning per stdout line, none when git is missing or
a dir isn't a repo; exit 0 always, 2 on a usage error. The rules are in
[git](../credentials/git.md#the-boot-check).

## `devsbd cgroup check`

`devsbd cgroup check` (`cgroup::run`) tells whether a process exec'd into
the container lands in the container's own cgroup. The host runs it as an
exec, so it measures exactly that: it reads the cgroup v2 entry (`0::`) of
`/proc/self/cgroup`, and a path starting with `/..` names an ancestor of
the container's cgroup namespace root (`cgroup::outside`). That happens
when the OCI runtime can't put the exec into the container's cgroup and
doesn't fall back to init's: a rootless runc before 1.4.1, once the root
cgroup has controllers enabled (docker-in-docker moves PID 1 to `/init`
and enables them). A container runtime started from such a process can't
place its own containers, and with `nsdelegate` nothing inside can move it
back.

Exit 0 with no output when inside, or with no v2 entry (cgroup v1 only);
1 with `devsbd: cgroup: outside: <path>` on stderr when outside, or
`devsbd: cgroup: /proc/self/cgroup: <error>` when it can't read it; 2 on a
usage error.

## Browser wrapper

`devsbd` is multicall: when `argv[0]`'s basename is one of
`browser::NAMES` (`chrome`, `chromium`, `chromium-browser`,
`google-chrome`, `google-chrome-stable`), `main` runs `browser::run`
whatever the args. The host's install links those names to `devsbd` in
`/run/devsandbox/bin`, and a root plan's tool env puts that dir first on
`PATH` (see [identity](../instances/identity.md#the-browser-wrapper)).

The real browser is the first of `browser::candidates` that is an
executable file and doesn't resolve to the running binary (a link back to
the wrapper is skipped, not looped): the invoked name, then the other
names, in each absolute `PATH` dir except `/run/devsandbox/bin`; then the
newest `chromium-*/chrome-linux*/chrome` under `$PLAYWRIGHT_BROWSERS_PATH`
(when set and not `0`) or `~/.cache/ms-playwright`; then the newest
`chrome/*/chrome-linux64/chrome` under `$PUPPETEER_CACHE_DIR` or
`~/.cache/puppeteer`. An empty variable is unset, and Playwright's `0`
(browsers inside `node_modules`, unreachable from here) falls back to the
home default. Versions compare number by number (`chromium-1200` is newer
than `chromium-999`). None: exit 127 with one stderr line, `devsbd:
<name>: no browser found (…)`.

At euid 0 the wrapper calls `userns::enter_userns(1001, 1001)` in place
(the `--as-root` check's first step), so the browser runs at uid 1001
over container root: it can write what root can, its files come out
root's, and Chrome nests its own namespaces for the renderers. At another
euid nothing changes. Then `execv` with the real path as `argv[0]` and the
caller's args; fds stay as they are, so Playwright's
`--remote-debugging-pipe` (fds 3 and 4) gets through. If `enter_userns`
fails, the wrapper says so on stderr (`devsbd: <name>: no user namespace
for the browser (<step>: <errno>); starting <path> with --no-sandbox`) and
execs with `--no-sandbox` appended. A failed exec is exit 126.

## Opener: `xdg-open <url>`, `devsbd open <url>`

The container has no desktop, so `devsbd` stands in for the openers:
when `argv[0]`'s basename is one of `open::NAMES` (`xdg-open`,
`sensible-browser`, `x-www-browser`, `www-browser`), `main` runs
`open::run` whatever the args; `devsbd open <url>` is the same for
scripts that want it without the names. It queues the URL as a `kind
open` record in the outbox and pokes the daemon, like `devsbd notify`;
the host opens it on its desktop or drops it
([bridges.md](bridges.md#opening-urls-kind-open)).

Where the names are: the host's install (`INSTALL_SCRIPT`,
`src/devsbd.rs`) links all four to `devsbd` in `/run/devsandbox/bin`, and
links `/usr/local/bin/xdg-open` (ahead of `/usr/bin` on every default
`PATH`, so processes outside `devsandbox exec`'s env find it too: VS Code
terminals, lifecycle commands) only when nothing is there, not even a
dangling link, so an image's own `xdg-open` is never clobbered. The exec
env's `BROWSER` points at `/run/devsandbox/bin/xdg-open`
(`devsbd::OPENER`; [identity](../instances/identity.md#tool-environment)),
which Python's `webbrowser` and Node's `open` read.

Only the syntax is checked (`open::message`); the host decides which
schemes it opens. Exit codes are `xdg-open`'s: 0 queued (not opened);
1 for usage (not exactly one argument, or a record over
`notify::MAX_RECORD`); 3 for anything without an RFC 3986 scheme (a path,
a bare word), with `devsbd: opening files isn't supported; open URLs only`
on stderr; 4 when the record can't be written.

## `devsbd vscode-goto <abs>[:line[:col]] [--wait SECS]`

Opens a file in the VS Code window attached to this container by running
the VS Code server's remote CLI (`code -g`) against the window's IPC socket:
the `/tmp/vscode-ipc-*.sock` held by the newest `--type=extensionHost`
process (the last window opened or reloaded). Every such socket accepts
connections, but server-main owns one per integrated terminal and the
agent host owns one too; only an extension host's is a window's.

Root in a container usually lacks `CAP_SYS_PTRACE`, so it can't read
another user's `/proc/<pid>/fd`: a root exec finds extension hosts by
their world-readable cmdline and, when it can't see the newest one's fds,
re-runs this verb as that host's owner, who can. Listing the fds as root
works but reading their links doesn't: that `EACCES` is what makes
`vscode::choose` delegate, while other errors (an fd closed mid-scan) skip
the host. Not root, nothing is delegated: the next host it can see wins.

The CLI runs as the extension host's owner only (its cmdline, hence the
CLI path, is that user's to write), from `/` (node dies on a cwd its user
can't read, e.g. root's `/root`), with a clean env. A process's start
time is counted from the last `)` of its `/proc/<pid>/stat`, as comm may
hold spaces or `)`. Exit 3 (`EXIT_NO_WINDOW`) = no window attached within
the wait, so the host can say "dropped". Called by `devsandbox vscode`
(`src/commands/vscode.rs`).

## `devsbd features`

Prints the append-only list of CLI capabilities (`thread-send`,
`thread-withdraw`, `thread-ls-feed`, `events-follow`, `session`, `userns`, `open`, `cgroup`, `access-wait`) a dispatcher may probe
before relying on them.

Limitations: [status.md](../../status.md#helper)
