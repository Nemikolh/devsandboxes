# Web pairing: the daemon serves the web dashboard, devices pair by a code

Status: agreed; step 1 done (devices and pairing in the daemon, the CLI, the Node server pairing through them), step 2 done (the TUI's Devices tab and pairing modal), step 3 done (`serve-web` in Rust, supervised by the daemon), step 4 next.

Today the web dashboard ([web](../../architecture/web/overview.md)) is a
Node server started by hand (`pnpm start`) from a checkout. It lets a
browser in with the run's token in a printed link (`/?token=…`) or a
one-time pairing link in a QR code (`Pairings`, `web/server/pairing.ts`).
Both set the same cookie, the run's token, held in memory: every browser
shares it, none can be revoked alone, a restart logs every device out,
and the token sits in terminal scrollback and passes through the address
bar.

## Goal

- The daemon runs the web server, started and stopped from the TUI or
  the CLI, served by Rust: no Node, no checkout.
- A device opens the plain address and shows a 6-digit code; you approve
  it by typing that code in the TUI or the CLI (the device authorization
  pattern: a TV showing a code to enter elsewhere).
- Paired devices are the daemon's: they survive restarts, and the TUI
  and the CLI list, rename and revoke them.

## The daemon runs the web server

- **A child of the same binary.** The daemon runs `devsandbox serve-web`
  (hidden, `--in-process`), restarting it with a backoff if it dies and
  stopping it on `web stop`. A bug or a crash in the network-facing
  server stays out of the daemon. The child is a local client of the
  daemon's socket, like the Node server today, and uses the methods below.
- **Rust, on what the tree has.** HTTP heads with `httparse` as
  `broker::head` parses them, WebSockets from `broker::websocket`,
  terminals on `portable-pty` running `devsandbox exec --session …` as
  the Node server does (`execArgs`). Routes as today: the event stream
  (state and job output), actions, session end, terminals, the page.
- **The page stays Preact,** built by Vite. `scripts/build-web.sh` builds
  `web/dist` into `target/web/`, which `build.rs` embeds, as the helper
  is (`scripts/build-devsbd.sh`); `build.rs` never builds it. A binary
  built without it answers the page with how to build it.
- **On, off, where.** `daemon.config.toml` `[web]`: `enabled`, `port`
  (default 7690), `listen` (default every interface, the network, as
  today). A daemon that starts finds `enabled` and starts the child; a
  handoff stops the old daemon's child and the new daemon starts its own
  (pages reconnect; terminal sessions live in the helper and reattach).
- **It holds the daemon.** A running web server is one more `Holders`
  entry (`Shared::holders`, `idle::decide`), as a live forward is: the
  idle exit waits for it to stop. After a reboot it is back once the
  daemon is (`devsandbox serve install`, or any command starting it).
- **The Node server goes,** `web/server/` with it, once the Rust one does
  what it does. `web/` stays the page's project.

## Pairing flow

1. A browser without a device cookie gets the pairing page, which calls
   `POST /api/pair` (the only unauthenticated write). `serve-web` asks
   the daemon `webPairing.open {name, address}` (name from the
   User-Agent: `iPhone · Safari`) and gets an id, a 6-digit code and a
   request secret. The secret goes to that browser only, in an
   `HttpOnly` cookie; the page shows the code (`482 913`) and says to
   approve it in devsandbox's dashboard or with
   `devsandbox web approve <code>`.
2. The daemon publishes the request (topic `web`, `webPairing.changed`)
   and raises a desktop notification (`desktop::notify_desktop`, as
   permission requests do): "A device wants into devsandbox web:
   iPhone · Safari (192.168.1.23)".
3. You approve by typing the code: in the TUI's pairing modal, which opens
   by itself, or `devsandbox web approve 482913`. Never a yes/no: typing
   the code the device shows binds the approval to that device, since
   anyone on the network can open a request at the same moment. A paired
   browser can't approve: only the TUI and the CLI, on this machine.
4. On approval the daemon mints the device: a random 32-byte token, of
   which it keeps only the SHA-256. `serve-web`'s waiting call
   (`webPairing.wait {id, secret}`) gets the token, for the holder of the
   request secret only, and sets it as the device cookie, persistent
   (`HttpOnly`, `SameSite=Strict`, the longest `Max-Age` browsers keep).
5. Every request: `serve-web` checks the cookie with
   `webDevices.verify {token}`, caching the answer per token until a
   `webDevices.changed`. `last_seen` is written at most hourly per device.
6. Revoking (TUI, `devsandbox web revoke <device>`) deletes the device;
   the notification drops it from `serve-web`'s cache, which closes that
   device's event stream and terminals.

The 6 digits are only for matching by eye: the cookie comes from the
request secret and the approval together, so guessing a code gets
nothing. Codes come from a CSPRNG and are unique among pending requests.

## Limits on the open door

`POST /api/pair` is reachable by anyone on the network:

- Pending requests expire after 5 minutes; at most 5 open at once, 2 per
  address; a new one from the same address at most every 10 s.
- Pending requests live in the daemon's memory only (as login asks): a
  daemon restart drops them, the page starts a new one.
- A denied request ends the page's wait with "denied".

## Storage

`<data>/devsandbox/web-devices.json` (+ `.lock`), 0600: per device an id
(`D-…`), a name (from the User-Agent, renamable), paired and last seen
times, and the token's SHA-256. No expiry: a device stays until revoked.
The file joins `daemon_config::credential_files`, so `src/key_guard.rs`
refuses any container bind covering it (a sandbox able to write it could
add its own token); a new file in the data dir is not covered by itself.

## Daemon API

Local clients only (`lent::admit` refuses them to fleet peers, as
`access.*`); wire structs mirrored in `npm/devsandboxes/index.d.ts`
(checked by `serve::dts`), documented in `docs/reference/api.md`.

| method | for |
|---|---|
| `web.status` / `web.start` / `web.stop` | the TUI and CLI: the server's state (enabled, running, address, why not) |
| `webPairing.open {name, address}` | `serve-web`: a request, its code and secret |
| `webPairing.wait {id, secret}` | `serve-web`: the token once approved, or `denied`/`expired` |
| `webPairing.pending` | the TUI and CLI: open requests (id, name, address, age; never the code) |
| `webPairing.decide {id, code}` / `{id, deny}` | approve (the typed code must match) or deny |
| `webDevices.list` | devices (no token data) |
| `webDevices.rename {id, name}` | rename one |
| `webDevices.revoke {id}` | delete one |
| `webDevices.verify {token}` | `serve-web`: the device id, or none |

Topic `web`: `web.changed` (state), `webPairing.changed`,
`webDevices.changed`.

Pairings are a small registry modelled on `broker::asks` (id,
notification, pending/decide), not a new `AskKey` kind: asks are built
around an instance, a credential and a scope, which a pairing has none of.

## TUI

- A **Devices** tab, always shown. Off: what starting does (the address
  it will listen on, plain HTTP on the network) and `s` to start. On: the
  address and its QR code (a QR crate, drawn in half-block cells as
  `web/server/qr.ts` draws it), a note when the daemon isn't installed
  as a service, the pending requests and the paired devices (name,
  paired, last seen); `S` stops, `r` renames, `d` revokes after a
  confirm. The list half models the Ports tab (`forwards.list`,
  `forwards.rm`, `forwards.changed`).
- A pairing modal modelled on `tui/app/access.rs`, opening by itself: the
  device's name and address, a field for the code, enter approves, `d`
  denies, esc puts it off; `:pair` reopens it (`spec::SPECS`). The tab bar
  counts open requests, as it does permission requests.

## CLI

```
devsandbox web start|stop|status   # the web server, run by the daemon
devsandbox web devices             # paired devices
devsandbox web rename <device> <name>
devsandbox web revoke <device>
devsandbox web pending             # open pairing requests
devsandbox web approve <code>
devsandbox web deny <code>
```

`skills/devsandbox-cli/SKILL.md` gains them.

## The page

- The QR code stays, now of the plain address
  (`http://<lan address>:<port>/`), with no secret in it: in the TUI's
  Devices tab and in the dashboard's "Pair a phone".
- Gone: the run token, the token link, `/?token=`, `/pair?code=` and
  `Pairings`. This machine's browser pairs like any other device.
- A cookie is per host name, whatever the port: a device reaching the
  server by another address (its laptop's IP changed) is unpaired there,
  and another web server on the same host name, on another port, gets
  the cookie too. The pairing page says the browser isn't paired with
  this address.

## What stays true

Plain HTTP stays plain: anyone watching the network can take a device's
cookie in transit, and now it works until revoked rather than until the
server restarts. HTTPS (`tailscale serve`, a limitation in
[status](../../status.md)) is what fixes the transport.

## Steps

1. **Devices and pairing in the daemon.** The device store
   (`web-devices.json`, the key guard entry), the pairing registry and
   its limits, the `webPairing.*` and `webDevices.*` methods, topic
   `web`, the desktop notification; `devsandbox web
   devices|rename|revoke|pending|approve|deny`. The Node server switches
   to pairing through them meanwhile, its token and `Pairings` gone, so
   the flow is usable before the port.
2. **The TUI.** The Devices tab (devices, pending requests, rename,
   revoke) and the pairing modal with the typed code.
3. **`serve-web` in Rust.** The routes, the event stream, actions,
   terminals and pairing; the page embedded (`scripts/build-web.sh`,
   `build.rs`); `[web]` in `daemon.config.toml`, the supervised child,
   the holder, `web.status|start|stop` and `devsandbox web
   start|stop|status`; the Devices tab's start, stop, address and QR
   code. CI builds the page as it builds the helper.
4. **Retire the Node server.** `web/server/` and its docs go; `web/`
   keeps the page.

Each step updates its area's docs and `docs/status.md`. The web decision
"One-time pairing codes" (it rejected a typed code as guessable; here the
code isn't the credential) is replaced by [Devices paired by a typed
code](../../architecture/web/decisions.md#devices-paired-by-a-typed-code);
step 3 adds "The daemon serves the web dashboard".
