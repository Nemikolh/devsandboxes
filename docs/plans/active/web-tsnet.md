# Web over an embedded Tailscale node: the dashboard joins the tailnet itself

Status: agreed; in progress (step 1). Replaces the `tailscale` reach's
`tailscale serve` front
([where it is reached](../../architecture/web/decisions.md#where-it-is-reached));
the unix-socket variant of that front was dropped for it.

Today the `tailscale` reach runs `serve-web` on `127.0.0.1:<port>` and has
the machine's Tailscale proxy to it with `tailscale serve`. Anything that
reaches that loopback port can forge the tailnet `Host` and
`X-Forwarded-For` ([behind serve, the host decides](../../architecture/web/decisions.md#behind-serve-the-host-decides)).
The socket variant closes that, but needs root (unix-socket serve targets
are root-only since TS-2026-005) and doesn't work with the macOS App Store
or Standalone apps (Standalone dropped unix and path targets in v1.106.5).

Instead, devsandbox can run its own Tailscale node with
[tsnet](https://pkg.go.dev/tailscale.com/tsnet): a userspace node with its
own name, address and HTTPS certificate, listening in-process. Nothing on
this machine can reach it except through the tailnet.

## Decided

- **Replace, not add.** The node replaces the `tailscale serve` front:
  one Tailscale path to build and test. A tailnet where a new device
  can't join (device approval, ACLs, required tags) is left with
  `network` or `machine`.
- **The node's name** is `devsandbox-<machine>`.
- **The Go module is tracked** from the first commit that adds it (see
  *Security*).
- **The 6-digit code stays the only way in.** A real tailnet identity
  names the device in the pairing request, never lets it in on its own:
  every device logged into the user's Tailscale account (a forgotten
  laptop, a stolen phone not yet removed) would otherwise reach the
  terminals, and access would be revoked in Tailscale's admin console
  rather than the Devices tab.
- **Windows means WSL.** Windows has no daemon (a remote-only client,
  [windows-support](windows-support.md)), so the node runs wherever the
  daemon does, WSL2 included, and a Windows browser reaches it like any
  tailnet device. tsnet needs no TUN and only outbound connections, so
  WSL's NAT is no obstacle; WSL stopping when idle takes the dashboard
  with it (systemd and `devsandbox serve install` keep it up), and WSL's
  NAT may push traffic onto Tailscale's relays (mirrored networking
  avoids it).
- **`serve-web` runs the sidecar**, not the daemon: Tailscale's code stays
  out of the process holding the credentials and every bridge, as the
  network-facing server already does. The node restarts with `serve-web`
  (a crash, a reach or port change), a few seconds offline with its login
  kept on disk; the daemon's handoffs restart it under either parent.

## Goal

- The `tailscale` reach puts the dashboard on its own tailnet node,
  `https://devsandbox-<machine>.<tailnet>.ts.net/` (port 443: the node is
  ours alone), with no `tailscale serve` rule, no loopback listener for the
  tailnet, and no root.
- Works on every Mac whichever Tailscale app is installed, and with no
  Tailscale installed at all.
- Every connection is a real tailnet peer: its address and node, from
  `WhoIs`, are facts. Pairing stays the only way in.

## How it works

### A sidecar, not a linked library

A small Go program (`devsbts/`) built with `CGO_ENABLED=0` for
each release target, embedded by `build.rs` and extracted at runtime, as
`devsbd` is. `serve-web` runs it as a child. Rejected for now: linking
tsnet as a C archive (`libtailscale`) into the Rust binary. That needs cgo
against musl for the Linux releases, puts the Go runtime in the
`serve-web` process, and `libtailscale` exposes no TLS listener or `WhoIs`,
so a Go shim would be needed anyway. Also rejected for now: a pure-Rust
node (`tailscale-rs`, experimental), until it fetches HTTPS certificates,
answers `WhoIs` and connects directly; it would replace `devsbts/` only,
nothing behind the preamble.

### The node

- `tsnet.Server{Dir, Hostname: "devsandbox-<machine>"}`, state under the
  data dir (`tsnet/`, 0700). The state holds the node's private key: the
  key guard (`src/key_guard.rs`) refuses container binds covering it.
- `ListenTLS("tcp", ":443")`: tsnet fetches and renews the certificate
  through the tailnet, so HTTPS certificates must be on in the tailnet,
  as today.
- For each accepted connection, `LocalClient.WhoIs(remote)` gives the
  peer's node name, address and user.

### The hand-off to `serve-web`

- `serve-web` listens on a unix socket in the daemon's private socket dir
  and accepts only connections whose peer pid is the sidecar's
  (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS), so no other process,
  same user included, can pose as it.
- The sidecar terminates TLS and, per connection, writes one preamble line
  before the decrypted HTTP stream: `devsbts1 <peer-ip> <node> <login>\n`,
  each field percent-escaped (`-` when `WhoIs` has none); a malformed line
  or one past 512 bytes closes the connection. `serve-web` reads the preamble, then serves HTTP as today. No
  forwarded header is ever read.
- Behind it the door's rules are by listener, not by `Host`: every request
  on it came through the node, its `Origin` must be
  `https://<node name>`, its cookies are `Secure`, its client address and
  device name come from the preamble.
- `machine` and `network` keep their TCP listener; with `tailscale`,
  `serve-web` also listens on `127.0.0.1` for this machine's browser,
  admitting only loopback names (no tailnet `Host` there any more).

### Logging the node in

- The first start needs the node authorized. tsnet gives an auth URL; the
  sidecar reports it, `web.status` carries it as the `tailscale` choice's
  `why` ("log in at <url>"), the TUI shows it as a clickable link, `web
  start` prints it. Or an auth key, `[web] tailscale-auth-key` or
  `TS_AUTHKEY`, for headless setups.
- After that, the state dir keeps the node logged in across restarts and
  handoffs. Key expiry, device approval and tailnet ACLs apply to it like
  any device.

### Readiness

No `tailscale` CLI is involved. The sidecar reports its state to
`serve-web`: needs login (with the URL), connecting, HTTPS certificates
off, or ready with the node's DNS name and address, one stdout line each
(`needs-login <url>`, `connecting`, `certs-off`, `ready <dns-name> <ip>`).
`serve-web` passes each line on to the daemon unchanged on its stdout, as it already sends its address line, and
the daemon's `web.status` carries the last one.

### Recommended access policy

Only devices in the tailnet can reach the node, but a new tailnet's
default policy lets every one of them reach every device on every port:
on a tailnet shared with family or a team, everyone reaches the
dashboard's door. The tailnet policy (admin console, *Access controls*)
can narrow that before a request ever reaches `serve-web`. It is a second
layer: the 6-digit code stays the only way in, whatever the policy.

A policy only allows; nothing in it denies. A grant added next to the
default allow-all rule narrows nothing:

```json
{"grants": [{"src": ["*"], "dst": ["*"], "ip": ["*"]}]}
```

So each recommendation below **replaces** that rule, and that changes
what every device in the tailnet reaches, not just the dashboard: the
user keeps (or adds) grants for the rest of their tailnet, none of them
covering the node.

The user-facing docs (step 4) recommend, in order of strictness:

- **Your own devices only.** The node, logged in as the user, is one of
  their devices, so `autogroup:self` keeps everyone else out. As the
  whole policy, each member reaches their own devices and nothing else:

  ```json
  {"grants": [{"src": ["autogroup:member"], "dst": ["autogroup:self"], "ip": ["*"]}]}
  ```

- **One phone, HTTPS only.** Name both in `hosts` and grant just that.
  The phone's grant is the node's only one; a broader grant covering the
  node (`autogroup:self` above, or `*`) would let more in:

  ```json
  {
    "hosts": {"sam-phone": "100.110.27.115", "devsandbox-mac": "100.101.0.7"},
    "grants": [{"src": ["sam-phone"], "dst": ["devsandbox-mac"], "ip": ["tcp:443"]}]
  }
  ```

  (A node's address is stable for as long as it stays in the tailnet; the
  node reports its own in `web.status`.)

- **By tag**, for a node registered with an auth key carrying
  `tag:devsandbox` (a tagged resource, owned by no user, so
  `autogroup:self` never covers it): `tagOwners` lists who may apply the
  tag, and grants with `"dst": ["tag:devsandbox"]` and `"ip": ["tcp:443"]`
  name who reaches it.

Never Funnel: the node doesn't enable it (*Security*), and a policy
allowing it changes nothing.

## Security

The embedded Tailscale is frozen at the version devsandbox was built
with; unlike the system's Tailscale it doesn't update itself, and a fix
reaches users only through a devsandbox release.

- **Exposure.** The node runs as the user, not root, and enables nothing
  but the TLS listener beyond tsnet's built-in PeerAPI: no Tailscale SSH,
  serve, funnel, routes, exit node, Taildrop or local loopback proxy (a
  test asserts it). Only tailnet peers the ACLs allow reach
  it, and pairing still stands behind it. The 2026 bulletins on serve and
  SSH (TS-2026-005, -014, -016) touch code it never enables.
- **Tracking (required).** Dependabot on the sidecar's Go module
  (`tailscale.com` and the rest of `go.sum`), and `govulncheck` in CI,
  failing on a known vulnerability in code the sidecar reaches.
- **Shipping fixes** (a release rule, telling users they're behind, a
  minimum version) is parked in `docs/status.md`, to settle before v1.

## Benefits

- **No forging at all.** Nothing local reaches the tailnet listener; the
  peer's identity comes from the tailnet, not from headers.
- **No root, no `tailscale serve` rule** to set, remove, race on handoff,
  or leave behind (the [own-port](../../architecture/web/decisions.md#the-daemon-runs-serve-on-its-own-port)
  decision and the killed-daemon 502 limitation go away).
- **Every platform alike**, App Store Mac included, and machines without
  Tailscale installed.
- **Identities are real**, so the device name in a pairing request is a
  fact.

## Drawbacks

- **Go in the build.** A Go toolchain for `scripts/build-*.sh` and CI;
  without it, the reach isn't offered (as the page is a 404 without
  `scripts/build-web.sh`). One more dependency to keep current: a
  Tailscale security fix means a devsandbox release.
- **Size.** A tsnet binary is tens of MB per target; the release binary
  embeds its own target's only.
- **A second device in the tailnet.** It shows in the admin console, may
  need approval (company tailnets: device approval, ACLs, required tags),
  and its key expires like any device's unless disabled. Logged in as the
  user it is a user device, unlimited on every plan; only a tagged auth
  key makes it a tagged resource (50 included on every plan).
- **A login step**, once per machine, that the current reach doesn't need
  (it rides on the machine's own login).
- **Two Tailscale clients on one machine** (the OS one and ours). They
  coexist, but the node's traffic is userspace (no TUN), so it only serves
  the dashboard.

## Not in this plan

- **Shipping fixes**: parked in `docs/status.md`, before v1.

## Steps

1. **The sidecar.** `devsbts/` (Go module), `scripts/build-devsbts.sh`,
   embedding in `build.rs`, the preamble protocol, tested with a fake
   sidecar (`sh`) on the `serve-web` side; Dependabot for the module and a
   `govulncheck` CI job.
2. **`serve-web` behind it.** The unix listener with the peer-pid check,
   the preamble, the door's rules by listener, the loopback listener for
   this machine. Until step 3, that loopback listener still admits the
   tailnet `Host`, so the `tailscale serve` front keeps working.
3. **The reach in the daemon.** Readiness from the sidecar, the login URL
   in `web.status`, the auth key, the key guard covering the state dir;
   the `serve` front removed (`serve::tailscale`'s serve rule and
   readiness, the door's tailnet-`Host` rules).
4. **CLI and TUI.** `web start` printing the login URL, the Devices tab
   showing it as a link, and the recommended access policy in
   `docs/reference/web-cli.md` (the user-facing web reference) and
   `skills/devsandbox-cli/SKILL.md`.
5. **Hand checks** on a real tailnet: macOS (the App Store app
   installed beside the node) and WSL2 (default NAT, then mirrored
   networking), each paired from a phone; what doesn't hold goes into
   `docs/status.md`.

Each step updates `docs/architecture/web/` and `docs/status.md`; step 3
rewrites the decisions *Where it is reached*, *Behind serve, the host
decides*, *The daemon runs serve on its own port* and *No sign-in by
Tailscale identity* (its why becomes the one above: identities are no
longer forgeable, but pairing stays the door), and closes the
forged-`X-Forwarded-For` and killed-daemon 502 limitations.
