# Web server (Rust)

`devsandbox serve-web`, in `src/web_server/`: the Rust port of the Node
server ([overview](overview.md)), its HTTP and WebSocket transport, the
embedded page and the door. Read this before changing how the web
dashboard's server reads requests, answers them, streams events, runs a
WebSocket, serves the page or lets a browser in.

Code: `src/web_server/mod.rs`, `src/web_server/http.rs` (`serve`,
`serve_with`, `Limits`, `Handler`, `Request`, `Conn`, `Response`,
`EventStream`, `reason`), `src/web_server/ws.rs` (`accept`, `accept_key`,
`accept_with`, `Timeouts`, `WebSocket`, `Reader`, `Writer`, `Message`,
`MAX_MESSAGE`), `src/web_server/serve.rs` (`run`, `DEFAULT_PORT`),
`src/web_server/app.rs` (`App`, `retry_after`, `MAX_WAITS_PER_ADDRESS`),
`src/web_server/security.rs` (`host_allowed`, `same_origin`,
`client_address`, `cookie`, `device_cookie`, `pair_cookie`,
`clear_pair_cookie`, `parse_pair_cookie`), `src/web_server/devices.rs`
(`Devices`, `Tracked`, `device_name`, `is_device_token`, `MAX_CACHED`,
`MAX_VERIFIES_PER_ADDRESS`, `RECHECK`), `src/web_server/network.rs`
(`interfaces`, `own_addresses`, `lan_address`, `Hosts`),
`src/web_server/daemon.rs` (`Daemon`, `Waiter`, `Notifications`,
`Socket`, `watch`, `RETRY`), `src/web_server/assets.rs` (`ASSETS`,
`answer`, `is_asset`), `build.rs` (`embed_web`), `scripts/build-web.sh`.

## The subcommand

`devsandbox serve-web [--port N] [--listen ADDR]` (hidden; `run`):
port 7690 and `0.0.0.0` by default, `::` for every interface. It binds,
prints one line on stdout and serves until killed. Where it says it can
be reached, and what `GET /api/address` answers, follow `--listen`
(`Reach`): on every interface, `devsandbox web: http://127.0.0.1:<port>/
on this machine, http://<lan_address>:<port>/ on your network` (the
network half dropped when there is no such address); on a loopback
address, that address on this machine and no network address; on any
other address, that address alone, for both. It is a client of the daemon's socket, as
`client:"web"`: every call goes through `serve::client::connect`, so it
lazily starts a daemon like any command, except under `--in-process`,
where a missing daemon is only unreachable.

## The page

`web/` builds the page (Preact, Vite) into `web/dist`;
`scripts/build-web.sh` runs `pnpm install --frozen-lockfile` and
`pnpm build` there and copies the result to `target/web/dist`, which
`.cargo/config.toml` names as `DEVSANDBOX_WEB_DIR`. `build.rs`
(`embed_web`) never builds it: it turns every file under that dir into
a row of `ASSETS` (URL path, `include_bytes!`, content type from the
extension, as the Node server's `assets.ts` types them), watches the dir
so a rebuilt page reruns it, and leaves the table empty when the dir is
missing. It never follows a symlink and can't serve a name that isn't
UTF-8: both are left out with a warning. `DEVSANDBOX_WEB_REQUIRED=1`
makes either, or a table without `/index.html`, a build error. `assets::answer` serves it as the Node
server serves `dist/`: GET and HEAD only (405 otherwise), a path naming
a file with an extension is that file, a missing one under `/assets/`
404, any other path the page (`/index.html`); `Cache-Control: no-cache`.
A binary built with an empty table answers 404 with how to build the
page.

## The door

The Node server's door ([overview](overview.md#the-door)), ported with
the same status codes, cookies and JSON shapes, so the page works
unchanged:

- **Paths.** A request's path is routed with its `.` and `..` segments
  (`%2e` spelled too) resolved, as Node's URL parsing does, and empty
  segments dropped (`normalize_path`): `/x/../api/me` is `/api/me`,
  `/api/../` the page.
- **Host and Origin.** `host_allowed` admits loopback names and this
  machine's own addresses (`own_addresses` over `getifaddrs`, IPv6 in
  brackets, read again at most every 5 s by `Hosts`), else 421. Writes
  (`/api/actions`, `/api/sessions/end`, `/api/pair`, `/api/pair/wait`)
  are POST only (405) with `Origin` exactly `http://<Host>` (403).
