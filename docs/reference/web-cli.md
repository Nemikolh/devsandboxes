# `devsandbox web`

Start and stop the web dashboard's server, run by the daemon; list,
rename and revoke the browsers paired with it, and answer the pairing
requests waiting for their code. Read when changing
these commands; what a device and a request are is
[devices](../architecture/web/devices.md). Unix only. Local only: the
devices and requests are this host's daemon's, so every command is a
client of it (it starts one if none runs, `client::connect`), never run
on a machine (`--machine` refuses them). How the daemon runs the server:
[server](../architecture/web/server.md#supervision).

Code: `src/main.rs` (`Command::Web`, `WebCommand`),
`src/commands/web.rs` (`start_with`, `stop_with`, `status_with`,
`status_text`, `START_WAIT`, `devices_with`, `devices_text`, `pending_with`,
`pending_text`, `pairing_code`, `approve_with`, `deny_with`, `resolve`,
`rename_with`, `revoke_with`).

```
devsandbox web start [--port N] [--reach machine|network|tailscale] [--json]
devsandbox web stop [--json]
devsandbox web status [--json]
devsandbox web devices [--json]
devsandbox web rename <device> <name> [--json]
devsandbox web revoke <device> [--json]
devsandbox web pending [--json]
devsandbox web approve <code> [--json]
devsandbox web deny <code>|<request> [--json]
```

Each command is one or two daemon calls ([API](api.md#web-server),
`start` a few more while it waits); a daemon error is printed as its message.
`--json` prints the call's result in the `{"schema": 1, "data": …}`
envelope: `start`, `stop` and `status` the web status, `devices` and
`pending` the listing, `approve` and `deny`
`webPairing.decide`'s answer, `rename` the renamed device, `revoke`
`{"ok": true}`.

## The server

- **`start [--port N] [--reach machine|network|tailscale]`**
  (`web.start`): the daemon runs the server now and whenever it starts
  (`[web] enabled = true` in `daemon.config.toml`); `--port` and the
  reach are saved there too (7690 until set; without `--reach`, the
  saved reach, else `tailscale` once its node has logged in on this
  machine, else `network`).
  A port in use makes the restart after the failed run listen on the
  next free port above it, the saved one kept.
  `machine` is this machine only (`127.0.0.1`), `network` every
  interface in plain HTTP, `tailscale` HTTPS on the tailnet as a device
  of its own, `devsandbox-<machine>`, at
  `https://devsandbox-<machine>.<tailnet>.ts.net/` (and `127.0.0.1` for
  this machine). No Tailscale app or root is needed; the tailnet must
  have MagicDNS and HTTPS certificates on. Its first start needs a
  one-time login: the `tailscale` choice's `why` in `web status --json`
  reads `log in at <url>` until the URL is opened and the device added
  to the tailnet, then the login is kept. On a headless machine, an
  auth key from the admin console joins it with no login:
  `tailscale-auth-key = "tskey-auth-…"` under `[web]` in
  `daemon.config.toml`, or `TS_AUTHKEY` in the environment the daemon
  starts with (the config's wins; the daemon passes it to its node
  alone); a tagged key makes a tagged node. A build without the Tailscale
  sidecar refuses `tailscale` and changes nothing. It waits up
  to 5 s (`START_WAIT`, polling `web.status`) for the server to listen
  or fail, then prints the status, and once it runs, how to pair: open
  the address on the device, then type the code it shows in the
  dashboard's Devices tab or `devsandbox web approve <code>`.
- **`stop`** (`web.stop`): stops it and writes `enabled = false`, so a
  daemon starting later leaves it stopped. Prints `stopped the web server
  (kept stopped when the daemon starts again)`.
- **`status`** (`web.status`, `status_text`): `stopped`; `starting`;
  `running, pid N` with its addresses, one per line, and `restarts: N`
  once it was restarted; or `not running, starting it again (restarts:
  N)` between runs. Then `last error: …` when a run ended or couldn't
  start (the port in use).

## Devices

- **`devices`** (`webDevices.list`): a table of `ID` (`D-…`), `NAME`,
  `PAIRED` and `LAST SEEN`, the last two as ages (`5m`, `3h`, `2d`, a
  date past a week; `crate::inbox::clock::short_age`); `last_seen` is
  written at most hourly. None: `no paired devices`.
- **`<device>`** (`resolve`): a device's id, else its name, exact; a name
  two devices share is refused, listing their ids. `rename` and `revoke`
  list the devices first to resolve it.
- **`rename <device> <name>`** (`webDevices.rename`): prints
  `renamed D-… to <name>`, the name as the daemon stored it (trimmed); a
  name the daemon refuses is its `invalid` message.
- **`revoke <device>`** (`webDevices.revoke`): the device's token lets no
  one in any more. Prints `revoked D-… (<name>)`.

## Pairing requests

- **`pending`** (`webPairing.pending`): a table of `ID` (`P-…`), `NAME`,
  `ADDRESS` and `AGE` (seconds or minutes; a request expires after 5),
  never a code. None: `no pairing requests`.
- **`<code>`** (`pairing_code`): the 6 digits the device shows; spaces and
  dashes are dropped (`482 913`, `482-913`), anything else not 6 ASCII
  digits is refused before any call.
- **`approve <code>`** (`webPairing.decide {code}`): pairs the device whose
  request shows that code. Prints `paired <name> as D-…`. No request with
  that code: `no pairing request shows code 482913 (decided already,
  expired, or mistyped)`.
- **`deny <code>|<request>`** (`webPairing.decide {code|id, deny}`): an
  argument starting `P-` (or `p-`, sent uppercased) is a request id, else
  it must be a code; anything else is refused before any call. Prints
  `denied P-…`; the device's page says denied.
