# Helper protocol: frames, mux, line codecs

The wire between the host and `devsbd`: one framed byte stream over the stdio
of `exec -i <container> devsbd bridge`, multiplexed into streams, plus the
line-based record formats that ride on it (or sit in files). Read before
changing either side of the link; both sides compile the same source files.

Code: `src/devsbd/proto.rs` (`Frame`, `VERSION`, `caps`, `channel`,
`handshake`), `src/devsbd/mux.rs` (`Mux`, `Conn`), `devsbd/src/bridge.rs`,
`devsbd/src/daemon.rs` (`serve_bridge`, `Bridges::route`),
`devsbd/src/listeners.rs` (`lookup`), `src/devsbd/rpc.rs`,
`devsbd/src/rpc_server.rs`, `src/devsbd/endpoint.rs`,
`devsbd/src/endpoint_server.rs`,
`src/devsbd/{bootfile,brokerfile,notify,control,escape}.rs`, `devsbd/src/json.rs`.
All shared files are included by the helper via `#[path]`; they are std-only
because `devsbd` has no dependencies ([why](decisions.md#dependency-free-helper)).

## Transport path

```
host owner ──exec -i -u root <c> /run/devsandbox/bin/devsbd bridge──▶ devsbd bridge
                  (stdin/stdout = frames)                                  │ unix socket
                                                        /run/devsandbox/devsbd.ctl (0600)
                                                                           ▼
                                                                    devsbd daemon
```

- `devsbd bridge` connects to the daemon first (retrying ~2 s; if nothing
  listens it spawns `devsbd daemon` once itself: the self-heal for containers
  restarted outside devsandbox), does `Hello` with the daemon, then with the
  host, then copies bytes verbatim both ways. The daemon parses the frames;
  the bridge never does after the handshake.
- The bridge advertises to the host `(TCP_FORWARD | PORT_INFO | RPC |
  ENDPOINT) & <daemon's caps>` (`OWN_CAPS`), so the host sees what the whole path can
  serve.
- The daemon routes each new stream to the **newest** attached bridge whose
  host serves that channel; older bridges stay as fallbacks.

Who owns host bridges and what they serve: [bridges.md](bridges.md).

## Frames

Little-endian header `u32 stream | u8 kind | u32 len`, then `len` payload
bytes (`MAX_PAYLOAD` = 1 MiB: stray bytes such as a shell banner become an
error, not a huge allocation). Stream 0 carries control frames.

| kind | frame | payload / use |
|---|---|---|
| 0 | `Hello` | `u32 version \| u8 hash_len \| hash \| u32 caps`; first frame each way; trailing bytes ignored |
| 1 | `Open` | one channel byte; daemon opens a stream toward the host, or the host one toward the daemon (`RPC`, `ENDPOINT`) |
| 2 | `Data` | stream bytes |
| 3 | `Close` | optional UTF-8 reason (e.g. `connection refused (127.0.0.1:3000)`); empty = no payload |
| 4/5 | `Ping`/`Pong` | keepalive, payload echoed |
| 6 | `Quit` | first frame on `devsbd.ctl` from a daemon of another build taking over |
| 7 | `Connect` | host asks the daemon to dial `host:port` in the container (port forwards) |
| 8 | `Window` | `u32` credit grant on a flow-controlled stream |
| 9 | `Eof` | half-close; optional UTF-8 reason, why the sender's side ended (a failed command endpoint's); empty = no payload |
| 10 | `Caps` | `u32` host capabilities, sent once right after the handshake |
| 11 | `PortQuery` | `u32 id \| u16 port`; host asks who listens on a TCP port in the container |
| 12 | `PortInfo` | `u32 id`, then per process `u32 pid \| u8 comm_len \| comm`; the daemon's answer |
| 13 | `Accept` | no payload; the receiver of a flowing `Open` attached the stream ([Mux](#mux)) |
| 14 | `Handoff` | UTF-8 manifest; on `devsbd.ctl` between two daemons, with listening sockets attached ([Daemon takeover](#daemon-takeover)) |

**Frozen across versions:** the header, `Hello`'s leading `u32` version, and
`Quit`. Unknown kinds are skipped, so frames are added without bumping
`VERSION` (currently 1, [why](decisions.md#additive-protocol)). `Hello`'s
`hash` is informational; only `version` must match.

### Channels (`Open`)

`SSH_AGENT` = 1, `HTTP_PROXY` = 2, `NOTIFY` = 3,
`CONTROL` = 4: opened by the daemon. The daemon opens `HTTP_PROXY`/`NOTIFY`/`CONTROL` only
toward a host that advertised the matching cap. An `HTTP_PROXY` stream is
one connection to a broker listener ([in-container](in-container.md#broker-listeners)):
its first bytes are a `proto::ProxyHeader` line, `base-url <upstream>
<listener port>` or `intercept <host> <port>` (single spaces, decimal
ports, `\n`-terminated, at most `MAX_PROXY_HEADER` bytes; anything else
ends the stream), sent with the `Open` by `Mux::open_flow` and
charged to the window; the client's bytes follow once the host sends
`Accept`. `RPC` = 5: opened by the
host, only toward a daemon advertising `caps::RPC`; `ENDPOINT` = 12
likewise, toward a daemon advertising `caps::ENDPOINT`
([Endpoints](#endpoints)). `API` = 6: never on a
container's link; between two hosts' `serve::fleet::link` ends
([fleet](../daemon/fleet.md)), opened by the end with the socket toward a
peer advertising `caps::API`, each stream one connection to a host
daemon's API. `TRANSFER` = 7: never on a container's link either; one bulk
transfer between two hosts' link ends (a header line, the body, a one-line
answer: [fleet](../daemon/fleet.md#transfer)), opened by either end toward
a peer advertising `caps::TRANSFER`. `PTY` = 8 (an interactive terminal),
`TUNNEL` = 9 (a forward's bridge, its `Connect` streams inside),
`AGENT` = 10 (one ssh-agent connection: the flowing sibling of the
containers' `SSH_AGENT`) and `ROUTE` = 11 (a routed stream: its header
and origin proof, then an inner channel's bytes,
[fleet](../daemon/fleet.md#routed-streams)): host-to-host only as well,
opened by either end toward a peer advertising `caps::PTY` /
`caps::TUNNEL` / `caps::AGENT` / `caps::ROUTE`, a
stream's header in its first bytes, as `TRANSFER`'s is (the `Open` payload
stays one channel byte). `CRED` = 13 (a placed instance's credential
request: a request line, an answer line, then the op's bytes,
[fleet](../daemon/fleet.md#cred)) likewise, toward a peer advertising
`caps::CRED`. A `PTY` stream carries [RPC](#rpc) records, its
header a `session.attach` `call`, the rest relayed to and from the
instance helper's own `session.attach` ([fleet](../daemon/fleet.md#pty)). Between two hosts' link ends the end with the
sockets opens with ids below 2^31, the other end with high-bit ids, which
the first admits through `Mux::on_host_open`; each end answers from the
table of channels it serves (`serve::fleet::link::Serves`).

Whether a channel's streams are legacy or flow-controlled (see
[Mux](#mux)) is a property of the channel, `proto::channel::flows`, so both
ends agree without a flag on the wire: `HTTP_PROXY`, `RPC`, `API`,
`TRANSFER`, `PTY`, `TUNNEL`, `AGENT`, `ROUTE`, `ENDPOINT` and `CRED` flow, the rest
are legacy.

### Caps

Bitset, unknown bits ignored: `TCP_FORWARD` (daemon serves `Connect`),
`PORT_INFO` (daemon answers `PortQuery`), `RPC` (daemon accepts host
`Open(RPC)`; sent by every daemon, `DAEMON_CAPS` in
`devsbd/src/daemon.rs`), `SSH_AGENT`, `NOTIFY`, `CONTROL` (host serves
those channels), `API` (a fleet link's answerer serves `channel::API`;
host-to-host only), `TRANSFER` (the peer receives `channel::TRANSFER`;
both ends of a fleet link, host-to-host only), `PTY`, `TUNNEL`, `AGENT`,
`ROUTE` (bits 8–11: the peer serves that channel; host-to-host only),
`HTTP_PROXY` (bit 12: host serves `channel::HTTP_PROXY`), `ENDPOINT` (bit
13: daemon accepts host `Open(ENDPOINT)`; sent by every daemon),
`ENDPOINT_COMMAND` (bit 14: that stream's request may name a command;
sent by every daemon), `CRED` (bit 15: the peer serves `channel::CRED`;
host-to-host only). A link end
advertises the caps of the channels it serves
(`serve::fleet::link::cap_of`). The host sends
`Caps` after the handshake (`SSH_AGENT` only when it has a live agent;
`NOTIFY | CONTROL` only on the serve daemon's bridges, `HTTP_PROXY` only on
those with a broker). Until a bridge's
`Caps` arrives the daemon treats it as capable of nothing, except a bridge
whose own `Hello` caps were 0 (a pre-`Caps` host), treated as `SSH_AGENT`
only (`known_host_caps`).

### Handshake and version mismatch

`proto::handshake` writes our `Hello`, reads the peer's; a different
`version` is a typed `VersionMismatch`. The daemon answers a mismatched
bridge's `Hello` anyway so the bridge can report it. A bridge whose daemon
mismatches prints a direction-aware line and exits `MISMATCH_EXIT` (3); the
host classifies that by exit code, not text. The host kills a bridge whose
handshake takes over 10 s (`HANDSHAKE_TIMEOUT`).

### Port queries

The forward engine's listening-process lookup
([forwards.md](../daemon/forwards.md#routes)). A request/answer pair on
stream 0 rather than a stream: no local socket on either end, one small
answer. The host sends `PortQuery` only to a daemon advertising
`PORT_INFO` (older helpers lack the bit and never see the frame), with an
id of its choosing, and waits for the `PortInfo` carrying that id
(`Mux::port_query`, bounded by the caller's timeout; queued through the
control writer, so a wedged pipe can't block the caller past it). The
daemon runs each lookup on its own thread (`Mux::on_port_query`, at most
`MAX_PORT_LOOKUPS` = 4 at once per bridge; past that a query goes
unanswered) and answers `(pid, comm)` per process in pid order, at most
`MAX_PORT_PROCS` (64), an empty list when nothing listens. A late answer
finds no waiter and is dropped; the connection ending fails every waiting
query at once.

`listeners::lookup` reads `/proc`, no `lsof`: LISTEN (`0A`) rows on the
port in `/proc/net/tcp` and `tcp6` (any local address) give socket inodes,
`/proc/<pid>/fd` links `socket:[<inode>]` give the pids (at most
`MAX_PIDS`, 4096, scanned), `/proc/<pid>/comm` the names. A process that
vanishes mid-scan is skipped. The daemon's network namespace is the
container's, so this sees what the forward dials.

### Keepalive

Both ends of an established link run `Mux::keepalive`: `Ping` every 15 s,
peer declared dead after 45 s of inbound silence. The host then kills the
`exec`; the daemon shuts the bridge's socket and drops it from its routing
list.

### Daemon takeover

One active daemon per container per build and broker file:
`/run/devsandbox/devsbd.pid` holds a flock plus `<pid> <hash> <broker
digest>`; a second daemon of the same build exits 0 when the digest matches
the broker file now. A daemon of a different build, or of the same build
finding another digest, takes over on one `devsbd.ctl` connection
([in-container](in-container.md#takeover)):

1. It sends `Handoff` with an empty manifest as its first frame.
2. The running daemon answers `Handoff` whose payload, the manifest, has
   one `\n`-terminated line per listening socket attached to the frame's
   bytes (`SCM_RIGHTS`, at most `handoff::MAX_FDS`, 64), in the same
   order: `ctl`, `api`, `agent`, or `tcp <port>` (a broker listener or
   proxy port on `127.0.0.1`).
   A requester that is neither root nor the daemon's own uid
   (`SO_PEERCRED`), or one asking after another took over, gets
   `Handoff` with the manifest `refused` and no fds, and the `Quit` it
   sends next is ignored.
3. The newcomer adopts them and confirms with an empty `Handoff`; the old
   daemon releases the lock. Any failure on the newcomer's side (no answer
   within `HANDOFF_WAIT`, 1 s; a manifest line it doesn't know; fds and
   lines that don't pair up; an fd that isn't a listening socket bound as
   its line says) is `Quit` instead, and the old daemon exits.

A daemon from before `Handoff` skips it as an unknown kind and exits on
the `Quit` that follows. Either way the newcomer waits up to 3 s
(`TAKEOVER`) for the lock. A refused newcomer doesn't send `Quit` and
doesn't take the lock: it waits for the pidfile to name a new owner and
exits if that one is of its build and digest, or starts over with it.

## Mux

`Mux` routes frames to local `Conn`s (unix or TCP sockets) on both ends with
the same code, so close semantics match: whoever sees its local end close
first sends `Close`; receiving `Close` shuts the local socket without echoing.

Stream ids: the daemon allocates `1..2^31` (high bit clear), the host
allocates with the high bit set (`Connect`, `Open(RPC)`,
`Open(ENDPOINT)`), monotonically,
never reusing a just-closed id at once (the peer may not have processed the last frame for it yet). Each side refuses ids from the wrong
space: the host every high-bit `Open`; the daemon a low-bit `Connect`, and a
high-bit `Open` unless it registered `Mux::on_host_open` (it does, and that
hook accepts `RPC` and `ENDPOINT` only). Caps: 160 live daemon-opened
streams (`MAX_STREAMS`), 256 live host-opened streams (`Connect` and `Open`
together, `MAX_HOST_STREAMS`) per bridge.

The receiver answers every flowing `Open`: `Accept` once it attached the
stream, sent by the stream's own pump thread ahead of any `Data`, or
`Close`. A refusal for capacity (a stream cap above, `admit_open`, or an
`on_open` callback out of handler slots answering
`Err(proto::REFUSED_BUSY)`) carries the reason `proto::REFUSED_BUSY`, so
the opener may retry; any other refusal an empty one. Legacy `Open`s get
no `Accept`. `Mux::open_flow` is the opener that waits for the answer: it
registers the stream, sends `Open` and a header `Data`, and only on
`Accept` writes the caller's reply bytes to its socket and starts relaying
it (peer bytes arriving meanwhile wait in the stream's queue); on `Close`,
the connection ending, or no answer within its timeout (the peer then gets
`Close` with `mux::NO_ACCEPT`), it hands the socket back unused in
`mux::Refused` with the reason. Other openers (`Mux::attach`,
`Mux::open_host`) relay at once and ignore `Accept`.

Two stream kinds share a connection:

- **Legacy** (`Open` on ssh-agent, notify, control). `Data` is written into the
  local socket on the frame-reader thread. A peer `Eof` `shutdown(Write)`s the
  local socket, which is how request/response streams work: the daemon sends
  the request then `Eof`, the host replies and closes.
- **Flow-controlled** (`Connect`: forwarded TCP; `Open` on a flowing
  channel: `RPC`, `ENDPOINT`, `API`, `TRANSFER`, `PTY`, `TUNNEL`, `AGENT`, `ROUTE`, `CRED`). Both ends register the stream as flowing: the opener in
  `Mux::connect` / `Mux::open_host` (the host's `Open`, handing the caller
  one end of a socket pair) / `Mux::open_flow` (the helper's
  `HTTP_PROXY`), the acceptor when it admits the `Open`. Per-direction credit
  starting at `INITIAL_WINDOW` (256 KiB), `Window` granted once half is
  consumed, a per-stream write queue drained by its own thread (a slow reader
  never blocks the frame reader or the keepalive), half-close via `Eof` on
  both sides with no `Close`. A reason on an `Eof` (`Mux::set_eof_reason`
  before the local end) trails all the sender's data; the receiver hands it
  to the stream's `on_close` apart from how the stream ended
  (`Mux::open_host_told`). Overrunning credit or data after `Eof` closes
  the stream with a reason. The daemon dials each `Connect` on its own thread,
  trying each address the name resolves to (`daemon::DIAL_TIMEOUT`, 5 s,
  each, so a hanging dial can't tie up its thread), then, when all were
  loopback, the other loopback family: dev servers told `localhost` often
  bind only `::1`, as Node 17+ resolves it IPv6-first, while forwards
  dial `127.0.0.1`, or the reverse. A service alias gets no fallback. A failed dial's reason is
  short and names the requested address, not the fallback. The engine on
  top: [../daemon/forwards.md](../daemon/forwards.md).

## RPC

One host → daemon request per `Open(RPC)` stream (the daemon's side:
[in-container.md](in-container.md#devsbd-daemon); the host's:
[bridges.md](bridges.md#host--container-requests)): concurrent requests
don't block each other, and cancelling one is closing its stream
(`Mux::close_stream`: `Close` with a reason, the local end shut, the
stream's `on_close` run). Inside the
stream's bytes (`Data` boundaries mean nothing) ride length-prefixed records
`u8 tag | u32 len | payload`, little endian, payload ≤ `MAX_RECORD` (1 MiB),
`src/devsbd/rpc.rs` (`Record`, `write_record`, `read_record`):

| tag | record | dir | payload |
|---|---|---|---|
| 1 | `call` | → | first record: JSON `{ "method", "params", "meta" }` (`params`/`meta` objects, optional) |
| 2 | `stdin` | → | raw bytes |
| 3 | `stdin-eof` | → | empty |
| 4 | `resize` | → | `u16 cols \| u16 rows` |
| 5 | `signal` | → | `u8 signo` |
| 6 / 7 | `stdout` / `stderr` | ← | raw bytes |
| 8 | `event` | ← | JSON object |
| 9 | `result` | ← | JSON object, last record on success |
| 10 | `error` | ← | JSON `{ "code", "message" }`, last record on failure |
| 11 | `exit` | ← | `u8 kind (0 code, 1 signal) \| i32 value`, last record of a process |

An unknown tag or a malformed payload is an error (both ends ship together).
Error codes every method can answer: `unknown-method` (no such method, or
not offered by this daemon), `bad-request` (the stream didn't start with
a well-formed `call`, or its params are wrong for the method) and `failed`
(the method ran and failed; `message` says why). `session.attach` adds
`no-session` (nothing to attach to), `detached` (another client took the
session over) and `version` (the session speaks another session wire);
`rpc::code` names them all. The daemon half-closes after its last record and
reads the caller's input until its `Eof`, so a caller sends `Eof` once it
has nothing more to send and the stream ends with both `Eof`s.

JSON payloads use a subset with its own encoder and decoder in `rpc.rs`
(`Json`, `Obj`, `encode_json`, `decode_json`), since the helper has no
serde: objects (keys unique, nested at most `MAX_DEPTH` = 4), strings,
`i64` integers, bools, `null`, and arrays of strings only. String maps
(`env`) are objects of strings (`Obj::map`). No floats, no arrays of
anything else; bigger data travels as byte records.

Discovery: `rpc.methods` answers `{"methods": ["rpc.methods@1", …]}`, the
methods this daemon offers with their versions. The `run.*` methods and
their records: [in-container.md](in-container.md#runs-over-rpc); the
`session.*` ones: [in-container.md](in-container.md#sessions-over-rpc).

## Endpoints

One connection to an in-container unix socket (an instance endpoint's), or
one spawned command's stdio, per `Open(ENDPOINT)` stream (the daemon's
side: [in-container.md](in-container.md#devsbd-daemon); the host's:
[bridges.md](bridges.md#host--container-requests)). The stream starts
with two JSON lines, each `\n`-terminated, encoded with `rpc.rs`'s JSON
subset (`src/devsbd/endpoint.rs`: `Request`, `encode_answer`,
`parse_answer`):

- the host's request, at most `MAX_REQUEST` (64 KiB), one of
  - `{"socket":"/abs/path"}`; the daemon refuses a path that isn't
    absolute, has a `..` segment or a NUL (`check_socket`, the same rule a
    feature's declaration passes);
  - `{"command":["/abs/program", …],"cwd":"/abs","user":"<name>","env":{"<NAME>":"<value>", …},"caller":"<word>"}`,
    sent only to a daemon advertising `caps::ENDPOINT_COMMAND` (the host
    answers `unsupported` without one): `user` is absent for the daemon's
    own user, `env` (absent when empty) is what `devsandbox exec` gives a
    command (`commands::exec::exec_context`), `caller` is the word the
    command gets in `DEVSANDBOX_CALLER` (`user`). The command passes
    `check_command` (1 to `MAX_ARGS` (64) arguments of at most `MAX_ARG`
    (4 KiB), at most `MAX_COMMAND` (32 KiB) encoded, the program absolute,
    no NUL), again the declaration's rule; `env` passes `check_env` (at
    most `MAX_ENV` (256) variables, names non-empty without `=` or NUL,
    values without NUL), its size bounded by the line's; `cwd` is
    absolute, `user` and `caller` non-empty, none with a NUL. A request
    with both `socket` and `command`, or neither, is refused, and the
    host never sends one over `MAX_REQUEST`;
- the daemon's answer, at most `MAX_LINE` (4 KiB): `{"ok":true}` once it
  has connected the socket or spawned the command, or `{"error":"<why>"}`.

Both sides read their line a byte at a time, so nothing past it is
consumed. After `ok` the stream is the socket's bytes (or the command's
stdin and stdout) both ways, each direction's EOF passed on as a
half-close (the host's `Eof` becomes `shutdown(Write)` on the socket or
the command's stdin closing, the socket's or stdout's EOF the daemon's
`Eof`); a failed copy, such as a `Close`, shuts both sockets. A command's
stream also ends when the command exits, and ending it kills the command
([in-container.md](in-container.md#devsbd-daemon)). A command that fails
on its own (nonzero exit or a signal, not the kill) has its stdout's `Eof`
carry `exited <code>: <stderr tail>` or `killed by signal <n>: <stderr
tail>` (control, separator and bidi characters escaped, at most
`endpoint::MAX_REASON`, 1 KiB): out of band, so the
stream stays the command's bytes; an exit 0 gives no reason. After an error the
daemon half-closes and drains the host's input until its `Eof`, like an
`RPC` stream.

## Line codecs

The helper has no serde, so records are hand-parsed lines `<key> <value>`,
one directive per line. Unknown keys, bad repeats or bad escapes are errors:
host and helper ship together, so a mismatch is a bug.

### `escape`

Values escape `\` → `\\`, newline → `\n`, NUL → `\0`; any other escape is an
error. Keeps one directive per line and NUL free as a separator.

### `bootfile`

`/run/devsandbox/boot`, written by the host, read by `devsbd boot`: `user`,
`cwd` (each at most once), `env K=V` (repeatable, ordered), `cmd` (one per
command, argv split on NUL). Empty lines are ignored; a `cmd` with no value
has no argv and is skipped by the runner, like an empty lifecycle argv.
Output goes to `/run/devsandbox/boot.log`.

### The broker file

`/run/devsandbox/broker`, written by the host, read by `devsbd daemon` at
every start and by `devsbd credential`
([in-container](in-container.md#broker-listeners);
`src/devsbd/brokerfile.rs`):

```text
listen 41001 base-url api.example.com  a loopback listener: port, mode, upstream
listen 41005 lfs                       the LFS transfers' loopback listener (at
                                       most one): port, mode
proxy-listen 41000 api.github.com github.com
                                       a loopback proxy port: port, the hosts it
                                       hands the broker (intercept)
proxy-fallback 41000 registry.npmjs.org
                                       of the proxy port's hosts, the ones it
                                       tunnels directly while no route is up
credential github.com dsbx_github_x    a git host and the phantom `devsbd credential`
                                       answers for it
file vscode /home/vscode/.config/gh/hosts.yml\0dsbx_github_x\0github.com:\n    oauth_token: dsbx_github_x\n
                                       a phantom file: owner, path, phantom, content
proxy HTTPS_PROXY=http://proxy:3128    the container's own proxy env, in order
```

`file`'s owner is `name|uid[:group|gid]` (no spaces), resolved in the
container at write time; then, split on NUL, the absolute path, the
phantom the content holds, and the content. `proxy-listen` may name no
host (a proxy that dials every target itself). `proxy-fallback` follows
its `proxy-listen`, at most once per port. Anything else is a parse
error: an unknown key, a bad escape, a port twice across `listen` and
`proxy-listen`, a host twice on one proxy port or across `credential`s,
a fallback host its port doesn't bind, a file twice, a relative path or
one with `.`/`..`, content without its phantom.

### `notify`

One record per file in `/var/lib/devsandbox/outbox` and per `NOTIFY` stream
(≤ `MAX_RECORD` 64 KiB; `src/devsbd/notify.rs`):

```text
kind thread-put          optional, at most once: thread-put|thread-rm|
                         thread-send|thread-withdraw|open. Absent = a
                         plain notify record
at 1790000000            required, once: unix seconds when queued
level warn               notify only, required: info|warn|error
key pr-123               notify: optional dedupe key; thread-*: required
                         (send/withdraw: the thread the message is in);
                         open: not allowed
id run-1791277117        thread-send|thread-withdraw only, required: the
                         message id
link https://…           notify only, optional
msg PR 123\nneeds you    notify only, required
body {"key":"pr-123",…}  thread-put|thread-send only, required: the JSON
                         body (≤ `MAX_SEND_BODY` 48 KiB for sends)
url https://…            open only, required: the URL to open on the host
                         (the host checks the scheme, see `src/open.rs`)
```

A directive on the wrong kind is a parse error like an unknown key. An
`open` record (`Message::Open`) carries only `at` and `url`: a URL to open
on the host's desktop, which the host's sink hands to its opener instead
of storing (see [bridges.md](bridges.md#opening-urls-kind-open)); it is
never coalesced, two opens are two tabs. Thread records repeat the
`key`/`id` pulled from `body`, so the outbox can coalesce
(`Message::supersedes`) and the host can route and report a rejected body
against the right thread, neither parsing JSON again. The host replies
`ok` (`REPLY_OK`) only after storing the record (an `open`: once it has
taken it, opened or refused); anything else keeps it queued.
`devsbd/src/json.rs` is only a syntax checker that extracts those
top-level fields; the host owns the schema.

### `control`

`src/devsbd/control.rs`. Request, ≤ `MAX_REQUEST` 64 KiB:

```text
op ensure             required, once: ensure|ls|stop|rm|done|exec|run-ls|run-logs|run-wait|run-rm|run-prune|
                      branches|events|events-ack|events-follow|thread-ls|access-wait
sandbox web           optional, at most once
key pr-123            optional, at most once: a child key, or `events`/`events-follow`'s thread filter
branch feat/x         optional, at most once
env FOO=bar           optional, repeatable, each `K=V` (see `parse_env`)
arg zidane            optional, repeatable: `exec`'s command, one line per argv word
id 1790000000-a1b2    optional, at most once: a run id (see `valid_run_id`), or
                      access-wait's request id (see `valid_request_id`)
offset 1024           optional, at most once: decimal byte offset into a run's log
timeout 5             optional, at most once: decimal seconds (run-wait, events, access-wait)
force                 optional, at most once, no value: a flag (`run-rm --force`)
keep 5                optional, at most once: decimal count of runs to keep
ahead                 optional, at most once, no value: a flag (`branches --ahead`)
ack e-1790900001-3f2a optional, repeatable: an event id to ack (see `valid_event_id`)
feed                  optional, at most once, no value: a flag (`thread ls --feed`)
```

Which fields an op needs is the host handler's call, not the codec's.
Response, ≤ `MAX_RESPONSE` 1 MiB:

```text
status ok             required, once: ok|denied|failed|no-host|usage
body web-pr-123       required, once: instance name (ensure), JSON (ls, branches),
                      run id (exec), `devsbd run ls|wait` output (run-ls,
                      run-wait, run-prune), `<next offset>\n<log text>` (run-logs),
                      JSON lines (events), a count (events-ack), a JSON array
                      (thread-ls), else a short message; may be empty
```

The event and thread shapes `events` and `thread-ls` answer:
[threads-and-feed](../inbox/threads-and-feed.md#events); with the
request's `key` (`events --thread`), only that thread's events are
answered and waited for, none for an unknown thread.
`events-follow` is a held-open response: only after `status ok` (body
empty) the host keeps the stream and writes raw JSON lines, unescaped, one
per line, until either side closes: every pending event (each at most once
per stream), each new one as it's enqueued, a `{"kind":"ping"}`
(`FOLLOW_PING_LINE`) every 30 s idle, and `{"kind":"replaced"}`
(`FOLLOW_REPLACED_LINE`, then close) when a newer follower for the same
owner starts. Any other status is the whole answer, as for every op.
`access-wait` (`id` a permission request's, `control::valid_request_id`;
optional `timeout`) is held too, the other way round: `{"kind":"ping"}`
lines every 30 s while the host waits, then one response whose `ok`
body is the outcome (`once|instance|always|deny|pending|unknown`,
`control::access_exit_code`). For an instance another member placed,
the host relays the wait to that member and answers itself, naming it:
`no-host` (75) when it can't reach it or that member asks to retry,
`denied` (77) when that member refuses the wait, `failed` (1) when the
instance names no member to ask.
Long polls cap at `MAX_WAIT` (300 s).

Exit codes of the `devsbd` control verbs: 0 ok, 1 failed, 2 usage,
75 no host (`EX_TEMPFAIL`), 77 denied (`EX_NOPERM`); `access wait` adds
3 deny, 4 pending (timed out), 5 unknown request.

Limitations: [status.md](../../status.md#helper)
