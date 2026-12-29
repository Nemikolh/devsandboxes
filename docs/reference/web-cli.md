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
`status_text`, `node`, `node_settled`, `START_WAIT`, `devices_with`, `devices_text`, `pending_with`,
`pending_text`, `pairing_code`, `approve_with`, `deny_with`, `resolve`,
`rename_with`, `set_with`, `revoke_with`).

```
devsandbox web start [--port N] [--reach local|network|tailscale …] [--json]
devsandbox web stop [--json]
devsandbox web status [--json]
devsandbox web devices [--json]
devsandbox web rename <device> <name> [--json]
devsandbox web set <device> --host-terminals on|off [--json]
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

- **`start [--port N] [--reach local|network|tailscale …]`**
  (`web.start`): the daemon runs the server now and whenever it starts
  (`[web] enabled = true` in `daemon.config.toml`); `--port` and the
  reaches are saved there too (7690 until set). `--reach` is
  repeatable, or a comma list (`--reach local,tailscale`): the set of
  reaches that are on, any combination, a repeat collapsing, replacing
  the saved set; without it, the saved set, else `tailscale` alone once
  its node has logged in on this machine, else `local` alone.
  A port in use makes the restart after the failed run listen on the
  next free port above it, the saved one kept.
  `local` is this machine (`127.0.0.1`), `network` the LAN address
  only, in plain HTTP (`127.0.0.1` doesn't answer unless `local` is on
  too), `tailscale` HTTPS on the tailnet as a device
  of its own, `devsandbox-<machine>`, at
  `https://devsandbox-<machine>.<tailnet>.ts.net/` (no TCP port on this
  machine at all). No Tailscale app or root is needed; the tailnet must
  have MagicDNS and HTTPS certificates on. Its first start needs a
  one-time login: `start` and `status` print `log in to add this
  machine's dashboard node to your tailnet: <url>` (in `--json`, the
  `tailscale` choice's `why`, `log in at <url>`; the dashboard's
  Web UI tab shows the link too), until the URL is opened and the device added
  to the tailnet, then the login is kept. Who in the tailnet reaches the
  node is the tailnet policy's say ([Tailnet access
  policy](#tailnet-access-policy)). On a headless machine, an auth key
  from the admin console joins it with no login:
  `tailscale-auth-key = "tskey-auth-…"` under `[web]` in
  `daemon.config.toml`, or `TS_AUTHKEY` in the environment the daemon
  starts with (the config's wins; the daemon passes it to its node
  alone); a tagged key makes a tagged node. A build without the Tailscale
  sidecar refuses a set with `tailscale` and changes nothing. It waits up
  to 5 s (`START_WAIT`, polling `web.status`) for the server to listen
  or fail and, with `tailscale` on, for its node to ask for a login, be
  ready or find HTTPS certificates off (`node_settled`), then prints the
  status; a node still connecting by then adds `` `devsandbox web
  status` shows the node's login link if it needs one ``. Once it runs,
  it says how to pair: open the address on the device (in a browser
  here with `local` alone), then type the code it shows in the
  dashboard's Web UI tab or `devsandbox web approve <code>`.
- **`stop`** (`web.stop`): stops it and writes `enabled = false`, so a
  daemon starting later leaves it stopped. Prints `stopped the web server
  (kept stopped when the daemon starts again)`.
- **`status`** (`web.status`, `status_text`): `stopped`; `starting`;
  `running, pid N` with a line per reach that is on, `<reach>  <its
  address>` (`no network address a phone could reach` for `network`
  without a LAN address, `once its node is ready` for `tailscale`), and
  `restarts: N` once it was restarted; or `not running, starting it
  again (restarts: N)` between runs. With `tailscale` on, its node's
  state under the reaches (`node`): the login line above, `connecting
  to the tailnet`, or that HTTPS certificates are off; ready, its
  `https://devsandbox-<machine>.<tailnet>.ts.net/` is `tailscale`'s
  address. Then `last error: …` when a run ended or couldn't start (the
  port in use). `--json` is the web status as `web.status` answers
  it (`reaches`, each choice's `on`).

## Tailnet access policy

The `tailscale` reach's node is a device of the tailnet, the user's who
opened its login URL (or tagged, below), and a new tailnet's default policy
lets every device reach every other on every port: on a tailnet shared
with family or a team, everyone reaches the dashboard's pairing page.
The tailnet policy (admin console, *Access controls*) can narrow that
before a request reaches the server. It is a second layer: the 6-digit
pairing code stays the only way in, whatever the policy.

A policy only allows; nothing in it denies. A grant added next to the
default allow-all one narrows nothing:

```json
{"grants": [{"src": ["*"], "dst": ["*"], "ip": ["*"]}]}
```

So each recommendation below **replaces** that grant, which changes what
every device in the tailnet reaches, not just the dashboard: keep (or
add) grants for the rest of the tailnet, none of them covering the node.
The recommendations:

- **Your own devices only.** The node is one of the user's devices, so
  `autogroup:self` keeps everyone else out. As the whole policy, each
  member reaches their own devices and nothing else:

  ```json
  {"grants": [{"src": ["autogroup:member"], "dst": ["autogroup:self"], "ip": ["*"]}]}
  ```

- **One phone, HTTPS only.** Name both in `hosts` and grant just that.
  The phone's grant must be the node's only one: a broader grant
  covering the node (`autogroup:self` above, or `*`) lets more in.
  The names in `hosts` are any aliases; the addresses are the admin
  console's, a node's stable while it stays in the tailnet. A `hosts`
  entry is one address: a phone reaching the node over IPv6 needs the
  node's IPv6 address in a grant too.

  ```json
  {
    "hosts": {"sam-phone": "100.110.27.115", "devsandbox-mac": "100.101.0.7"},
    "grants": [{"src": ["sam-phone"], "dst": ["devsandbox-mac"], "ip": ["tcp:443"]}]
  }
  ```

- **By tag.** A node joined with an auth key carrying `tag:devsandbox`
  (`tailscale-auth-key` above) is a tagged device, owned by no user, so
  `autogroup:self` never covers it. `tagOwners` lists who may apply the
  tag, and grants to `tag:devsandbox` on `tcp:443` name who reaches it:

  ```json
  {
    "tagOwners": {"tag:devsandbox": ["autogroup:admin"]},
    "grants": [{"src": ["autogroup:member"], "dst": ["tag:devsandbox"], "ip": ["tcp:443"]}]
  }
  ```

Never Funnel: the node doesn't enable it, and a policy allowing it
changes nothing.

## Devices

- **`devices`** (`webDevices.list`): a table of `ID` (`D-…`), `NAME`,
  `HOST TERMINALS` (`on` or `off`), `PAIRED` and `LAST SEEN`, the last two as ages (`5m`, `3h`, `2d`, a
  date past a week; `crate::inbox::clock::short_age`); `last_seen` is
  written at most hourly. None: `no paired devices`.
- **`<device>`** (`resolve`): a device's id, else its name, exact; a name
  two devices share is refused, listing their ids. `rename`, `set` and `revoke`
  list the devices first to resolve it.
- **`rename <device> <name>`** (`webDevices.rename`): prints
  `renamed D-… to <name>`, the name as the daemon stored it (trimmed); a
  name the daemon refuses is its `invalid` message.
- **`set <device> --host-terminals on|off`** (`webDevices.set`): whether its
  browser may open terminals in this host's instances with `isolation =
  "none"`, in the OS's sandbox only. Off at pairing. `on` prints what it
  gives; `off` hangs up what the device has open, the sessions going on.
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
