# Web over a Tailscale socket: serve the dashboard on a unix socket only tailscaled reaches

Status: explored, not agreed. Adds an opt-in reach beside `tailscale`
([where it is reached](../../architecture/web/decisions.md#where-it-is-reached)).

Today the `tailscale` reach runs `serve-web` on `127.0.0.1:<port>` and has
`tailscale serve` proxy to it (`src/serve/tailscale.rs` `Tailscale::serve_on`).
Anything that can reach that loopback port can also send the tailnet `Host`
and any `X-Forwarded-For`. That includes another local user, any local
process, a browser page on this machine, and a container that has host
access (Docker Desktop). Such a sender gets past the per-address limits and
puts a forged address or node name in the pairing notification
([behind serve, the host decides](../../architecture/web/decisions.md#behind-serve-the-host-decides)).
The typed code still decides who gets in, so this is accepted today, but
the door is open to more than it should be.

`tailscale serve` can proxy to a unix socket (`unix:<path>`). A socket in a
private directory is reachable only by its owner and by root, and tailscaled
runs as root. Behind such a socket, everything that connects came through
serve.

## Goal

- A new reach, `tailscale-socket` (name open), where `serve-web` listens
  only on a unix socket in the daemon's private socket dir and `tailscale
  serve` proxies `https://<machine>.<tailnet>.ts.net:<port>/` to it.
- Offered on Linux whenever the `tailscale` CLI is there. On macOS, offered
  only when the open-source `tailscaled` runs: the App Store and Standalone
  apps can't reach the socket (below).
- Opt-in: setting the rule needs root, which the daemon never has. Pairing
  stays the only way in.

## Where it works

| platform | Tailscale | `serve unix:` | offered |
|---|---|---|---|
| Linux | `tailscaled` (root) | yes, set with root | yes |
| macOS | open-source `tailscaled` (Homebrew, GitHub; root, no sandbox) | yes, set with `sudo` | yes |
| macOS | Standalone (system extension) | no: [v1.106.5](https://tailscale.com/changelog) dropped it; before that the sandbox refused the dial ([tailscale#21900](https://github.com/tailscale/tailscale/issues/21900)) | no |
| macOS | App Store (network extension) | only inside Tailscale's group container, measured on 1.102.3 before the root rule; writing there raises a macOS "access another app's data" prompt | no |

Unix-socket targets need root since TS-2026-005. Tailscale ≥ 1.104.4
(TS-2026-016) also checks the backend path again on each connection.

## How it works

### `serve-web` on a socket

- `--reach tailscale-socket` binds `<socket dir>/web.sock`
  (`endpoint::socket_dir`, the dir the daemon's socket is in: private,
  `$XDG_RUNTIME_DIR/devsandbox` or the state dir) and no TCP port.
  Binding uses the daemon socket's own approach: remove a stale socket,
  bind, set 0600.
- `http::serve` takes a listener over either TCP or a unix socket. The
  peer is either a `SocketAddr` or a unix peer.
- Each accepted connection's peer uid (`endpoint::peer_uid`) must be 0,
  meaning tailscaled; any other peer is closed without an answer. This
  backs up the directory's mode: the owner itself has no business on this
  socket either.
- On this listener every request came through serve. `Host` must be the
  tailnet name (421 otherwise), `Origin` must be `https://<Host>`, cookies
  are `Secure`, and the client address is `X-Forwarded-For`, which serve
  sets and overwrites. `security::through_serve` and
  `security::client_address` take the listener's kind instead of
  inferring it from `Host` and a loopback peer.
- `tailscale whois` on that address names the device as a fact, not a
  hint.

### The rule, set by the user's terminal

The daemon has no terminal and never runs `sudo`. The client that starts
the reach sets the rule instead:

- `devsandbox web start --reach tailscale-socket` prints the exact command,
  then runs `sudo <absolute tailscale path> serve --bg --https=<port>
  unix:<socket dir>/web.sock`, so `sudo` prompts in the user's terminal.
  If `sudo` fails or the user declines, the command stays printed so the
  user can run it.
- The TUI's Devices tab does the same: it suspends the screen, runs `sudo`,
  then redraws, as for `$EDITOR`. Without a terminal (`pkexec` an option on
  a desktop) it shows the command to run.
- `web stop` and a switch away from this reach offer `sudo … --https=<port>
  off` the same way. Declined, the rule stays and serve answers 502.
- `--bg` rules survive tailscaled and machine restarts, so root is needed
  once per machine, not per daemon start. A handoff or a restart binds the
  same path again, with no root.

### The daemon checks the rule

- Readiness for this reach is the `tailscale` reach's
  (`Tailscale::readiness`: connected, certificates on, a DNS name), plus
  `tailscale serve status --json` showing the web port proxying to exactly
  `unix:<socket dir>/web.sock`. Reading the serve config needs no root.
- Each case gets its own `why`: no rule, a rule on that port pointing
  elsewhere (the user's own, or a socket dir that moved), or a Tailscale
  version older than 1.104.4.
- The daemon runs no `serve_on` or `serve_off` for this reach;
  `web.start` with no rule fails with the command to run. A saved
  `tailscale-socket` whose rule went missing fails each run with why, and
  never falls back, as `tailscale` does today.

### On macOS, which Tailscale is running

Offer the reach only when the CLI talks to the open-source `tailscaled`.
Candidates to measure on a Mac:

- `tailscale debug hostinfo`'s `Package` (empty for `tailscaled`;
  `appstore` or `macsys` for the apps, per Tailscale's source);
- the CLI's own path: anything but `tailscale::APP_CLI` and the Standalone
  launcher, with a root-owned LocalAPI socket at `/var/run/tailscaled.socket`.

## Benefits

- **No forging behind serve.** Only tailscaled can connect, so the tailnet
  `Host`, `X-Forwarded-For` and serve's headers are what serve set. The
  per-address limits count real devices, and the pairing notification's
  address and node name are facts.
- **No TCP port for the dashboard on this machine.** Other local users, any
  local process, every container (any runtime, any network mode) and a
  browser page on this machine probing localhost ports reach nothing.
  Today all of these reach `127.0.0.1:<port>`.
- **No `tailscale set --operator` on Linux.** The one-time `sudo` replaces
  it for this reach.
- **The rule outlives the daemon on purpose**, so a handoff never removes or
  races it.
- **Identity headers could be trusted.** Serve's `Tailscale-User-*`
  headers would be real on this listener, which would make sign-in by
  tailnet identity possible later. That isn't part of this plan: pairing
  stays the only door.

## Drawbacks

- **Root, once and on stop.** It's a `sudo` prompt the daemon can't
  drive. Users without `sudo` rights, and headless setups with no terminal
  when it's started, can't use the reach. A declined `off` leaves a rule
  answering 502.
- **The rule outlives devsandbox.** An uninstall leaves it in place, and
  only `tailscale serve --https=<port> off` or `tailscale serve reset`
  removes it. A user's `reset` removes it silently. The daemon's check
  notices, but only at the next start or `web.status`.
- **A wrong target is dangerous.** A rule pointing at the daemon's own
  socket in the same dir would put the daemon's API on the tailnet,
  reaching tailscaled as root. Only the daemon checks a few methods by the
  peer's uid (`ConnState::own_user`), so most of the API would answer. The
  command is built by devsandbox, never typed, and the daemon checks that
  the target is exactly `web.sock`. A user editing it by hand is out of
  reach.
- **Most Macs can't use it.** The App Store and Standalone apps are the
  common installs, so on macOS this reach is rare and the `tailscale`
  reach's caveats stay. That means two Tailscale paths to keep working and
  tested: `sh` stand-ins for `tailscale` as today, plus a stand-in for
  `sudo`.
- **The socket path is part of the rule.** It moves if `$XDG_RUNTIME_DIR`
  is unset in one session and set in another (an ssh login without
  systemd-logind falls back to the state dir). The rule then points at
  nothing until it is set again. macOS caps socket paths at 104 bytes.
- **This machine's browser goes through the tailnet too**, since there is
  no loopback listener. The dashboard needs Tailscale up even on this
  machine, unless the user switches to `machine`.
- **Tailscale version floor.** Before 1.104.4, serve dialed unix backends as
  root without checking the path again on each connection. The reach
  should refuse older versions, which means one more CLI call
  (`tailscale version`) in readiness.

## Open questions

- **The reach's name**: `tailscale-socket`, or `tailscale` with a socket
  mode chosen where it's available.
- **Default**: prefer this reach over `tailscale` once its rule is in
  place? A default that needs `sudo` can't be picked on its own the first
  time.
- **A loopback listener for this machine** beside the socket, with no
  tailnet `Host` admitted on it, so the dashboard works offline. That
  brings back a loopback door that pairing requests can reach.
- **macOS detection**: which of the candidates above holds on a real Mac
  with each variant installed.

## Steps

1. **`serve-web` on a socket.** The listener abstraction, the peer-uid
   check, and the door's rules keyed on the listener
   (`security::through_serve`, `client_address`, `host_allowed`), with
   tests over a real socket pair.
2. **The reach in the daemon.** `WebReach` and `[web] reach`, `choices` per
   platform, and readiness reading `tailscale serve status --json` and the
   version, with `web.status`'s `why` for each case. The wire's reach
   values go in `npm/devsandboxes/index.d.ts` and `docs/reference/api.md`.
3. **The rule from the CLI and the TUI.** `web start --reach
   tailscale-socket` and `web stop` running `sudo` or printing the command,
   the Devices tab's suspend-and-run, and `skills/devsandbox-cli/SKILL.md`.
4. **macOS.** Detect the open-source `tailscaled` and offer the reach
   there.

Each step updates `docs/architecture/web/` (the door, supervision, the
decisions *Behind serve, the host decides* and *The daemon runs serve on
its own port*) and `docs/status.md`. For this reach, step 2 closes the
forged-`X-Forwarded-For` limitation.
