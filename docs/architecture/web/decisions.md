# Web dashboard decisions

The rules that shape the web dashboard, each with why and what was
rejected. How it works: [overview](overview.md).

## Where it is reached

Reaches are toggles, any combination of them, at least one: `local`
(`127.0.0.1`), `network` (the LAN address only, plain HTTP) and
`tailscale` (HTTPS on `https://devsandbox-<machine>.<tailnet>.ts.net/`,
the tailnet's devices only, wherever they are). Each reach that is on is
a listener of its own; one that is off opens nothing. With nothing saved
the default is `tailscale` alone once the dashboard's own tailnet node
has logged in on this machine, else `local` alone. With `tailscale`,
`serve-web` runs that node itself through the Tailscale sidecar
(`devsbts`, a userspace tsnet node of its own); `web.start` never waits
for it: the run starts, and the node reports its state (a login URL on
its first start, connecting, HTTPS certificates off, ready). It never
falls back to another reach. Terminals are reached on all three.

- Why: the point is driving sandboxes, zidane included, from a phone.
  Tailscale gives HTTPS with a trusted certificate and reaches the phone
  away from the local network; without it, the local network in plain
  HTTP still works with nothing to install, and `local` serves this
  machine's browser alone. A set, not one choice: the user wants
  `tailscale` without `127.0.0.1` answering, and `127.0.0.1` without
  the LAN; since each listener is its own door (*The listener decides,
  never a header*), one more reach adds its own exposure and nothing to
  the others'. The default opens nothing on the LAN unless asked. A
  silent fallback would open plain HTTP where the user chose HTTPS. A
  node of its own rather than the machine's Tailscale: nothing on this
  machine reaches its listener but through the tailnet, so no local
  process can forge a tailnet request (the peer's address is the
  connection's and its node `WhoIs`'s, never a header); it needs no root
  and no serve rule to set, race on a handoff or leave behind; and it
  works on every Mac whichever Tailscale app is installed, and with none.
  The default waits for a first login because a node never logged in
  asks the user for one: a start without reaches must just work.
- Cost: with `network` on, anyone who can watch the network (shared or
  public Wi-Fi) can take a device's cookie in transit, good until that
  device is revoked, and with it act on every sandbox, terminals
  included: a shell where the real tokens of the mounted credentials
  live. That reach is for a network you trust, and the TUI asks before
  starting it. `tailscale` needs MagicDNS and HTTPS certificates on in
  the tailnet, which puts the node's name in public Certificate
  Transparency logs; the node is one more device in the tailnet, logged
  in once per machine, under device approval, key expiry and the
  tailnet's ACLs like any other (a tailnet where a new device can't join
  is left with `network` or `local`); and its Tailscale is the one
  devsandbox was built with, updated only by a devsandbox release.
- Rejected: one choice among the three (`tailscale` and `network` then
  opened `127.0.0.1` too, wanted or not, and nothing gave the LAN
  without it); `network` on `0.0.0.0` (every interface open, the
  tailnet's and a VPN's included); `local` implied by `network` or
  `tailscale` (a listener the user didn't ask for); `127.0.0.1` only
  (no phone); terminals off for network devices (chosen against: zidane
  on the phone is the goal); HTTPS with a self-signed certificate
  (phones warn, and a WebSocket to one is refused until the page's
  certificate is trusted by hand); falling back to `network` (above);
  the machine's `tailscale serve` proxying to a loopback port (anything
  reaching that port could forge the tailnet `Host` and
  `X-Forwarded-For`, the serve rule was node-wide state to set and
  remove, and a daemon killed outright left it answering 502); serve to
  a unix socket instead (such targets are root-only since TS-2026-005,
  and the macOS App Store and Standalone apps refuse them); linking
  tsnet into the binary as `libtailscale` (cgo against musl for the
  Linux releases, the Go runtime inside `serve-web`, and no TLS listener
  or `WhoIs` without a Go shim anyway); a pure-Rust node
  (`tailscale-rs`), for now: it is experimental and doesn't yet fetch
  HTTPS certificates, answer `WhoIs` or connect directly.
