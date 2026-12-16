# Clients of the daemon

How the CLI, the dashboard and external programs talk to `devsandbox
serve`, and what each does when no daemon answers. Read this before making
a command use (or stop using) the daemon.

Code: `src/serve/client.rs` (`Conn`, `connect`, `connect_running`,
`ensure_running`, `ensure_bridge`, `set_in_process`), `src/serve/proto.rs`,
`src/serve/verbs_client.rs`, `src/serve/relay.rs` (`stdio`, `GRACE`),
`src/serve/dts.rs`, `src/main.rs` (`--in-process`, `--machine`, routing),
`src/commands/inbox.rs` (`via_daemon`), `src/commands/machine.rs`,
`src/serve/endpoint_open.rs` (`resolve`, `refusal`, `splice`),
`src/serve/daemon.rs` (`endpoint_open`, `Handoff`, `Takeover`),
`src/endpoints.rs` (`Caller`),
`src/commands/exec.rs` (`AgentRelay`), `src/tui/daemon.rs`,
`src/tui/poll.rs`, `npm/devsandboxes/index.js` + `index.d.ts`.

## The connection

JSON lines over `serve.sock`; the first request is `hello` (`version`,
`build`, `client`: `tui`, `cli`, or another name such as the npm
package's `npm:<name>`, audited as `api:<name>`). The reply carries the
daemon's version and `protocol` (`proto::PROTOCOL`), or `handoff: true`
when the client is newer ([role.md](role.md#version-handoff)). Lines are
capped at `proto::MAX_LINE` (1 MiB). The client reads the `hello` reply
byte by byte (`client::reply_line`, an `EINTR` read again), so nothing
past its newline is consumed before `Conn` buffers. Wire details:
[api.md](../../reference/api.md).

`Conn` is sync and single-threaded: `call` sets aside notifications that
arrive before its response (`next_notification` hands them out),
`call_within` bounds the wait, `call_streaming` hands a verb's
notifications to a callback that also polls a flag each tick (returning
`false` hangs up). An open `Conn` makes its process a holder.

Two ways in:

- `connect`: lazy start (spawn, or the service manager) when nothing
  answers; restarts after a handoff.
- `connect_running`: never starts one; `None` when nothing answers or the
  daemon is exiting.

## Endpoint streams

An instance's endpoints (a name and an in-container unix socket, or a
command spawned per stream, declared by its features, recorded as
`state::Instance::endpoints`) are reached through the daemon:
`endpoint.open {instance, name, machine, start}` turns the connection it comes on
into that socket's (or command's stdio) byte stream
([api.md](../../reference/api.md#endpoints)).

- Only this user's local clients (`Table::Full` and the peer's uid the
  daemon's); a link peer is `denied`. As for `link.attach {channel}`,
  bytes already buffered past the request line, or a subscribed
  connection, refuse it (`invalid`) rather than lose bytes or interleave
  a notification.
- Without `machine`, `endpoint_open::resolve` finds the instance (exact
  name or instance id in `state.toml`, `endpoint_open::target`) and the endpoint by name; `Target::request` makes the
  helper's request (a command's carries what `devsandbox exec` would give
  it, `commands::exec::exec_context`: the instance's `workspace` as its
  cwd, its `remote_user` and env, the ssh agent socket by the daemon's
  `Shared::host_agent`, and the caller's word, `endpoints::Caller::word`);
  `HelperClient::open_endpoint` opens one `ENDPOINT` stream over the
  instance's bridge
  ([helper/bridges.md](../helper/bridges.md#host--container-requests)),
  its failures mapped by `endpoint_open::refusal` (no bridge is
  `not-running`).
- No bridge and `start` (the default): `endpoint_open::open_waking` wakes
  the instance, through `daemon::open_woken` and its `daemon::OpenWake`,
  the one wake both a local open and a fleet `ENDPOINT` stream use
  (`daemon::Wakes` gives each its request id, verb label, log prefix and
  hang-up probe: the client's connection here, the origin's stream
  there). Under a per-instance lock
  (`Shared::waking`, so two racing opens start it once) it asks the
  runtime whether the container runs (`endpoint_open::needs_start`); a
  running one is only waited for, never started again (that would rerun
  `postStartCommand`). A stopped one gets the `start` verb exactly as a
  client's (`verbs::parse` + `verbs::serve`: its subprocess, spool files
  and `serve.log` lines), from the instance's `config_dir`, with the
  daemon's env (`Shared::peer_env`: an endpoint client sends none).
  `daemon::WakePeer` stands for the opener: it sends no `output` or
  `progress` (nothing may precede the answer on what becomes a byte
  stream), and a hang-up doesn't cancel the start, it only drops the
  open. Once the peer left, `WakePeer::hung_up` sleeps its tick per check
  (the peer's EOF would answer at once, a spin), and a drain still reads
  as a hang-up, so the verb goes to the successor like any other: both
  `WakePeer::hung_up` and `OpenWake::gone` check `Shared::draining`
  before the probe, since a fleet stream isn't one of the connections a
  drain shuts. Then the host poll is asked to reconcile the container's bridge
  (`Bridging::reconcile_now` / `wait_ready`, as `bridges.ensure`), retried
  `endpoint_open::RETRY` apart until `endpoint_open::BRIDGE_WAIT`, and the
  endpoint opened over it. The start failing is `failed`; no bridge by
  the deadline is `not-running`; a bridge without `ENDPOINT`, or without
  `ENDPOINT_COMMAND` for a command endpoint, is `unsupported`.
- Before the answer goes out the daemon writes the caller line
  (`endpoints::Caller::line`, `{"caller":"user"}`) into the stream: the
  first line the endpoint's server reads is devsandbox's, so it can
  trust it. An endpoint declared `caller: none`
  (`endpoints::CallerLine::None`) gets no line: the client's bytes come
  first; nor does a command endpoint, which has the caller in its
  `DEVSANDBOX_CALLER` (`Endpoint::writes_caller_line`). Then `ok`, and the connection loop ends with a
  `Takeover::Endpoint` handoff: out of the connections the drain cuts,
  the stream goes to `endpoint_open::splice` on a thread counted as a
  channel (a holder, like a link's `PTY` stream).
- With `machine` (`endpoint_open::Open::Remote`: the name checked by
  `machines::check_name`, this host's `state.toml` not read) the instance
  is that fleet member's: `daemon::open_remote` connects
  `fleet::route::connect` for `ENDPOINT` (the member's direct link socket,
  else its route socket), writes the `fleet::endpoint::Request` line and
  nothing more, and reads the answer byte by byte
  (`fleet::endpoint::read_answer`, never past its newline: the endpoint's
  bytes follow it), polling the client's connection for a hang-up between
  ticks (a hang-up drops the open, answering nothing). The member gates
  it, wakes a stopped instance as above unless `start` is false (its own
  start, with its own env), writes the caller line and splices its end
  ([fleet.md](fleet.md#endpoint)); its refusal is relayed with its code
  (`fleet::endpoint::relayed`); no link or route up is `failed`
  (`<machine>: unreachable: …`); the stream closed before any answer
  byte is `failed` (`fleet::endpoint::unanswered`), its message hedged:
  a link end that doesn't advertise `caps::ENDPOINT` drops the stream
  unopened, but so does a link or daemon going down before answering,
  and the origin can't tell them apart. A member without a helper client,
  and this host's route socket with no path to the member
  (`Shared::serve_routed`), answer a refusal instead
  (`fleet::endpoint::refuse`). Text from the
  member is escaped where logged, a malformed answer quoted at most
  200 bytes. On `ok` the fleet stream is the
  `Takeover::Endpoint`, spliced to the client as a local endpoint's.
- The splice copies both ways: each side's EOF reaches the other as a
  half-close, a failed read or write (a side gone) shuts both, and the
  stream ends once both directions have. A local endpoint's stream holds
  its bridge's `Link` (`Link::hold`), so a drain keeps that bridge and the
  splice for the daemon's lame duck ([Drain](role.md#drain)): the stream
  outlives a handoff, up to `LAME_DUCK_MAX`. A machine endpoint's stream
  has no bridge: it is a stream of the fleet link it rides and lasts as
  long as that link, so one on a link this daemon dials ends with the
  drain, which stops those links (`machines::service::Machines`' drop).
  A drain while a machine open waits for its answer shuts the client's
  connection for reading (`Shared::drain`), which reads as the client
  hanging up: no answer, the log saying the client left.
- One `serve.log` line per open and per refusal: `<connection>:
  endpoint.open <name> of <instance>[ on <machine>], caller user`, or
  `refused …: <why>`; a wake adds `…: starting <instance> for it` (and the
  verb's own lines); a client gone first, `…: the client left before its
  answer`.
- The CLI client is `devsandbox endpoint [<machine>/]<instance> <name>`
  (`commands::endpoint`): a local name it resolves with
  `commands::resolve_instance` and sends the exact key; a machine's it
  sends as given, with `machine`. It connects with the
  lazy start (refused under `--in-process`), and once answered takes the
  socket back from the API connection with `Conn::into_stream`, bytes read
  past the answer line included. `commands::endpoint::pipe` then copies
  stdin to the stream (stdin's EOF a half-close) and the stream to stdout,
  flushed per read, until the stream ends; a closed stdout ends it quietly.
  Stdout carries the endpoint's bytes only.
- `devsandbox endpoint --listen <path>` checks a local endpoint's name
  against the instance's record (`endpoints::find`, the message
  `no-endpoint` gives) and connects once up front, so a wrong name or a
  daemon that can't be reached fails before anything is bound. Then
  `commands::endpoint::bind` places the socket with the fleet link's
  `fleet::link::Socket::place` (a temp file, 0600, removed on exit only
  while the path is still its own), refusing a path that holds a
  non-socket, a socket that accepts, or one too long for a socket address
  (`fleet::link::max_socket_path`, temp name included). A stale socket is
  replaced (`Existing::Replace`, a rename); an absent path is hard-linked
  into place (`Existing::Refuse`), so a file or a second `--listen` that
  appears meanwhile is refused, not replaced.
  `commands::endpoint::serve` accepts until SIGINT/SIGTERM
  (`run::cancel`), a failed accept logged to stderr and retried after a
  pause, each connection on its own thread with its own daemon
  connection and `endpoint.open`, at most
  `commands::endpoint::MAX_CONNECTIONS` at once (over it, the new one is
  closed; a connection's slot is freed when its thread ends, a panic
  included). `commands::endpoint::splice` writes the bytes read past the
  answer line, then copies both ways, each EOF a half-close, until both
  directions end. A refused open is printed to stderr and closes that
  connection only.

## `--in-process`

A hidden global flag: this process is a verb run by the daemon or the
dispatcher. `main` calls `client::set_in_process` for it, and also when a
CLI verb falls back in-process (the fallback doesn't pass the flag), after
which nothing in the process lazy-starts a daemon (a draining daemon's
subprocess would race its successor for `serve.lock`; a fallback already
knows nothing answers). Under the flag no command routes to a machine and
the verbs run locally instead of as requests. `ensure_bridge` then needs a
running daemon (`connect_running`), else the caller prints a `note:`.

## Who uses what

| client | daemon use | without a daemon |
|---|---|---|
| `run`/`rebuild`/`start`/`stop`/`rm`/`service rebuild` | verb request via `connect` ([verbs.md](verbs.md)) | `warning:` + in-process; `-d` refuses |
| `run`/`rebuild`/`start` run in this process, after success, neither `--in-process` nor a fallback (in practice `run --env`/`--dispatcher`, which `verbs_client::from_command` keeps local) | `ensure_running` (a dispatcher/inbox instance needs a host) | one `warning:` line |
| `exec` (and lifecycle chains) into a relay-mode instance | `ensure_bridge` with the caller's `SSH_AUTH_SOCK`, held while it runs | `note:` line, no relay |
| `inbox` mutations | `connect_running` + the method | local `wire::decide_*` ops on the store |
| `inbox` reads | none: reads `inbox.json` | same |
| `machine add\|ls\|set\|rm` | `machines.*` via `connect`, never in-process | error |
| a command naming a machine's instance, `--machine` | routed by `machines::cli::route` ([machines.md](machines.md)) | error |
| `port` | none: forwards in its own process ([forwards.md](forwards.md)) | same |
| `ps` with machines | `connect` + `machines.list`, an `instances.list` per machine | `warning:` line, this host's rows only |
| `ls`, `ps`, `logs`, `inspect`, … | none: read `state.toml` and the runtime | same |

## The dashboard

A pure client: it reads no config and calls no runtime (still local: the
Inbox store, `dashboard.toml`, prompt history). `tui/daemon.rs` is one
worker thread owning the long-lived `Conn` (lazy start, reconnect with
backoff; after a handoff it waits for the successor rather than starting
one): it subscribes to `inbox`, `instances`, `forwards`, watches its root
on every (re)connect (`instances.watch`) and relays `instances.snapshot`
pushes; a lost connection marks the tree stale. Inbox `Op`s go out as API
calls while connected, else the loop applies them locally through the same
`inbox::ops`. Quick one-shot calls (logs, inspect, config, build log,
signal, rename, done, cancel) share that connection. `tui/poll.rs` asks
`instances.procs` on a connection of its own and never starts a daemon.
Each verb is its own connection (`tui::spawn_verb`). Detail: the
dashboard docs.

## External clients: `devsandbox api --stdio`

`relay.rs` is a byte relay between stdin/stdout and the socket for
programs that can only spawn a process (the npm package, editor
extensions). It parses nothing: framing, `hello` and the protocol check
stay with the client; diagnostics go to stderr. It lazy-starts the daemon
and holds it while it runs. Exit 0 on stdin EOF (after up to `GRACE`, 5 s,
for answers in flight) or when stdout is gone; 75 (`EXIT_NO_HOST`) when the
daemon closed first (reconnect to start a new one). A failing stdin read
counts as its EOF, a refused socket write as the daemon leaving, a refused
stdout write as the client leaving. `--sentinel`, used only by `machine
add`'s probe over ssh, writes one sentinel line before the daemon's bytes
so the probe can skip the remote login shell's noise.

The npm package `devsandboxes` spawns this relay (`DEVSANDBOX_BINARY`
overrides the binary). Its typings `index.d.ts` are hand-written;
`serve/dts.rs` (test-only) serializes each wire struct and fails the build
when its keys differ from the matching `interface`.

Limitations: [status.md](../../status.md#daemon)
