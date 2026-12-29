# Web server

`devsandbox serve-web`, in `src/web_server/`: the web dashboard's server
([overview](overview.md)), its HTTP and WebSocket transport, the
embedded page, the door, and the dashboard's state, verbs and sessions.
Read this before changing how the web dashboard's server reads requests,
answers them, streams events, runs a WebSocket, serves the page, lets a
browser in, or follows the daemon.

Code: `src/web_server/mod.rs`, `src/web_server/http.rs` (`serve`,
`serve_with`, `serve_until`, `Stop`, `serve_unix_with`, `Limits`, `Handler`, `Request`, `Via`,
`Conn`, `Response`, `EventStream`, `reason`), `src/web_server/ws.rs`
(`accept`, `accept_key`, `accept_with`, `Timeouts`, `WebSocket`,
`Reader`, `Writer`, `Message`, `MAX_MESSAGE`), `src/web_server/serve.rs`
(`run`, `ReachSet`, `LanListener`, `free_port`, `banner`, `address`,
`urls`, `on_tailnet`, `DEFAULT_PORT`, `start_sidecar`,
`sidecar_listener`, `node_hostname`, `forward_status`, `supervise`,
`retry_busy`, `lock_sidecar`, `admits`, `SIDECAR_SOCKET`, `SIDECAR_LOCK`),
`src/web_server/app.rs` (`App`, `Node`, `pairing_name`, `retry_after`, `parse_action`,
`parse_end_session`, `MAX_WAITS_PER_ADDRESS`),
`src/web_server/security.rs` (`host_allowed`,
`same_origin`, `node_host`, `node_origin`, `client_address`, `cookie`, `device_cookie`, `pair_cookie`,
`clear_pair_cookie`, `parse_pair_cookie`), `src/web_server/devices.rs`
(`Devices`, `Tracked`, `device_name`, `node_device_name`, `clean_node_name`,
`is_device_token`, `MAX_CACHED`, `NODE_NAME_CHARS`,
`MAX_VERIFIES_PER_ADDRESS`, `RECHECK`), `src/web_server/network.rs`
(`interfaces`, `lan_address`, `in_tailnet_range`, `LAN_TTL`),
`src/web_server/daemon.rs` (`Daemon`, `Waiter`, `Link`, `VerbFailed`,
`Socket`), `src/web_server/assets.rs` (`ASSETS`, `answer`, `is_asset`),
`src/web_server/state.rs` (`Dashboard`), `src/web_server/watcher.rs`
(`Watcher`, `merge`, `View`, `RETRY`), `src/web_server/jobs.rs` (`Jobs`,
`Job`, `Busy`, `KEEP_JOBS`, `OUTPUT_CAP`, `VERBS`),
`src/web_server/sessions.rs` (`Sessions`, `SessionInfo`, `running`,
`program_of`, `is_session_id`, `POLL`), `src/web_server/status.rs`
(`status`, `actions`, `terminal_ready`), `src/web_server/events.rs`
(`Hub`, `stream`, `COALESCE`, `HEARTBEAT`, `MAX_QUEUED`),
`src/web_server/terminal.rs` (`parse_terminal`, `exec_args`,
`parse_message`, `attach`, `Spawn`, `Exec`, `open_pty`, `ChildSlot`,
`whole_text`, `TERMINAL_ENV`, `LOGIN_SHELL`, `GRACE`),
`src/web_server/tailnet.rs` (`read_preamble`, `Preamble`,
`PREAMBLE_MAX`, `parse_status`, `Status`), `build.rs` (`embed_web`,
`embed_devsbts`, `go_target`), `scripts/build-web.sh`, `scripts/devsbts-tags.sh`,
`scripts/build-devsbts.sh`, `src/devsbts.rs` (`available`, `binary`,
`state_dir`, `logged_in`, `logged_in_before`),
`devsbts/` (`main.go`, `status.go` `StatusLine`, `preamble.go`
`Preamble`, `EscapeField`, `PreambleMax`, `exposure_test.go`),
`src/serve/endpoint.rs` (`peer_pid`, `peer_is_own_user`); supervised by
`src/serve/web.rs` (`Web`, `Backoff`, `Timing`, `Spawn`, `serve_web`,
`Node`, `Sidecar`, `default_reaches`, `choices`, `idle_status`),
`src/serve/daemon.rs` (`start_web`, `Shared`'s `api::WebServing`),
`src/daemon_config.rs` (`WebConfig`, `WebReaches`, `set_web`).

## The subcommand

`devsandbox serve-web --reach R [--reach R…] [--port N]
[--exit-with-stdin]` (hidden; `run`): `--reach` is repeatable or a comma
list (`local`, `network`, `tailscale`, `daemon_config::WebReach`), at
least one, a repeat collapsing (`ReachSet`); port 7690 by default. Each
reach is a listener of its own, every TCP one on the same port:

- `local`: `127.0.0.1`.
- `network`: the LAN address alone (`lan_address`), never `0.0.0.0` and
  never in the tailnet range `100.64.0.0/10` (`in_tailnet_range`): with
  `network` alone `127.0.0.1` doesn't answer. `LanListener` follows the
  address, read again every `LAN_TTL` (5 s): a new one is bound and the
  old listener's accept loop stopped (`http::Stop`; connections it
  accepted run on); none means no network listener; a bind that fails is
  said once on stderr and tried again at the next read.
