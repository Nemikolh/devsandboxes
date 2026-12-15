# Web over Tailscale: choose where the web dashboard is reached

Status: agreed; in progress.

The daemon runs the web dashboard ([web](../../architecture/web/overview.md),
[devices](../../architecture/web/devices.md)) in plain HTTP on `[web] listen`, every
interface by default. Whoever can watch the network can take a paired
device's cookie in transit, terminals included, and a phone away from the
local network can't reach it at all. `tailscale serve` fixes both: HTTPS
with a trusted certificate, reachable from the user's tailnet devices
only, wherever they are.

## Goal

- Starting the web server picks where it is reached: this machine, the
  network, or Tailscale. Tailscale is offered only when it is installed,
  and is the default when it is ready.
- With Tailscale, the daemon runs `tailscale serve` itself and the
  dashboard is `https://<machine>.<tailnet>.ts.net:7690/`; the network
  door is closed.
- Pairing stays the only way in, whatever the reach.

## Reach

| reach | listens on | transport | address |
|---|---|---|---|
| `machine` | `127.0.0.1` | plain HTTP, loopback | `http://127.0.0.1:7690/` |
| `network` | every interface | plain HTTP | `http://<lan address>:7690/` |
| `tailscale` | `127.0.0.1`, fronted by `tailscale serve` | HTTPS, tailnet devices only | `https://<machine>.<tailnet>.ts.net:7690/` |

- **One choice, not a set.** With the network open in plain HTTP, HTTPS
  on the tailnet adds no safety, and one address keeps one QR code.
- **`[web] reach` replaces `listen`** in `daemon.config.toml`
  (`daemon_config::WebConfig`); `Reach` in `web_server::serve` follows it,
  `serve-web --reach machine|network|tailscale [--tailnet-name <name>]`
  replacing `--listen`: listening on one chosen address goes. Unset, a start picks `tailscale` when it is
  ready, else `network`; every start writes the reach it used, so later
  starts and daemon restarts keep it.
- **`tailscale` not ready never falls back to `network`**, which would
  silently open plain HTTP: `web.start` refuses at once with why; a
  saved one at the daemon's start is wanted, and each run fails with
  why until Tailscale is ready.

## Is Tailscale ready

The daemon runs `tailscale status --json` (the CLI on `PATH`, else the
macOS app's bundled `/Applications/Tailscale.app/Contents/MacOS/Tailscale`)
each time `web.status` is asked, so enabling HTTPS in the admin console
shows at the next look:

- no CLI: the choice isn't offered;
- `BackendState` isn't `Running`: offered, unavailable, "Tailscale isn't
  connected";
- `CertDomains` is empty: offered, unavailable, "HTTPS certificates are
  off in your tailnet: enable them at login.tailscale.com/admin/dns"
  (MagicDNS on, then HTTPS Certificates; the machine's name then shows
  in public Certificate Transparency logs);
- otherwise ready, its address from `Self.DNSName`.

The runner is injectable, `sh` standing in for `tailscale` in tests: no
CI job has a tailnet.

## The daemon runs `tailscale serve`

- With reach `tailscale`, once the child is up: `tailscale serve --bg
  --https=<port> http://127.0.0.1:<port>`. On stop or a change of reach:
  `tailscale serve --https=<port> off`.
- Its own HTTPS port (`[web] port`, 7690), never 443: the user's other
  serve config is node-wide and left alone, and only the rule the daemon
  set is removed. To check on a real tailnet: serve on the tailnet
  address and `serve-web` on `127.0.0.1` sharing the port number.
- A handoff's new daemon sets the rule again (idempotent). A daemon
  killed outright leaves it pointing at nothing (serve answers 502)
  until the next start.
- `tailscale serve` without HTTPS enabled prints a link and waits; the
  readiness check runs first, so the daemon never runs it unready.

## The door behind serve

`serve-web` (`web_server::security`, `web_server::app`) gets the tailnet
name with its reach:

- `host_allowed` admits it. Serve passes the original `Host` through
  (`r.Out.Host = r.In.Host` in tailscale's `ipn/ipnlocal/serve.go`), so
  no `X-Forwarded-Host` is read.
- A request whose `Host` is the tailnet name came through serve:
  `same_origin` wants `https://<host>` for it, `http://<host>` for every
  other host; its device and pairing cookies get `Secure`. The scheme
  follows the host, so no `X-Forwarded-Proto` is trusted.
- `client_address` for such a request is its `X-Forwarded-For` (serve
  sets it, replacing any the client sent, to the caller's tailnet
  address) rather than the loopback peer, so the limits on the open door
  count per device again, and the pairing notification shows the
  device's address.

## The device's name

`webPairing.open` names a device from `tailscale whois <address>` when
the address is a tailnet one (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`):
"Sam's iPhone · Safari", the User-Agent's browser after the node's name.
Anything on this machine can forge `X-Forwarded-For`, so the name and
the address are hints: the typed code is what binds the approval, as on
the network.

## No sign-in by Tailscale identity

Serve adds `Tailscale-User-Login`, which could let the owner's devices in
unpaired. Rejected: anything reaching the loopback port, a container
through Docker Desktop's host access included, can send the header, and
a forwarded address can't be checked against the connection. Pairing
stays the only door.

## Changing reach

A switch restarts the child and turns serve on or off. A cookie is per
host name, so devices pair again on the new address; the old entries
stay listed until revoked. The picker says so before switching.

## TUI

On the Devices tab, `s` opens a picker on the last reach: each choice
with its address; `tailscale` greyed with why when it isn't ready,
absent without the CLI; `network` confirming plain HTTP before it
starts. While running, `e` opens it again to switch. The "off" line
(`tui::app::devices`) names the reach a start would use.

## Daemon API and CLI

- `web.status` carries the choices: reach, available, why, address; and
  the reach running.
- `web.start {reach}`; no reach starts the saved one, or the default.
- `devsandbox web start [--reach machine|network|tailscale]`, failing
  with the same why the TUI shows.

Wire structs mirrored in `npm/devsandboxes/index.d.ts`, documented in
`docs/reference/api.md`; the flag in `skills/devsandbox-cli/SKILL.md`.

## Steps

1. **Reach without Tailscale.** `[web] reach` (`machine`, `network`) in
   place of `listen`, `web.status` choices, `web.start {reach}`, `web
   start --reach`, the Devices tab's picker and `e`.
2. **Tailscale.** The readiness check, the daemon running `tailscale
   serve` on and off, the door behind serve (`host_allowed`,
   `same_origin`, `Secure`, `X-Forwarded-For`), the `whois` name, and
   `tailscale` as the default when ready.

Each step updates its area's docs and `docs/status.md`. Step 2 rewrites
the web decision [Local network in plain
HTTP](../../architecture/web/decisions.md#where-it-is-reached) as
Tailscale by default and the network in plain HTTP without it, and adds
"No sign-in by Tailscale identity"; it closes the plain HTTP and
away-from-the-network limitations in `docs/status.md`.
