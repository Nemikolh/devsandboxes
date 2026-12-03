# Drain handoff

Status: proposed. Upgrades and restarts stop cutting what's open: a
model's stream, a long push, an agent's endpoint session, a held
permission request. Answers credential-broker's first open question
(handoff and restart) and is what [agent-credentials](../explore/agent-credentials.md)
waits on before model traffic is brokered by default.

## Today

- **Host.** `daemon::run` drains serve.sock connections
  (`Shared::drain`, `DRAIN_TIMEOUT` 5 s), then drops `Host`: every
  bridge's `docker exec … devsbd bridge` child is killed
  (`Bridge::drop`, `Transport::kill`), the container's mux ends every
  stream with "bridge closed". Then the start lock goes and the
  successor (waiting up to `LOCK_WAIT`) starts. The reason is
  [Newest binary wins](../../architecture/daemon/decisions.md#newest-binary-wins)
  plus the daemon role's *Drain*: a successor never overlaps bridges or
  forward ports. A broker connection's handler thread lives in the
  daemon (`bridge::open_stream` → `handle_proxy` → `Broker::serve`), so
  every HTTP_PROXY connection and every held ask goes with it; an
  endpoint stream (`Takeover::Endpoint`) too.
- **Asks** live in memory (`broker::asks::Registry`: requests, joiners,
  late `once` grants); only answers persist (`access.json`, rules in
  `credentials.toml`). A drain loses open requests: `access wait`
  answers `unknown`.
- **Container.** A new helper's `take_over` sends `Frame::Quit` on
  `devsbd.ctl`; the old one `exit(0)`s: its proxy and broker listeners
  (`devsbd::broker::start`), api and agent sockets go with it, every
  proxied connection is dropped and new ones are refused until the
  successor binds (`TAKEOVER` 3 s).

What already works for us: the container keeps every attached bridge and
routes each new stream to the newest capable one
(`devsbd::daemon::Bridges`, `route_index`,
[Daemon routes by the host's caps](../../architecture/helper/decisions.md#daemon-routes-by-the-hosts-caps)),
and a later `Caps` frame replaces the peer's caps (`mux` `on_caps`), so
a host can stop new streams reaching a bridge without a new frame. The
credential store's writes are already file-locked (`Store::update`,
`locked_file::lock_at`), so two daemons renewing a token read each
other's result.

## Shape

### Asks outlive their daemon

Open requests are state, not memory: each one (id, instance, credential,
scope, target, created, hold deadline) and each late `once` grant is
written to `asks.json` beside `access.json` (0600, `locked_file`) when
it opens and removed when it's answered or expires. A starting daemon
loads them into its registry with their ids. A held call is never moved
between processes: at drain the daemon answers every held call with the
`pending` refusal in its claim's shape (`retry_after` set, a model
route's retryable shape once agent-credentials has one) and every
`access wait` with `pending`; the client's retry opens a new connection,
which reaches the successor, which already has the request and joins it.

### Lame-duck bridges

A draining daemon keeps the bridges that still carry streams the user
would lose, and stops everything else:

1. On drain, before the start lock goes, it sends `Caps` with nothing
   it serves to every bridge (`Caps(0)`; `SSH_AGENT` and other
   host-served channels included), so the container routes every new
   stream elsewhere. Held asks are released (above). Then serve.sock
   connections drain as today.
2. It releases the start lock and its listener, forward ports and fleet
   links as today, and drops every bridge with no open `HTTP_PROXY`,
   `ENDPOINT`, `PTY` or `TUNNEL` stream. The successor starts, its host
   poll attaches a new bridge to every container, and new streams go
   there (until then the helper holds an agent or broker client up to
   `GAP_HOLD` for a capable bridge, and a quiesced bridge refuses a late
   open busy, so the retry is routed again).
3. On a kept bridge, a broker connection finishes the request in flight
   and answers it with `Connection: close`, so a keep-alive client's next
   request reconnects to the successor; a stream (SSE, a push) runs to
   its end. Endpoint, PTY and tunnel streams run to their end.
4. The lame duck runs no host poll, publisher, NOTIFY or CONTROL (the
   container opens none on a bridge without those caps), and exits when
   its last kept stream ends or `LAME_DUCK_MAX` passes (cut then, as
   today), whichever is first. A second handoff while one is lame:
   `LAME_DUCK_MAX` still bounds each.

Two daemons then share a container's bridges for a while: the second
bridge's buffer bound adds to the first's
([Host bridge ordering and caps](../../architecture/helper/decisions.md#host-bridge-ordering-and-caps)),
and both append to `access.log` (one `write` per line, `O_APPEND`).

### Helper handoff

A new helper's `take_over` sends `Frame::Handoff` (a new frame kind,
[additive](../../architecture/helper/decisions.md#additive-protocol))
instead of `Quit`; an old helper that answers nothing within a short
wait gets `Quit`, as today. The old helper passes its listening sockets
to the new one over `devsbd.ctl` (`SCM_RIGHTS`: the ctl socket itself,
`api.sock`, the proxy and broker ports, agent sockets), stops accepting,
releases the pidfile lock, and becomes a lame duck: it keeps only the
bridges whose host already drained (`Caps(0)`) and still carry streams,
which run on until they end or `LAME_DUCK_MAX` passes, then it exits;
every other bridge is ended at once, since a host attaches a new bridge
(to the new helper) only when its current one ends. The same
listening socket moves, so no connection queued on it is lost. Raw
`sendmsg`/`recvmsg` FFI, as the helper takes no dependencies
([Dependency-free helper](../../architecture/helper/decisions.md#dependency-free-helper)).

## Ideas weighed

| idea | verdict |
|---|---|
| move held calls to the successor | no: a blocked handler thread can't change process; a retry joining the persisted request costs one round trip |
| bridges kept by the draining daemon, new streams to the successor's | chosen: the container already routes by caps and keeps several bridges |
| the successor adopting the old bridges' streams (fd passing on the host) | no: the streams are mux state in the old process, not fds |
| the broker as its own long-lived process across upgrades | no: a third process kind with its own upgrade problem |
| `SO_REUSEPORT` on the helper's proxy ports | no: connections queued on the old listener are reset when it closes, and unix sockets can't use it |
| fd passing over `devsbd.ctl` | chosen: the same socket moves, none queued is lost |
| keeping kept streams forever | no: `LAME_DUCK_MAX` bounds an old binary's life |

## Rollout

1. **Persisted asks.** `asks.json`: requests and late grants written on
   open, removed on answer or expiry, loaded by a starting daemon with
   their ids; at drain, held calls answered `pending` and `access wait`
   answered `pending`. Tests: a request opened by one registry is
   answered through another loaded from the file; a held call released
   at drain gets the claim-shaped `pending` refusal. Docs:
   credentials/broker.md *Permission requests*, reference
   credentials-cli, credentials `decisions.md` (asks persist, held calls
   don't move); status.md's "asks open when a daemon drains are lost".
2. **Lame-duck bridges.** `Caps(0)` on drain, bridges with open streams
   kept past the lock, `Connection: close` after the in-flight request,
   `LAME_DUCK_MAX`, the lame duck's reduced role. Tests modeled on
   `newer_hello_hands_off_drains_and_exits` and
   `a_starting_daemon_waits_out_a_draining_one`: an SSE response and an
   endpoint stream survive a handoff, a new broker connection after it
   reaches the successor, the lame duck exits at its last stream and at
   the bound; a docker test of a stream across a handoff. Docs: daemon
   role *Drain*, client-server, helper bridges; daemon `decisions.md`
   *Newest binary wins* rewritten (overlap bounded to lame-duck
   streams); status.md's drain limitation narrowed to the helper.
3. **Helper handoff.** `Frame::Handoff`, `SCM_RIGHTS` passing, the
   helper's lame duck, `Quit` fallback. Tests: `take_over` (none today)
   with a fake old helper either side of the protocol; a proxied
   connection that stays up across a takeover and a new one served by
   the successor, in a container. Docs: helper in-container, protocol,
   `decisions.md` *One helper daemon per container* rewritten; status.md's
   drain limitation removed.

## Open questions

- A daemon under a service manager (`serve install`) gets no lame duck:
  the handoff restarts the unit (`serve::install::manager_start`:
  `systemctl --user restart`, launchd `bootout` + `bootstrap`), which
  kills the draining daemon with its kept streams. Let the successor run
  as the unit's new main process while the lame duck leaves the unit's
  cgroup first (`systemd-run --user --scope`), or hand off without a
  restart?

- `LAME_DUCK_MAX`: long enough for a model turn and a large push (10
  minutes?), short enough that an old binary doesn't linger.
- Routed streams over fleet links (endpoints over the fleet, `CRED`):
  links still drop at drain, so a remote endpoint stream is cut; keep
  links with open routed streams the same way, once phase 2 lands?
- Exec sessions and runs supervised by the old helper across a helper
  handoff: adopted by the new one, or left to the lame duck's bound?