- Code: `src/daemon_config.rs` `WebReaches`; `src/serve/web.rs`
  `default_reaches`, `choices`, `Node`; `src/devsbts.rs` `logged_in`;
  `src/web_server/serve.rs` `ReachSet`, `start_sidecar`; `devsbts/`

## The auth key from the config wins

`[web] tailscale-auth-key` reaches the sidecar as `TS_AUTHKEY` in
`serve-web`'s environment, `tailscale` runs only. A `TS_AUTHKEY` (or
`TS_AUTH_KEY`) the daemon was started with is taken out of its
environment before it starts a thread and used only when the config has
none; the config's wins when both are set. Nothing else gets the key:
not the daemon's other children, nor the verbs and terminals the
dashboard runs (`serve-web` strips both names from their environment).

- Why: the config is what the user set for this dashboard; an
  environment variable is often left over from another tool's setup.
  The environment, not a flag: argv is readable by any process on the
  machine (`ps`). The daemon's children (verbs running repo lifecycle
  commands on the host, terminals into containers) have no use for the
  key, and any of them could leak it. Removing it from the environment
  is only sound single-threaded, which `serve` is at its first line.
- Rejected: the environment winning (a stale shell variable would beat
  the file the user just edited); `--auth-key` on `serve-web` or
  `devsbts` (argv); a key file the sidecar reads (one more secret file
  to guard, for no gain over the config the guard already covers);
  stripping the names at each place the daemon spawns (many places, and
  one missed leaks it).
- Code: `src/serve/daemon.rs` `take_inherited_auth_key`;
  `src/daemon_config.rs` `auth_key`; `src/serve/web.rs` `serve_web`;
  `src/web_server/serve.rs` `verb_env`; `src/web_server/terminal.rs`
  `pty_command`

## A port in use moves the run, not the config

A run after a failed one listens on the first port from the saved one
(up to 20 above) free on every TCP listener its reaches open, `127.0.0.1`
and the LAN address (none with `tailscale` alone: the saved port); the
first run of a start always tries the saved port, and the config is
never rewritten.

