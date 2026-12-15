# `devsandbox web`

List, rename and revoke the browsers paired with the web dashboard, and
answer the pairing requests waiting for their code. Read when changing
these commands; what a device and a request are is
[devices](../architecture/web/devices.md). Unix only. Local only: the
devices and requests are this host's daemon's, so every command is a
client of it (it starts one if none runs, `client::connect`), never run
on a machine (`--machine` refuses them).

Code: `src/main.rs` (`Command::Web`, `WebCommand`),
`src/commands/web.rs` (`devices_with`, `devices_text`, `pending_with`,
`pending_text`, `pairing_code`, `approve_with`, `deny_with`, `resolve`,
`rename_with`, `revoke_with`).

```
devsandbox web devices [--json]
devsandbox web rename <device> <name> [--json]
devsandbox web revoke <device> [--json]
devsandbox web pending [--json]
devsandbox web approve <code> [--json]
devsandbox web deny <code>|<request> [--json]
```

Each command is one or two daemon calls
([API](api.md#web-devices)); a daemon error is printed as its message.
`--json` prints the call's result in the `{"schema": 1, "data": …}`
envelope: `devices` and `pending` the listing, `approve` and `deny`
`webPairing.decide`'s answer, `rename` the renamed device, `revoke`
`{"ok": true}`.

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
