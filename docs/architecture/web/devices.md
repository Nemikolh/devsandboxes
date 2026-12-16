# Web devices and pairing

The browsers allowed into the web dashboard, and the requests by which a
new one pairs. Both are the daemon's: `src/web_devices/` (`devices`,
`pairing`). Read this before changing either, or the files the key guard
covers. The web dashboard: [overview](overview.md).

Code: `src/web_devices/devices.rs` (`Devices`, `Device`, `device_name`,
`InvalidName`, `LAST_SEEN_EVERY`), `src/web_devices/pairing.rs`
(`Pairings`, `Opened`, `Refused`, `PendingView`, `Decision`,
`DecideOutcome`, `DecideError`, `WaitOutcome`, `TTL`, `MAX_PENDING`,
`MAX_PENDING_PER_ADDRESS`, `OPEN_EVERY`, `KEEP_ENDED`).

## Devices

`<data>/devsandbox/web-devices.json` (`daemon_config::WEB_DEVICES`), a
versioned JSON document: per device an `id` (`D-` and 12 Crockford
characters, `broker::fresh_id`), a `name`, `paired` and `last_seen` (unix
seconds) and `token_sha256`. A device's token is 32 random bytes,
hex-encoded, handed out once by `Devices::mint` as the browser's cookie;
the file keeps only its SHA-256, so reading the file lets no one in.

- **Writes.** Every write is a read-modify-write under the sibling
  `web-devices.lock`, to a temp file created 0600 and renamed
  (`serve::locked_file::update_private`), as `asks.json`: two daemons
  overlap during a handoff. A file that doesn't parse, an unknown key or
  another `version` is an error for every call, and no write replaces it,
  so a bad file never silently unpairs every device. A missing file is no
  devices.
- **Names.** `device_name` trims a name and refuses an empty one, one over
  `MAX_NAME_CHARS` (64) characters, or one holding a control character or
  an invisible or bidirectional formatting character (zero-width spaces
  and joiners, direction marks, embeddings, overrides and isolates, line
  and paragraph separators, the soft hyphen, tag characters, the byte
  order mark), with which a device could pass for another in a list
  (`InvalidName`, which `Devices::mint` and `Devices::rename` return
  through their error).
- **Calls.** `mint` adds a device and returns it with its token; `list`
  returns `Device`s, which carry no hash; `rename` and `revoke` find a
  device by id (`None` / `false` when there is none); `verify` hashes a
  token and returns the matching device's id. A verify writes `last_seen`
  only when it is more than `LAST_SEEN_EVERY` (an hour) old, so most only
  read.
- **Out of every container.** The file and its lock are among
  `daemon_config::credential_files`, which `key_guard` refuses as bind and
  build sources: a container able to write the file could add a token of
  its own.

## Pairing requests

`Pairings` holds the pending requests in memory: a daemon restart drops
them, and the page opens a new one.

