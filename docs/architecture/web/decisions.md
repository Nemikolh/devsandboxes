# Web dashboard decisions

The rules that shape the web dashboard, each with why and what was
rejected. How it works: [overview](overview.md).

## Local network in plain HTTP

The server listens on every interface and is reachable from any device
on the local network, in plain HTTP; terminals included.

- Why: the point is driving sandboxes, zidane included, from a phone on
  the same network, with nothing to install on either side.
- Cost: anyone who can watch the network (shared or public Wi-Fi) can
  take a device's cookie in transit, good until that device is revoked,
  and with it act on every sandbox,
  terminals included: a shell where the real tokens of the mounted
  credentials live. The dashboard is for a network you trust.
- Rejected: `127.0.0.1` only (no phone); an opt-in flag for the network
  (chosen against: the network is the common case); terminals off for
  network devices (chosen against: zidane on the phone is the goal);
  HTTPS with a self-signed certificate (phones warn, and a WebSocket to
  one is refused until the page's certificate is trusted by hand);
  Tailscale (`tailscale serve` gives HTTPS and keeps it to your devices,
  but needs Tailscale on both ends, and isn't installed everywhere).
- Code: `src/web_server/serve.rs` `run`, `src/web_server/security.rs`
  `host_allowed`

## Behind serve, the host decides

Behind `tailscale serve`, a request whose `Host` is the tailnet name
came through serve: its `Origin` must be `https://<Host>`, its cookies
are `Secure`, and its client address is serve's `X-Forwarded-For` when
the peer is loopback.

- Why: serve passes the browser's `Host` on and sets `X-Forwarded-For`
  itself, replacing the browser's, so for serve's traffic the limits
  count per device rather than all under loopback, and a pairing names
  the device's address; the tailnet name is only reached in HTTPS,
  through serve.
- Cost: anything reaching the loopback port (another local user, a
  container through Docker Desktop's host access) can send the tailnet
  `Host` with any `X-Forwarded-For`, picking its own address: it
  sidesteps the per-address limits (verifies, pairing waits, the
  daemon's pairing caps) and shows a forged address in the pairing
  notification. Accepted: the typed code and the device cookie still
  gate everything, and the address is only a hint.
- Rejected: trusting `X-Forwarded-Proto` or `X-Forwarded-Host` (anything
  reaching the loopback port can send them, and the `Host` already says
  it); `X-Forwarded-For` from a non-loopback peer (serve connects over
  loopback; a network client would pick its own address).
- Code: `src/web_server/security.rs` `through_serve`, `same_origin`,
  `client_address`

## No sign-in by Tailscale identity

Serve's `Tailscale-User-*` headers are never read: pairing stays the
only way in.

- Why: anything reaching the loopback port, a container through Docker
  Desktop's host access included, can send the headers, and a forwarded
  address can't be checked against the connection.
- Rejected: letting the tailnet owner's devices in unpaired by
  `Tailscale-User-Login`.
- Code: `src/web_server/security.rs`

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
code on this machine (the dashboard's pairing modal, or `devsandbox web approve <code>`). The browser then holds its own device token, as a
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
decided), not as one more kind of permission request.

- Why: a permission request is built around an instance, a credential
  and a scope, none of which a pairing has; and a pairing is decided by
  a typed code, not a yes/no.
- Rejected: a new `AskKey` kind (every ask field would be empty or
  bent, and the Inbox and access flows would have to skip it).
- Code: `src/web_devices/pairing.rs` `Pairings`, `Pairings::decide`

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