- **The device check.** Every `/api/` route but `/api/pair` and
  `/api/pair/wait` goes through `Devices` (`/api/me` too: it says
  whether the check passed), as `devices.ts`: a cookie that isn't 64 lowercase hex is
  unpaired without asking; at most 4 `webDevices.verify` in flight per
  address (429, `retryAfter: 1`); concurrent requests with one token
  share one verify, and one that fails in any way (a panic too) answers
  them an error and frees its slot (`Flight`); tokens that verified cached, least recently used out
  past 1000, never those that didn't; a daemon that can't answer is 503
  (`the devsandbox daemon: …`), never 401. `track` registers what is
  open under a token (an event stream, a terminal) with a closer; a
  generation counter re-verifies one verified before a change. Re-checks
  run on one worker thread, a token at a time, a pass per change (a
  change during a pass schedules one more), so a change never blocks
  the watcher; a re-check the daemon can't answer is tried again every
  5 s, or at the next pass, while its token stays open.
- **Changes.** `watch` holds one daemon connection subscribed to topic
  `web`: every `webDevices.changed`, and every (re)connect, calls
  `Devices::changed` (cache cleared, open tokens re-verified, a revoked
  one's closers run). A lost connection is redialed after 500 ms, 1 s,
  2 s, then every 5 s.
- **Routes.** `GET /api/me`, `POST /api/pair` (`device_name` from the
  User-Agent, `webPairing.open`, the code in the body and
  `devsandbox_pair` holding id and secret), `POST /api/pair/wait`
  (`devsandbox_web` once approved), `GET /api/address` (on every
  interface `lan_address`: the first private IPv4 of a non-internal
  interface, else the first IPv4; see *The subcommand*); the daemon's `busy` is 429 with the seconds it
  names (`retry_after`), `invalid` 400, anything else 503. The event
  stream, actions, session end and terminals answer 501 `{error: "not
  yet"}` past the device check.
- **Pairing waits.** A wait opens its own daemon connection
  (`Daemon::waiter`) and calls `webPairing.wait` in one-second slices up
  to the daemon's 25 s, checking between slices whether the browser hung
  up (`Conn::hung_up`), and drops the connection when it did. A
  `pending` answered well before its slice ended (a draining daemon
  answers every wait at once) is passed on rather than asked again. One
  address waits on at most 2 at once (429), counted before the request's
  body is read.

The daemon sits behind `Daemon` (open, waiter, verify, subscribe);
`Socket` is the real one, a connection per call. Tests answer with a
fake over real loopback sockets.

## HTTP

- **Threads.** `serve` accepts on a `TcpListener` and runs the `Handler`
  on a thread of its own per connection, blocking I/O like the rest of
  the daemon. `Limits` caps the connections open at once
  (`max_connections`, 256): one past the cap gets a 503 from the accept
  loop and is closed, with no thread. An accept error waits 50 ms and
  accepts again.
- **Deadlines.** The head and the body each have a total deadline,
  `head_timeout` (10 s) and `body_timeout` (30 s from `read_body`), not
  a per-read timeout: each read waits only what is left of it (`Timed`),
  so a client dripping a byte at a time is cut off with a 408 like one
  that stops. Writes have a total deadline too, `write_timeout` (30 s)
  per response, per event and per WebSocket frame (`write_within`): a
  client reading slowly or not at all gets its socket shut when it
  passes, and the write fails.
- **Heads.** `broker::head::read_upgradable_head` reads them, the
  broker's strict parser (CRLF only, one unambiguous body length, a
  WebSocket handshake the only upgrade allowed). A head it refuses is
  answered with the refusal's status (`HttpError::status`) and never
  reaches the handler.
