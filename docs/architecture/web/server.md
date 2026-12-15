# Web server (Rust)

The HTTP and WebSocket pieces `devsandbox serve-web` is built on, in
`src/web_server/`: the Rust port of the Node server's transport
([overview](overview.md)). Read this before changing how the web
dashboard's server reads requests, answers them, streams events or runs a
WebSocket. Routes, the door and terminals sit on top of these.

Code: `src/web_server/mod.rs`, `src/web_server/http.rs` (`serve`,
`serve_with`, `Limits`, `Handler`, `Request`, `Conn`, `Response`,
`EventStream`, `reason`), `src/web_server/ws.rs` (`accept`, `accept_key`,
`accept_with`, `Timeouts`, `WebSocket`, `Reader`, `Writer`, `Message`,
`MAX_MESSAGE`).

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
  dropped `Conn` closes unanswered.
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