- `tailscale`: no TCP listener; the Tailscale sidecar's node (*The
  tailnet node*), when the build embeds one (`devsbts::available`;
  without it, one stderr line and nothing more). With `tailscale` alone
  `serve-web` opens no TCP port at all.

A listener that can't be bound at start (`127.0.0.1`, or the LAN address
read then) fails the run. It prints one line on stdout, each reach's
address in order (`banner`): `devsandbox web: http://127.0.0.1:<port>/
on this machine, http://<lan_address>:<port>/ on your network, on your
tailnet once its node is ready`, `no network address a phone could
reach` in place of the network's when there is none; and serves until
killed. `urls` lists the same addresses for `web.status`, the node's
`https://<its DNS name>/` (`on_tailnet`; port 443, the node being the
dashboard's alone) once it reports `ready`. `GET /api/address`
(`address`) answers the node's URL when `tailscale` is on and the node
ready, else the network one, else none. It is a client of the daemon's
socket, as `client:"web"`: every call goes through
`serve::client::connect`, so it lazily starts a daemon like any command,
except under `--in-process`, where a missing daemon is only unreachable.
`--exit-with-stdin` makes it exit when its stdin ends (`exit_at_eof`).
With `tailscale` it runs the sidecar once the line is out and serves its
node's connections: after the address line its stdout carries the
sidecar's status lines, and the sidecar's exit, or a failure to start
it, is `serve-web`'s, non-zero, so the daemon's restart starts the node
again. The daemon passes the set it wants, a `--reach` each.

## Supervision

The daemon runs it (`serve::web::Web`), as `<this binary> --in-process
serve-web --port P --reach R [--reach R…] --exit-with-stdin`
(`serve_web`, the binary resolved per spawn, `exe::devsandbox`; a
`--reach` per reach of the wanted set, in the order `local`, `network`,
`tailscale`):

- **On and off.** `daemon.config.toml` `[web]` (`WebConfig`: `enabled`,
  `port` 7690, `reach`, `tailscale-auth-key`) is read at the daemon's
  start; with `enabled` it starts the server (`start_web`). `reach` is
  a set of reaches (`WebReaches`, any combination, at least one while
  enabled). A start without reaches uses the saved set (an empty one
  counting as none), else the default (`serve::web::default_reaches`:
  `tailscale` alone when the build has the sidecar and its node has
  logged in before, else `local` alone), and every start writes the set
  it used, the start at the daemon's start included, so later starts and
  restarts keep it. `web.start {port?, reaches?}` writes
  `enabled = true`, the port it was given and that set as a list
  (`daemon_config::set_web`, with `toml_edit`: the rest of the
  file and its comments kept, written to a temp file created 0600 then
  renamed), reads
  the saved `port`, and starts it there; already wanted there with the
  same set (running, starting, or waiting out its backoff), that run is
  kept with its backoff and restart count, else it is stopped and started
  again: a changed set restarts the run. `web.stop` writes
  `enabled = false` and stops it. `web.start` with `tailscale` in the
  set refuses, before writing the file, only in a build without the
  sidecar (`the Tailscale sidecar isn't in this build`); otherwise it
  starts whatever the node's state, which then shows in the status
  (below); likewise a saved set with `tailscale` at the daemon's start
  in such a build starts nothing, the status not enabled with that
  `error` (`Web::not_started`). Never a fallback to another reach. One lock
  (`Shared::web_switch`) holds each start or stop across its config
  write and the server's start or stop, so the file and the server
  agree. A config that is a symlink is written through to its target,
  the file's permissions kept, from a temp file of its own per write.
- **The auth key.** Each start reads `[web] tailscale-auth-key` with the
  rest of `[web]` (the file as it is at that `web.start`, or at the
  daemon's start) and keeps it for every run of that start; a start
  where the server already runs with another key restarts it. With
  `tailscale` only, a non-empty key goes into the child's environment
  as `TS_AUTHKEY` (`serve_web`), never its argv (`ps` shows argv), a
  log line or `web.status`; `daemon_config::AuthKey`'s `Debug` hides
  it. The daemon takes `TS_AUTHKEY` (else `TS_AUTH_KEY`) out of its own
  environment first thing in `serve`, before any thread, so none of its
  children inherits it (`take_inherited_auth_key`,
  `Options::web_inherited_auth_key`), and keeps it as the key of a
  start whose config has none or an empty one; with both, the config's
  wins (`daemon_config::auth_key`;
  [why](decisions.md#the-auth-key-from-the-config-wins)). The key
  only counts with `tailscale` in the set: without it a start with
  another key keeps the run. `set_web` never touches the key, and a parse error
  names the line, column and message only, never the file's text
  (`daemon_config::located`).
- **Restarts.** One thread per wanted period owns the child: it spawns
  it with piped stdin, stdout and stderr, and polls it every 50 ms. A
  child that ends (or can't spawn) is started again after 1 s, 2 s, 4 s
  … capped at 30 s (`Backoff`), back to 1 s after a run of 60 s or
  more. The first stdout line, the address line, makes it `running`;
  each output line goes to the daemon's log as `web: <line>`, and the
  last stderr line with the exit (`exit 1`, `signal 9`) is the status's
  `error`: a port in use is `cannot listen on … port …` and a retry.
  A start's first run takes the saved port; each later run takes the
  first free one from it, up to 20 above (`serve::free_port`, probed
  on every TCP listener of the set, else the saved one), logged as `web: port P
  is in use: using Q`. `port` and `urls` follow the port in use; the
  config keeps the saved port
  ([why](decisions.md#a-port-in-use-moves-the-run-not-the-config)).
- **The node's state.** `Web` keeps a `Node`: `Absent` in a build
  without the sidecar (`Sidecar::built`, `devsbts::available`), and
  `choices` doesn't list `tailscale`; `Idle` while no run with
  `tailscale` on is up; else the last `Status` such a run reported. After
  such a child's first stdout line, each line `parse_status`
  accepts (*The tailnet node*) replaces it and, when it changed,
  publishes `web.changed`; any line is logged as `web: <line>`. The end
  of a run (a stop, a death) sets it back to `Idle`. The `tailscale`
  choice follows it (`choices`): `Idle`, available with no address;
  `needs-login`, available, `why` `log in at <url>` (keeping it running
  is how the login completes); `connecting`, available, `why`
  `connecting to the tailnet`; `certs-off`, unavailable, `why` HTTPS
  certificates off (enable them in the admin console's DNS page);
  `ready`, available, address `https://<dns name>/`, lowercased, also
  in `urls` after the TCP listeners'. "Logged in before", for the default,
  is `devsbts::logged_in_before`: `<data dir>/tsnet/tailscaled.state`
  (tsnet's file store, `devsbts::state_dir`) a JSON object whose
  `_current-profile` is a non-empty string (base64 of the profile id;
  `logged_in`), read only when a default is decided and never in a
  build without the sidecar.
- **Stopping.** Its stdin is closed and `SIGTERM` sent at once, then
  `SIGKILL` if it is still there 2 s later, and it is reaped. Only the owning thread signals
  or reaps it, so no signal reaches a recycled pid.
- **Dying with the daemon.** The daemon holds the write end of the
  child's stdin and never writes: when the daemon is gone, `SIGKILL`
  included, the child reads its end and exits. Every exit path stops it
  before connections drain ([daemon](../daemon/role.md#drain))
  (`Web::shutdown`: still wanted, as the config says, so no status says
  disabled; a `web.start` still in flight after it spawns nothing). On a handoff the new daemon starts its own child while the
  old one may still hold the port: that first run fails to bind, and the
  backoff starts it again 1 s later, on the next free port if it is
  still held.
- **Holding the daemon.** While wanted, between restarts too, it is one
  `Holders::web` ([daemon](../daemon/role.md#holders-and-idle-exit)).
- **Status.** `web.status` and every change (wanted, spawned, listening,
  died, stopped) as `web.changed` on topic `web`: `enabled`, `running`,
  `pid`, `port`, `reaches` (the wanted set; unset in the config: the
  default of the moment), `choices` (`serve::web::choices`: each reach
  a start can turn on, `on` when in `reaches`, with its address,
  `tailscale` with its node's state), `urls`
  (`serve::urls`), `error`,
  `restarts` (since the last start)
  ([API](../../reference/api.md#web-server)).

## The page

`web/` builds the page (Preact, Vite) into `web/dist`;
`scripts/build-web.sh` runs `pnpm install --frozen-lockfile` and
`pnpm build` there and copies the result to `target/web/dist`, which
`.cargo/config.toml` names as `DEVSANDBOX_WEB_DIR`. `build.rs`
(`embed_web`) never builds it: it turns every file under that dir into
a row of `ASSETS` (URL path, `include_bytes!`, content type from the
extension), watches the dir
so a rebuilt page reruns it, and leaves the table empty when the dir is
missing. It never follows a symlink and can't serve a name that isn't
UTF-8: both are left out with a warning. `DEVSANDBOX_WEB_REQUIRED=1`
makes either, or a table without `/index.html`, a build error. `assets::answer` serves it:
GET and HEAD only (405 otherwise), a path naming
a file with an extension is that file, a missing one under `/assets/`
404, any other path the page (`/index.html`); `Cache-Control: no-cache`.
A binary built with an empty table answers 404 with how to build the
page.

## The tailnet node

`devsbts/` is a Go program, the Tailscale sidecar: a
[tsnet](https://pkg.go.dev/tailscale.com/tsnet) node that puts the
dashboard on the tailnet as a device of its own, so Tailscale's code
runs in a process apart from `serve-web` and the daemon.

- **Running it.** `devsbts --dir <state dir> --hostname <name> --socket
  <unix socket>`, all three required (usage on stderr, exit 2,
  otherwise). The state dir (created 0700) keeps the node's key and
  login, and no container reaches it: `key_guard` refuses a bind or
  build path covering it or inside it
  ([fleet](../daemon/fleet.md), *Key at rest*); an auth key, if any,
  comes from `TS_AUTHKEY` (else `TS_AUTH_KEY`), which the daemon sets
  from `[web] tailscale-auth-key` or the one it was started with
  (*Supervision*), and is used only by a node not logged in yet; a tagged key makes a tagged node. It exits on
  stdin EOF (its parent holds stdin) and on `SIGTERM`; a fatal error
  goes to stderr with exit 1. tsnet's logs stay in the state dir, never
  uploaded (`TS_NO_LOGS_NO_SUPPORT`).
- **Status.** Stdout carries one line per change of state (`StatusLine`
  in `devsbts/status.go`): `needs-login <url>` while the node waits for
  a login at that URL (the sidecar asks for a fresh one when a node
  logged in before needs login again and no auth key is set),
  `certs-off` when it runs but the tailnet has HTTPS certificates (or
  MagicDNS) off, `ready <dns-name> <ipv4>` once it serves, its DNS name
  without the root dot, and `connecting` otherwise.
- **Exposure.** Beyond tsnet's built-in PeerAPI it enables one TLS
  listener on `:443`, opened once ready, and nothing else: no serve,
  funnel, SSH, routes, exit node, Taildrop, web client or local loopback
  proxy (`devsbts/exposure_test.go` fails on any API that would).
- **Hand-off.** Each accepted connection, once its TLS handshake is
  done, is dialed to the unix socket, which first gets one preamble
  line, then the decrypted stream unchanged: `devsbts1 <peer-ip> <node>
  <login>\n` (`Preamble` in `devsbts/preamble.go`), node and login from
  `WhoIs`. Each field is `EscapeField`'s: `-` for none, otherwise its
  bytes with all but `A-Z a-z 0-9 - . _ ~ @ :` as `%XX`, a value of
  exactly `-` as `%2D`. The whole line, newline included, is at most
  512 bytes (`PreambleMax`): node and login are cut at a character
  boundary to fit. A peer address the sidecar can't read is `-`.

`src/web_server/tailnet.rs` reads both. `read_preamble` reads a byte at
a time up to the newline and never past it, so the HTTP request after
it stays in the stream; it refuses a line past `PREAMBLE_MAX` (512, as
`PreambleMax`), another prefix, a field count other than 3, a byte the
sidecar would have escaped, a bad `%XX`, a field that isn't UTF-8 once
decoded, and a peer address that isn't an IP (`-` included), and gives
a `Preamble` (`address`, `node`, `login`, `None` for `-`). The unix
listener `http::serve_unix_with` serves runs its `admit` check on each
connection before anything is read; `endpoint::peer_pid` (`SO_PEERCRED`
on Linux, `LOCAL_PEERPID` on macOS, none elsewhere) gives it the peer's
pid to admit the sidecar's alone, so no other process, same user
included, can pose as it (*HTTP*).
`parse_status` gives a `Status` (`NeedsLogin`, `Connecting`,
`CertsOff`, `Ready` with `dns_name` and an IPv4 `address`) for exactly
those lines, a login URL only when it is `https://` without whitespace
or control characters, and `None` for anything else.

**Running it from `serve-web`** (`start_sidecar` in
`src/web_server/serve.rs`, `--reach tailscale` only):

- **The socket.** `web-tailnet.sock` (`SIDECAR_SOCKET`) in the daemon's
  socket dir (`endpoint::socket_dir`), created 0700 when missing and
  otherwise refused unless it is a real dir owned by this uid with mode
  exactly 0700 (`sidecar_listener`). Before touching the socket it takes
  an exclusive `flock` on `web-tailnet.lock` (`SIDECAR_LOCK`, created
  0600) beside it (`lock_sidecar`), held for `serve-web`'s lifetime, so
  two `serve-web`s overlapping on a daemon handoff never share the
  socket nor run two nodes on one state dir: the second polls for the
  lock up to 10 s (`LOCK_WAIT`), then fails and the daemon's backoff
  tries again. Once it holds the lock, a socket left by a `serve-web`
  that no longer holds the lock is removed; the new one is 0600.
  `http::serve_unix_with` serves it on a thread of its own, admitting a
  connection only when its peer is this user
  (`endpoint::peer_is_own_user`) and its pid the sidecar's
  (`endpoint::peer_pid`; `admits`).
- **The child.** `devsbts::binary` run with `--dir <data dir>/tsnet`
  (`devsbts::state_dir`), `--hostname <node_hostname>` and
  `--socket <that socket>`, stdin piped and held for good (so the
  sidecar ends with `serve-web`, `SIGKILL` included), stdout piped,
  stderr inherited, and `serve-web`'s environment, the auth key
  included, inherited unchanged (`sidecar_command`). A spawn failing
  with `ETXTBSY` is tried again, up to 10 times 20 ms apart (`retry_busy`). `node_hostname` is
  `devsandbox-` and the first label of the machine's hostname
  (`serve::machines::link::hostname`) lowercased, kept to `a-z 0-9 -`,
  trimmed of `-` and cut so the whole is at most 63 bytes, `unknown`
  when nothing is left.
- **Its status.** A thread reads the sidecar's stdout
  (`supervise`, `forward_status`): a line `parse_status` accepts is
  kept as the latest status and printed unchanged on `serve-web`'s
  stdout, flushed; any other goes to stderr as `devsbts: <line>`. At its
  stdout's end it waits for the sidecar and `serve-web` exits 1 with how
  it ended (`the Tailscale sidecar exited: exit 1`, `… signal 9`). The
  latest `ready` names the node for the door, lowercased (`ready_name`,
  *The door*).

**Building and embedding.** `scripts/build-devsbts.sh` builds it with
`CGO_ENABLED=0` and the build tags `scripts/devsbts-tags.sh` prints
(Tailscale's `featuretags --tsnet --min` keeping `acme`, `ipnbus`,
`nattraversal`, `useproxy` and `bakedroots`: every other Tailscale
feature compiled out, [why](decisions.md#the-sidecar-keeps-only-the-tailscale-it-uses)),
for the host, or `GOOS`/`GOARCH`, into
`target/devsbts/<goos>-<goarch>/devsbts`, which `.cargo/config.toml`
names as `DEVSANDBOX_DEVSBTS_DIR`. `build.rs` (`embed_devsbts`) embeds
the one for the target being built (`go_target`: `macos` is `darwin`,
`x86_64` `amd64`, `aarch64` `arm64`; any other OS has none) as
`devsbts.zst` and `devsbts.sha256`, byte for byte: a darwin/arm64 Go
binary carries an ad-hoc code signature that any patch breaks. A
missing one embeds empty; `DEVSANDBOX_DEVSBTS_REQUIRED=1` makes it a
build error for a target that has one. `src/devsbts.rs` holds it:
`available` says whether it was embedded, and `binary` extracts it on
demand to `devsandbox/devsbts/<sha256>/devsbts` under the user's cache
dir (`$XDG_CACHE_HOME`, else `$HOME/.cache`). The dirs it creates are
0700, and the `<sha256>` dir, new or not, must be a real dir (not a
symlink) owned by this uid with mode exactly 0700, else extraction
fails, so no other user can swap the file. A file already there is
reused only when it is a regular file (not a symlink), mode exactly
0700, with that hash; any other is written again, through a 0700 temp
file in the same dir renamed in place, so concurrent extractions each
leave a whole file. On Linux a path just extracted can briefly fail to
exec with `ETXTBSY` (another thread's fork still holding the write
descriptor), so whoever spawns it retries. `build.rs` skips
recompressing a sidecar whose hash is the one it embedded last, so a
rerun of the build script (every commit reruns it) costs only the
hash.

## The door

Only a browser that is one of the daemon's paired devices gets past it
([devices](devices.md)), with the status codes and JSON shapes
`web/shared/wire.ts` types for the page:

- **Paths.** A request's path is routed with its `.` and `..` segments
  (`%2e` spelled too) resolved, as a browser's URL parsing does, and empty
  segments dropped (`normalize_path`): `/x/../api/me` is `/api/me`,
  `/api/../` the page.
- **By listener.** Each rule below is by the request's `Via`. On the
  sidecar's unix listener (`Via::Tailnet`) every request came through
  the node: its `Host` must be the node's DNS name from the latest
  `ready` status, with no port or `:443`, any case (`node_host`; no
  `ready` yet, or another name, 421); writes and terminals want `Origin`
  exactly `https://<that name>` (`node_origin`; 403); cookies are
  `Secure`; the client address is the preamble's; the pairing name is
  the preamble's node. The rest of this list is the TCP listeners'
  (`Via::Tcp`, which carries the peer and the local address the
  connection arrived on). No forwarded header (`X-Forwarded-*`,
  `Tailscale-User-*`) is read on either
  ([why](decisions.md#the-listener-decides-never-a-header)), and a
  tailnet identity never lets a device in
  ([why](decisions.md#no-sign-in-by-tailscale-identity)).
- **Host and Origin.** `host_allowed` decides by the local address the
  connection arrived on, never by enumerating interfaces: on `127.0.0.1`
  loopback names only (`127.0.0.1`, `localhost`, `[::1]`), on the LAN
  address that address only (IPv6 in brackets), on any port, else 421.
  Writes (`/api/actions`,
  `/api/sessions/end`, `/api/pair`, `/api/pair/wait`) are POST only
  (405) with `Origin` exactly `http://<Host>` (`same_origin`; 403):
  `SameSite` doesn't stop another local site, every localhost port
  being one site.
- **Client address.** What the limits count and pairing names
  (`client_address`): the peer's IP, a mapped IPv4 unwrapped.
- **The device check.** Every `/api/` route but `/api/pair` and
  `/api/pair/wait` goes through `Devices` (`/api/me` too: it says
  whether the check passed): a cookie that isn't 64 lowercase hex is
  unpaired without asking; at most 4 `webDevices.verify` in flight per
  address (429, `retryAfter: 1`); concurrent requests with one token
  share one verify, and one that fails in any way (a panic too) answers
  them an error and frees its slot (`Flight`); tokens that verified cached, least recently used out
  past 1000, never those that didn't, each with whether it has the
  [host terminals permission](../instances/lifecycle.md#terminals-from-elsewhere) (`Known`); a daemon that can't answer is 503
  (`the devsandbox daemon: …`), never 401. `follow` registers what is
  open under a token (an event stream, a terminal) with a follower, told
  at each re-check who the token is now, or that it is no one; a
  generation counter re-verifies one verified before a change. Re-checks
  run on one worker thread, a token at a time, a pass per change (a
  change during a pass schedules one more), so a change never blocks
  the watcher; a re-check the daemon can't answer is tried again every
  5 s, or at the next pass, while its token stays open.
- **Changes.** The `Watcher`'s connection (*State*) is subscribed to
  topic `web`: every `webDevices.changed`, and every (re)connect, calls
  `Devices::changed` (cache cleared, open tokens re-verified, their
  followers told: a revoked one's event stream is shut).
- **Cookies.** `devsandbox_web` holds a device's token (`device_cookie`:
  `HttpOnly`, `SameSite=Strict`, `Path=/`, a 400-day `Max-Age`, the
  longest browsers keep); `devsandbox_pair` a pairing request's id and
  secret (`pair_cookie`: `HttpOnly`, `SameSite=Strict`,
  `Path=/api/pair`, 5 minutes); both `Secure` on the node's listener
  only (`App::secure`). A browser
  keeps them per host name, whatever the port
  ([overview](overview.md#the-door)).
- **Routes.** `GET /api/me` (`{device}`, or 401 `{paired: false,
  stale}`, `stale` when a device cookie was sent), `POST /api/pair`
  (`webPairing.open` with the client address and a name, the code and
  name in the body and `devsandbox_pair` holding id and secret; the
  name (`pairing_name`) is `device_name` from the User-Agent, "iPhone ·
  Safari", except on the sidecar's listener, where the preamble's node,
  without control or invisible formatting characters, trimmed, at most
  `NODE_NAME_CHARS` (40) characters (`clean_node_name`), so the whole
  fits a device name, gets the User-Agent's browser added
  (`node_device_name`), "Sam’s iPhone · Safari"; no node name left, the
  User-Agent's; the typed code binds the approval), `POST /api/pair/wait` (the request's state;
  `approved` sets `devsandbox_web` and clears `devsandbox_pair`, the
  token never in a body; an ended request clears it too; the daemon
  answers each outcome once, so a browser that hangs up just as
  `approved` comes back loses that token and pairs again), `GET
  /api/address` (`lan_address`: the first private IPv4 of a
  non-internal interface outside the tailnet range, else the first such
  IPv4; see *The subcommand*); the daemon's `busy` is 429 with the seconds it
  names (`retry_after`; `retryAfter` in the body, `null` when it names
  none), `invalid` 400, anything else 503. Past the
  device check: the event stream, actions and session end (*State*).
  A terminal's upgrade has checks of its own (*Terminals*).
- **Pairing waits.** A wait opens its own daemon connection
  (`Daemon::waiter`) and calls `webPairing.wait` in one-second slices up
  to the daemon's 25 s, checking between slices whether the browser hung
  up (`Conn::hung_up`), and drops the connection when it did. A
  `pending` answered well before its slice ended (a draining daemon
  answers every wait at once) is passed on rather than asked again. One
  address waits on at most 2 at once (429), counted before the request's
  body is read.

The daemon sits behind `Daemon` (open, waiter, verify, link, run_verb);
`Socket` is the real one, a connection per use. Tests answer with a
fake (`fake.rs`) over real loopback sockets.

## State

What the page shows, from the `Watcher`, `Jobs` and `Sessions`
(`Dashboard` holds them), each publishing its changes to the `Hub` the
event streams read:

- **Roots and instances.** `Watcher` holds one daemon connection
  (`Daemon::link`): `subscribe` (`instances`, `roots`, `web`),
  `roots.list`, `instances.watch` on every root without an `error` (a
  refused watch is that root's error); `roots.changed` lists again,
  watching new roots and unwatching gone ones (their snapshots dropped).
  It keeps each root's latest `instances.snapshot`, rows as the daemon's
  JSON. A lost connection drops the snapshots, sets `daemon.connected`
  false with why (`the daemon closed the connection`, or the connect
  error), and is redialed after 500 ms, 1 s, 2 s, then every 5 s.
  `merge` gives one row per instance name, the first snapshot's,
  sorted by name (case-insensitive first), a row without `root` taking
  its watched root's; roots as `{root, sandboxes, error,
  snapshotError}`, `error` the root's own, else its watch's,
  `snapshotError` its latest snapshot's collection error (the runtime
  down, say).
- **Verbs.** `POST /api/actions {verb, instance}`: `verb` one of
  `start`, `stop`, `rebuild` and a non-empty `instance` (400
  otherwise), a row with a root (404), a verb `status::actions` offers
  (none for an instance without a container)
  for its state (409 `can't <verb> \`<name>\` while it's <label>`), no
  job running on it (`Busy`, 409); 202 `{job}`. `Jobs` runs each on its
  own connection (`Daemon::run_verb`, the client's `call_streaming`)
  with `{root, env, instance}`, `env` this process's whole environment
  but `TS_AUTHKEY` and `TS_AUTH_KEY` (`verb_env`: the auth key is the
  sidecar's alone),
  `force: true` for a rebuild. `output` appends to the job's text (the
  newest 256 KiB, cut at a character boundary) and goes to every
  stream; `progress` sets `phase`; the answer ends it `done` (exit 0) or
  `failed` with `devsandbox <verb>: <message>` and the exit its error's
  `data` carries. The last 50 jobs are kept, running ones always; ids
  count from 1.
- **Sessions.** `Sessions` polls `sessions.list` every 3 s, on one
  connection per poll, for the rows `status::terminal_ready` (running,
  no phase) with a root. Those on the host are asked for with the token of
  a device that has the permission, while one's event stream is open, and
  kept apart (`Shown`); `running` keeps a listing's `running` lines
  and `program_of`
  names what the page starts (`env TERM=… COLORTERM=…` then `zidane`, or
  the login shell's first 24 characters), else `other`. `state`'s
  `sessions` maps each instance with running sessions to them, oldest
  first (`sessions.list`'s order), each `{id, program, command, started}`
  (`command` space-joined as `session ls` renders it, `started` RFC 3339
  in UTC); an instance without any is absent. A failed listing
  keeps that instance's last sessions; a poll that can't connect changes
  nothing. `POST /api/sessions/end {instance, session}` (an id
  `<10 digits>-<4 hex>`, 400 otherwise; 404 an unknown instance; 403 one on
  the host, without the permission) calls
  `sessions.rm {root, instance, id}` (500 with its error) and asks for a
  poll at once (`refresh`; asked mid-poll, one more runs after it); 200
  `{ok: true}`. Both write bodies are JSON (400 otherwise) of at most
  4096 bytes (413).
- **The stream.** `GET /api/events` (`events::stream`): `state` with
  `{daemon: {connected, error}, roots, instances, jobs, sessions,
  hostTerminals: {allowed, command}}` (`Dashboard::state`, the page's
  `State`), made for the stream's own device: `sessions` has those on the
  host only while it has the permission, each job's output so far
  (`output`, `{job, data}`), then live: each output chunk at once, and
  `state` again 50 ms after the first change of a burst, once; `: ping`
  every 25 s. A stream subscribes to the `Hub` under the jobs' lock
  (`Jobs::subscribe`), as output is published under it, so each chunk
  arrives once. One that falls 4 MiB of output behind is ended (the
  page reconnects and gets it whole). It `follow`s its token:
  a changed permission sends `state` again, a revocation shuts its socket (`EventStream::shutter`) and ends it;
  a client gone is noticed within a second (`EventStream::hung_up`).

## Terminals

A WebSocket handshake on `/api/terminal` (a plain GET there is a 404
like any unknown route) is checked in this order, each refusal a bare
HTTP status before any upgrade: `Host` (421), `Origin` as for a write
(403: browsers let any page open a WebSocket to 127.0.0.1), a device
(401; 503 when it can't be verified, too many verifies included),
`parse_terminal` (`instance`, `session` a session id, `program` `shell`
or `zidane`, `cols` and `rows` 1 to 1000; 400), and a watched instance
`status::terminal_ready` (409; 403 one on the host, without the
permission). Then `ws::accept`, and `attach`:

- **The program.** `Exec` runs `<this binary> exec --from-elsewhere
  containers --session <id> -i -t -- @/<instance> env TERM=xterm-256color COLORTERM=truecolor
  <program>` (`exec_args`; `--` so neither the instance nor the program
  parses as a flag, `@/` so it is never another machine's; on the host
  `sandboxed`, and the program without the `env`, the PTY's own reaching it) on a PTY (`open_pty`, portable-pty) of the page's
  size, with this process's environment but `TS_AUTHKEY` and
  `TS_AUTH_KEY` (`pty_command`) plus `TERM=xterm-256color`, in
  `$HOME`. `<program>` is `zidane` or `exec`'s own login shell
  (`LOGIN_SHELL` is `commands::exec::SHELL_FALLBACK_CMD`), so a shell
  from here is the one the CLI opens. The session id is the page's: the
  same id reattaches. `exec` is a plain CLI client of the daemon: it
  asks for the bridge and records its attach the usual way, and starts
  no daemon while one answers, which it does for as long as `serve-web`
  runs.
- **Both ways.** A thread reads the PTY and sends text frames, holding
  a code point split across reads until it is whole (`whole_text`;
  invalid bytes become U+FFFD). The request's thread reads the page's
  messages: `{type: "input", data}` is written to the PTY, `{type:
  "resize", cols, rows}` (integers 1 to 1000) resizes it, anything else
  is ignored. Messages are at most 1 MiB (`ws::MAX_MESSAGE`). A quiet
  terminal stays open: the socket's pings are answered by the browser,
  and any frame resets its idle limit.
- **Ends.** The program's exit (the PTY at its end, the child reaped)
  closes the socket 1000 `exit <code>`. The page closing (or the socket
  failing) sends `exec` SIGHUP, then SIGKILL if it is still there after
  5 s (`GRACE`), and waits for the reader thread, which reaps it. A
  revoked device's terminal is closed 1008
  `device revoked`, one on the host 1008 `host terminals off` once the
  permission is withdrawn, and its `exec` hung up the same way; from the close
  on, nothing the page sends reaches the PTY. A spawn that fails closes
  1011 `can't start devsandbox exec: …` (120 characters at most).
- **Signals.** They go through `ChildSlot` to `exec`'s process group
  (portable-pty makes it a session leader). A hang-up asked for before
  `exec` exists (a revocation during the upgrade) is kept and sent the
  moment it spawns, and a socket already closed spawns nothing. Once a
  hung-up `exec`'s PTY has ended, its group is killed before it is
  reaped (its zombie keeps the id from being reused), so a process it
  left behind ignoring the hang-up goes too; then the slot forgets the
  group, so no signal reaches a recycled pid.

## HTTP

- **Listeners.** `serve` (`serve_with`, `serve_until`) accepts on a
  `TcpListener`, waiting at most 100 ms at a time for a connection so a
  `Stop` ends the loop and closes the port, the connections it accepted
  left to finish; `serve_unix_with` on a `UnixListener`, the Tailscale sidecar's (*The
  tailnet node*). Both run the `Handler` on a thread of its own per
  connection, blocking I/O like the rest of the daemon, over one
  `Stream` (`Tcp` or `Unix`). `Limits` caps the connections open at
  once (`max_connections`, 256, per listener): one past the cap gets a
  503 from the accept loop and is closed, with no thread. An accept
  error waits 50 ms and accepts again.
- **The sidecar's connections.** On the unix listener, a connection
  its `admit` check refuses is closed before anything is read or
  written, ahead of the cap. An admitted one's thread reads the
  preamble (`tailnet::read_preamble`) within `head_timeout`, then the
  head within a fresh `head_timeout`; a malformed preamble, one past
  512 bytes, or one that doesn't arrive in time closes the connection
  with no HTTP answer (its peer is the sidecar, not a browser). The
  bytes after the preamble's newline are the request, read as on TCP.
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
  `param` (a query parameter, `+` and `%XX` decoded as a form), `via`
  (`Via::Tcp` with the peer's `SocketAddr`, `Via::Tailnet` with the
  connection's `Preamble`), and `websocket` when the head is a
  handshake. The door's client address is the preamble's `address`
  for `Via::Tailnet`.
- **One request per connection.** Every answer says `Connection: close`;
  there is no keep-alive. The handler owns the connection (`Conn`) and
  answers with one `Response`, an `EventStream` or `ws::accept`; a
  dropped `Conn` closes unanswered. `Conn::hung_up` peeks the socket
  without blocking (`MSG_PEEK` on a unix one): an end of stream or an
  error is a client gone.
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
  message over `MAX_MESSAGE` (1 MiB),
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