- **`Request`.** Method, path and raw query split from the target,
  headers (`header` looks up case-insensitively, UTF-8 values only),
  `param` (a query parameter, `+` and `%XX` decoded as a form), the
  peer's `SocketAddr`, and `websocket` when the head is a handshake.
- **One request per connection.** Every answer says `Connection: close`;
  there is no keep-alive. The handler owns the connection (`Conn`) and
  answers with one `Response`, an `EventStream` or `ws::accept`; a
  dropped `Conn` closes unanswered. `Conn::hung_up` peeks the socket
  without blocking: an end of stream or an error is a client gone.
- **Bodies.** `Conn::read_body(limit)` reads the body as its head frames
  it (`broker::body::BodyReader`), sending `100 Continue` first when the
  client expects it. A declared length over the limit, or a chunked body
  that grows past it, gives back a 413 `Response` (`{error}`) to send; a
  malformed body its refusal's status, a late one 408.
- **`Response`.** A status, its reason phrase (`reason`), headers and a
  body with its `Content-Length`. `Cache-Control: no-store` unless
  replaced (`header` replaces, `cookie` adds one more `Set-Cookie`);
  `json`, `text` and `bytes` set the body and its `Content-Type`. A
  header name or value that would split the head (CR, LF, NUL, a colon
  in a name) fails the send. After the answer the server shuts its
  writing side and reads what the client still sends, at most 8 KiB
  within 1 s in all, so a body it never read doesn't reset the
  connection under the answer.
- **Server-Sent Events.** `EventStream::open` writes a
  `text/event-stream` head with no length; `event(name, data)` writes
  `event:` and one `data:` line of compact JSON, `comment` a `:` line (the
  heartbeat). A write to a client that is gone fails, which is how a
  stream learns it ended.

## WebSocket

`ws::accept` switches a handshake's connection (RFC 6455, server side;
no extensions, no subprotocols): version 13 only (426 with
`Sec-WebSocket-Version: 13` otherwise), a key that decodes to a 16-byte
nonce (400 otherwise), then 101 with `Sec-WebSocket-Accept` (`accept_key`:
base64 of SHA-1 over the key and the RFC's GUID). Bytes the client sent
after the head stay in the reader. `accept` checks nothing about who is
asking: the caller checks `Host`, `Origin` and the device before
calling it, as for any write.

- **Time limits** (`Timeouts`, `accept_with` for others). A frame, once
  its first byte is in, must arrive whole within 30 s; a peer not heard
  from (any frame: data, pong) for 90 s is closed, both with 1008. While
  `recv` waits it pings every 30 s, so a live but quiet terminal
  answers and stays open.

- **Reading.** `Reader::recv` returns whole messages (`Message::Text` or
  `Binary`), `None` once the peer closed. It answers each ping with its
  pong and reassembles fragments, control frames allowed between them.
  A violation sends a close with its code and ends in an error: an
  unmasked client frame, reserved bits, an unknown opcode, a fragmented
  or over-125-byte control frame, a continuation out of order (1002); a
  message over `MAX_MESSAGE` (1 MiB, as the Node server's `maxPayload`),
  checked on each frame's declared length before its payload is read
  (1009); text or a close reason that isn't UTF-8 (1007). The connection
  is shut after that close, so a `Writer` still held (a terminal's pump)
  doesn't keep it open. A peer's close is echoed with its code and the
  connection shut.
- **Writing.** `Writer` is cloneable, one mutex over the socket, so a
  terminal reads on one thread and writes from another
  (`WebSocket::split`). Frames go whole and unmasked, each within the
  write deadline, so a stuck write holds the lock (and the reader's
  ping, idle and close checks, which take it) no longer than that. `close(code,
  reason)` sends a close once (its reason cut to 123 bytes on a character
  boundary), after which sends fail. The reader shuts the connection if
  the peer hasn't answered within 5 s, and `recv` ends in a timeout: it
  wakes at least every 5 s to check, so the shut comes within 10 s and
  needs no thread of its own. A connection nobody reads closes when the
  `Reader` and the last `Writer` are dropped.