- **Open.** `Pairings::open(name, address)` gives an `Opened`: an id
  (`P-…`), a 6-digit code drawn from the OS's random source without modulo
  bias and unique among pending requests, and a secret (32 random bytes,
  hex) for the requesting browser alone. Anyone on the network can open
  one, so it is bounded, each refusal a `Refused` saying which bound and
  when to retry: at most `MAX_PENDING` (5) pending, `MAX_PENDING_PER_ADDRESS`
  (2) per address (the server's client address, behind `tailscale serve`
  the forwarded one, which a local process can pick:
  [server](server.md#the-door)), and one
  open per address every `OPEN_EVERY` (10 s),
  counted even after that request ends. A request expires `TTL` (5
  minutes) after it opened. The name (from the User-Agent, or the
  tailnet node's name and the browser: [server](server.md#the-door))
  and the address are what the requester says, hints shown to whoever
  approves: the code typed on this machine is what binds the approval.
- **Decide.** `Pairings::decide(id, Decision)`: `Approve { code }` must
  carry the request's code, else `DecideError::WrongCode` and the request
  stays pending; the right code mints the device in the `Devices` the
  registry holds and keeps its token for the waiter. `Deny` ends the
  request. An unknown, ended or expired id is `DecideError::NotFound`; a
  store that fails the mint is `DecideError::Store`, the request still
  pending. `decide` holds the registry's lock across the mint's file
  write, so a request can't mint twice; other calls wait for the write.
- **Wait.** `Pairings::wait(id, secret, timeout)` blocks on a `Condvar`
  that a decision or an expiry wakes, until the request ends or the
  timeout passes (`WaitOutcome::Pending`). `Approved` (the token and the
  device id), `Denied` and `Expired` are each answered once, then the
  request is gone; an unclaimed ending is dropped `KEEP_ENDED` (60 s)
  after it. A wrong secret and an unknown id both answer `Unknown`, so a
  caller guessing learns nothing; the code alone gets no token.
- **Drain.** `Pairings::drain`, as the daemon exits (`Shared::drain`),
  wakes every waiter, which answers `Pending` at once, and refuses every
  later open (`Refused::Draining`) and approval (`DecideError::NotFound`,
  so no device is minted whose token no browser would get) and makes
  every later wait answer `Pending` without blocking: no waiting browser holds the exit for
  `DRAIN_TIMEOUT`, and the web server re-asks the next daemon, which has
  no requests (they are memory-only), so the page opens a new one.
- **List.** `Pairings::pending` gives each pending request's id, name,
  address and age (`PendingView`), never its code or secret;
  `Pairings::lookup_by_code` finds a pending request's id by its code.
- **Changes.** `Pairings::on_change` sets a hook called when the pending
  set changes: an open, a decision, an expiry noticed by any call. It
  runs with the registry unlocked, so it may read the registry, but must
  not call `on_change` itself: the hook runs under its own read lock,
  which `on_change`'s write would wait on forever.
- **Debug.** `Opened`, `WaitOutcome` and a request's state print `…` in
  place of the secret and the token.
- **Clock.** `Pairings::with_clock` takes the clock, so tests expire
  requests without sleeping; tests also swap the code source
  (`with_codes`) to force a collision.

## In the daemon

The daemon's `Shared` holds one `Devices` and one `Pairings` over it,
from the data dir as the permission requests' registry is, and serves
them as the `webPairing.*` and `webDevices.*` methods
([API](../../reference/api.md#web-devices)): `serve::api` reaches them
through the `WebPairing` trait on its `Ctx`, answering wire views
(`WebDevice`, `PairingOpened`, `PairingWaited`, `PairingRequest`,
`PairingDecided`), never the store's types; a limit `open` hits is
`busy`, with the seconds to wait, and so is an `open` on a draining
daemon.

- **Topic `web`.** `Pairings::on_change` publishes `webPairing.changed`
  (`publish_web_pairing`); the API publishes `webDevices.changed` after an
  approval, a rename or a revoke (`WebPairing::devices_changed`), never
  after a verify: the web server drops its cached verifies on it, so a
  verify's `last_seen` write announcing itself would flush them over and
  over.
- **A desktop notification** per opened request
  (`WebPairing::opened`, `desktop::notify_desktop`, as fleet notices do,
  only on a host daemon): the device's name and address and where to
  type its code, never the code, which only the device shows.
- **Local only.** `lent::admit` refuses `webPairing.*`, `webDevices.*`
  and a `subscribe` to `web` to every fleet peer, under either trust, and
  none of them takes a `machine`: the devices are this host's.

## Approving surfaces

A request is approved by typing the code its device shows on this
machine, never from a paired browser. `devsandbox web approve <code>`
(`src/commands/web.rs`) does it from the CLI, which also lists pending
requests, denies them, and lists, renames and revokes devices
([`devsandbox web` CLI](../../reference/web-cli.md)). The dashboard
does the same: a request opens a modal by itself where the code is
typed (`:pair` reopens it), and the Devices tab lists the pending
requests and the devices, denies requests, and renames and revokes
devices, all through the same methods
([pairing requests](../dashboard/tabs-and-actions.md#pairing-requests)).