- Why: another process on the web port (another daemon's server, a dev
  build's) left the server restarting forever with no address and no
  QR code. Trying the saved port first gives a handoff's old child the
  first backoff to let it go, and keeping the config brings the server
  back to its usual address at the next start. One port for every
  listener keeps one address shape (`<host>:<port>`) across reaches.
- Cost: a run that moved has another address until it restarts; a
  phone paired there pairs again only if the host name changes, not the
  port (cookies are per host name). A LAN address that changes to one
  whose port is taken leaves the network listener off until the port
  frees (tried again every 5 s).
- Rejected: an OS-picked port (a new address on every move); `serve-web`
  picking and reporting its port (a parsed banner line); writing
  the moved port to the config (a transient clash would stick); a port
  per listener (each reach's address would drift on its own).
- Code: `src/web_server/serve.rs` `free_port`, `LanListener`;
  `src/serve/web.rs` `Inner::run_once`

## The listener decides, never a header

Each reach is a listener of its own, and each listener is its own door.
On TCP the client is the peer, a write's `Origin` is `http://<Host>`,
cookies aren't `Secure`, and the `Host` names the local address the
connection arrived on (the accepted stream's, in `Via::Tcp`): on
`127.0.0.1` a loopback name (`127.0.0.1`, `localhost`, `[::1]`), on the
LAN address that address. `network` binds the LAN address alone, never
`0.0.0.0` and never the tailnet range. On the Tailscale sidecar's unix
listener every request came through the node: the `Host` is the node's
DNS name, the `Origin` `https://<that name>`, cookies are `Secure`, and
the client address and device name are the sidecar's preamble's. No
forwarded header is read anywhere.

- Why: the unix listener admits the sidecar's pid alone, so what
  arrives there is a tailnet peer whose address the connection gave and
  whose node `WhoIs` gave;
  anything else can reach a TCP port and send any header, so a header
  decides nothing. The address a connection arrived on is the kernel's,
  so the door needs no list of this machine's addresses: a loopback
  name sent to the LAN listener, or the LAN address to `127.0.0.1`, is a
  request for another listener, and a tailnet name on TCP is never the
  node's traffic. Binding the LAN address alone keeps each reach off
  unless asked: `network` doesn't open `127.0.0.1`, nor the tailnet
  interface's address to tailnet peers outside the node.
- Rejected: admitting the tailnet `Host` on a TCP listener with
  `X-Forwarded-For` as the client (the `tailscale serve` front: anything
  reaching the port, another local user or a container through Docker
  Desktop's host access, could pick its own address and sidestep the
  per-address limits); trusting `X-Forwarded-Proto` or
  `X-Forwarded-Host`; one listener on `0.0.0.0` admitting every own
  address read from `getifaddrs` (every interface open, the tailnet's
  and a VPN's included, and the door's list a cache of the interfaces
  rather than the connection's own address).
- Code: `src/web_server/app.rs` `App::host_allowed`, `App::same_origin`,
  `App::client`, `App::secure`; `src/web_server/security.rs`
  `host_allowed`, `node_host`, `node_origin`, `client_address`;
  `src/web_server/http.rs` `Via`; `src/web_server/network.rs`
  `in_tailnet_range`

## No sign-in by Tailscale identity

A tailnet identity (the preamble's node, from `WhoIs`) names the device
in a pairing request and never lets it in: pairing stays the
only way in.

- Why: through the node the identities are real, but every device
  logged into the user's Tailscale account (a forgotten laptop, a stolen
  phone not yet removed) would reach the terminals, and access would be
  revoked in Tailscale's admin console rather than the Web UI tab.
- Rejected: letting the tailnet owner's devices in unpaired by their
  login.
- Code: `src/web_server/app.rs` `pairing_name`;
  `src/web_server/devices.rs` `node_device_name`

## Terminals outlive their route

Each open tab's terminal (xterm.js and its WebSocket) lives in a store
outside the component tree; the terminal route attaches its element to
the page and detaches it on leaving. Only the shown terminal is in the
page.

- Why: switching tabs keeps the connection and the scrollback, with
  nothing to redraw. Remounting would reconnect on every switch: a
  reattach gets only the program's redraw (a shell redraws its prompt,
  not its scrollback), and before the helper held its redraw nudge, a
  blank screen.
- Rejected: every tab mounted and hidden in the page (all terminals
  stacked in one view, and xterm.js measures nothing in a hidden box, so
  a tab first shown hidden drew blank); a remount per switch (above).
- Code: `Terminals`, `LiveTerminal`, `TerminalView`

## Devices paired by a typed code

Every browser is a device of the daemon's. A new one opens the plain
address and shows a 6-digit code; it is let in once someone types that
code on this machine (the dashboard's pairing modal, opened from the request's Inbox thread or the Web UI tab, or `devsandbox web approve <code>`). The browser then holds its own device token, as a
cookie, until that device is revoked.

- Why: no secret is ever in a URL, a QR code or terminal scrollback, so
  a photo of a screen or a shared link lets no one in. Each device has
  its own token, so one is revoked without logging out the others, and
  devices are the daemon's, so they survive a restart of the web server.
  The 6 digits aren't the credential: they only match the approval to
  the device by eye, since anyone on the network can open a request at
  the same moment. The token goes to the holder of the request's secret
  alone, kept in that browser's `HttpOnly` cookie, so guessing a code
  gets nothing.
- Rejected: the run's token in a printed link (in scrollback, shared by
  every browser, none revocable alone, all logged out on restart);
  one-time pairing links in a QR code (the link is the credential while
  it lives, and it still sets the shared run token); a yes/no approval
  (it can't tell two requests opened at once apart); approving from a
  paired browser (a stolen cookie could pair more devices: approving
  stays with this machine).
- Code: `src/web_server/devices.rs` `Devices`, `device_name`,
  `web/src/pairing.ts` `pair`, `src/web_devices/pairing.rs` `Pairings`

## Pairing requests are their own registry

Pending pairing requests live in `Pairings`, a small registry modelled
on the credential broker's asks (an id, a notification, pending then
decided), not as one more kind of permission request. The Inbox mirrors
it as ask threads of their own kind (`HostAsk::Pairing`, owned by
`inbox::HOST_OWNER`): the registry stays the truth and `Pairings::decide`
the one answer path; a thread's buttons open the code field or deny.

- Why: a permission request is built around an instance, a credential
  and a scope, none of which a pairing has; and a pairing is decided by
  a typed code, not a yes/no. Mirroring it in the Inbox puts it where the
  user answers the host's other questions, seen by every client, while
  the code is still typed on this machine.
- Rejected: a new `AskKey` kind (every ask field would be empty or
  bent, and the Inbox and access flows would have to skip it); a
  dashboard modal that opens by itself when a request arrives (it takes
  over whatever the user is doing, and a keystroke meant for something
  else can land in the code field).
- Code: `src/web_devices/pairing.rs` `Pairings`, `Pairings::decide`,
  `Pairings::listing`, `src/serve/daemon.rs` `Shared::sync_pairing_asks`

## The daemon serves the web dashboard

The web server is `devsandbox serve-web`, a child process the daemon
runs from its own binary while `[web] enabled`, restarting it with a
backoff when it dies and stopping it on `devsandbox web stop` and on its
own exit.

- Why: a bug or a crash in the network-facing server, which parses what
  any device on the network sends, stays out of the daemon, which holds
  the credentials and every bridge; the child is only a client of the
  socket. One place starts it, so it comes back with the daemon after a
  restart or a handoff, and while it runs it holds the daemon (no idle
  exit under an open page). Its stdin is the daemon's, so it never
  outlives it, not even a `SIGKILL`.
- Rejected: a thread in the daemon (a crash or a stuck lock there takes
  the daemon down, and the server's dependencies grow the daemon's
  surface); a server spawned by the TUI (it would live only while a TUI
  is open); a Node server (it needs Node and a checkout); a separate
  service unit (a second thing to install and keep in step with the
  daemon's version, and nothing to stop it when the daemon goes).
- Code: `src/serve/web.rs` `Web`, `src/serve/daemon.rs` `start_web`,
  `src/web_server/serve.rs` `run`

## The sidecar keeps only the Tailscale it uses

The sidecar is built with every Tailscale feature compiled out
(`ts_omit_*` tags) except those tsnet needs (`netstack`) and five:
`acme` (the HTTPS certificate `ListenTLS` serves), `ipnbus`
(`WatchIPNBus`, the status lines), `nattraversal` (direct connections
to the phone), `useproxy` (reaching Tailscale's control server from
behind an HTTP proxy) and `bakedroots` (fallback roots for that
connection where the system has none).

- Why: `build.rs` embeds the sidecar in every `devsandbox` binary, and
  the cut takes it from 7.3 MB to 5.6 MB compressed (22.7 MB to 17.7 MB
  extracted) on linux-amd64. Code compiled out is code the node can't
  expose: SSH, Taildrop, serve and funnel, exit nodes, routes, the web
  client, the PeerAPI server and log upload are gone, not just unused.
  The tags come from Tailscale's `featuretags`, so a feature a
  Tailscale update adds is compiled out until it is named here. Vet,
  tests and `govulncheck` run with the same tags, on what ships.
- Cost: a Tailscale feature the node turns out to need fails at run
  time, not at build: each one added back is named in
  `scripts/devsbts-tags.sh`.
- Rejected: tsnet's bare minimum (no HTTPS certificate, and without
  `useproxy` no control server from behind a proxy, as in a sandbox);
  keeping `portmapper` (UPnP, NAT-PMP and PCP port mapping, 125 KB:
  STUN hole punching still makes direct connections, and the relays
  carry the rest) and `dns` (it only
  resolves names for the node's own dials, and the sidecar dials none;
  the certificate domains come from the netmap); UPX (it breaks the
  darwin/arm64 code signature `build.rs` keeps byte for byte, and zstd
  already compresses the embedded copy);
  zstd's `--ultra -22 --long` over level 19 (a few KB).
- Code: `scripts/devsbts-tags.sh`, `scripts/build-devsbts.sh`,
  `.github/workflows/ci.yml` (`devsbts`)
