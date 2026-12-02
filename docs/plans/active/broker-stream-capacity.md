# Broker stream capacity

A cold `pnpm install` in a sandbox with a `pnpm` cache failed with
`tls handshake eof` on one packument. The host's `access.log` has no line
for that request: the connection never reached the broker. Since the
package cache, every `registry.npmjs.org` connection is an `HTTP_PROXY`
stream over the instance's bridge, and the bridge refuses past
`MAX_BROKER_HANDLERS` (48) broker connections, or `mux::MAX_STREAMS` (64)
daemon-opened streams in all. Each holds its slot for the connection's
life, idle keep-alive included, and a package manager keeps up to 64
requests in flight plus its pool.

The refusal is silent. The helper writes `200 Connection Established`
before it sends `Open` (`devsbd/src/proxy.rs`, `handle`), so a refused
stream reaches the client as an EOF inside its TLS handshake, with no log
on either side. The base-URL listeners (`devsbd/src/broker.rs`, `serve`)
drop the same way, mid-request.

## Decisions

1. **Room for a package manager.** `MAX_BROKER_HANDLERS` 48 → 128 and
   `mux::MAX_STREAMS` 64 → 160, so 32 streams stay for agent, notify and
   control. A container that opens every stream can make the host buffer
   at most `MAX_STREAMS × INITIAL_WINDOW` (40 MiB) per bridge, up from
   16 MiB. (Mine: the numbers.)
2. **The host answers every flowing `Open`.** A new frame, `Accept
   { stream }`, is sent by whoever receives a flowing `Open` once the
   stream is attached; a refusal stays `Close`, now with the reason
   `proto::REFUSED_BUSY` when a cap refused it. Unknown frames are already
   ignored by `Frame::decode`, so the frame is additive; both ends run the
   same version anyway.
3. **The helper answers its client only once the host has.** Its
   `HTTP_PROXY` opens wait for `Accept` before the `CONNECT`'s `200` (proxy
   port) or before relaying (base-URL listener):
   - `Close` with `REFUSED_BUSY`: retry with backoff (25 ms doubling to
     250 ms) for up to `BUSY_WAIT` (5 s) in all;
   - any other `Close`, no answer within `ACCEPT_TIMEOUT` (10 s), or still
     busy after `BUSY_WAIT`: a package cache host (`fallback`) is tunneled
     directly, uncached, as with no route; anything else gets a `503` whose
     body says why.
   (Mine: retrying busy before falling back keeps tarballs cached under a
   burst; a direct tunnel at once would be simpler but skip the store.)
4. **No host-side log line for a refusal.** The client now gets a `503`
   or is served direct, so the failure is no longer silent; a per-refusal
   `serve.log` line would flood under exactly this load. (Mine.)

## Step 1: raise the caps

- `src/devsbd/bridge.rs`: `MAX_BROKER_HANDLERS` (`const`, near
  `MAX_HANDLERS`) to 128.
- `src/devsbd/mux.rs`: `MAX_STREAMS` to 160. The `Open` admission is in
  the frame reader's `Frame::Open` arm (`peer_streams < MAX_STREAMS`).
- Release a broker handler's slot before its stream's socket closes
  (`open_stream`, the spawned closure: today `ours` drops inside the
  handler, before `_slot`), so a helper that sees the stream's `Close` and
  reopens at once never meets a slot still held.
- Tests using the caps keep passing as written (`mux.rs` test around
  `MAX_STREAMS as u32 + 2`, `bridge.rs` test holding
  `MAX_BROKER_HANDLERS` slots); add one for the slot-release order if it
  can be shown without timing.
- Docs: `docs/architecture/helper/bridges.md` (*48 broker handler
  threads*), `docs/architecture/helper/decisions.md` (*Why the caps*: the
  numbers' reason, package managers' concurrency and the buffer bound).

## Step 2: `Accept`, and the helper answers only after it

- `src/devsbd/proto.rs`: `Frame::Accept { stream }` (encode, decode,
  round-trip test next to the others), `REFUSED_BUSY`.
- `src/devsbd/mux.rs`:
  - receiving side: after `accept_open` attaches a flowing stream, send
    `Accept`; a refusal by a cap (the `MAX_STREAMS` check, or the
    `on_open` / `host_open` callback refusing for capacity) closes with
    `REFUSED_BUSY`. The callbacks need a way to say why they refused
    (`src/devsbd/bridge.rs` `open_stream`'s `HandlerSlot::acquire`
    failure is busy; an unknown channel or no broker is not).
  - opening side: a call that registers the flow, sends `Open` and the
    header, and waits for `Accept` (then starts relaying `conn`) or `Close`
    / timeout (then hands `conn` back with the reason, the flow
    unregistered). `attach_with_header` is its only helper-side caller
    today; replace it rather than keep both.
  - host-opened flowing `Open`s (`open_host`, the host's `RPC`) also get
    `Accept`; their callers may ignore it.
- `devsbd/src/proxy.rs` `handle`: open, then write `ESTABLISHED` only on
  `Accept`; refusal per decision 3 (`tunnel` for `port.fallback`, else
  `respond` 503). Update the module header (*The `200` … is written before
  `Open`*).
- `devsbd/src/broker.rs` `serve`: same open; refusal is a `503` via
  `respond`.
- Tests: mux (an `Accept` arrives for an accepted flowing open; a capped
  open closes with `REFUSED_BUSY`; the opener gets its conn back on
  `Close` and on timeout), proxy (`proxy_port_with` tests: a refused
  intercept gets a `503` and no `200`; a refused fallback host is
  tunneled; a busy refusal then an accept succeeds), broker listener
  (refused → 503).
- After touching `devsbd/` or `src/devsbd/` shared files, rerun
  `scripts/build-devsbd.sh` before `cargo test --workspace`.
- Docs: `docs/architecture/helper/protocol.md` (the frame, who sends it,
  `REFUSED_BUSY`), `docs/architecture/helper/in-container.md` (*Proxy
  ports*, broker listeners: when the `200` goes out, what a refusal
  answers), `docs/architecture/helper/decisions.md` (why the helper waits
  for `Accept`, and retry-then-fallback over an immediate direct tunnel),
  `docs/architecture/daemon/package-cache.md` (*Wiring*: a refused cache
  host's `CONNECT` is tunneled directly).
