# Host sandboxes: no container

Status: agreed, in small steps. What exists (the key, worktree, record,
row, `rm`, a plain `exec`):
[lifecycle](../../architecture/instances/lifecycle.md#on-the-host), the OS's
own sandbox around it:
[os-sandbox](../../architecture/instances/os-sandbox.md), and git
and Claude Code logged in there:
[host.md](../../architecture/credentials/host.md). The rest below is
proposed.

For work a Linux container can't do (Xcode, the iOS simulator, macOS
signing, a GPU through Metal), or that needs the Linux host itself (its GPU
stack, KVM). It is a weaker boundary than a container, and only its own user,
on its own host, may start or enter one:
[why](../../architecture/instances/decisions.md#no-container). The other
isolation levels are in [isolation](isolation.md).

## What's missing

| part | on the host |
|---|---|
| resumable sessions, tracked runs | need a host-side home (below) |
| terminals from another machine or the web page | work once sessions do, but give a shell on this host: own permission (below) |
| ports | already on the host: no forward, but two instances of one dev server collide |
| services | kept where the host has a runtime, reached on published loopback ports instead of by name |
| credentials | git and Claude Code in `exec`; not the lifecycle commands, nor tools that need a config dir (below) |
| extra `folders` | their targets are container paths: needs a meaning on the host |
| `autostart` | reruns `postStartCommand` after a boot |

- **Liveness needs a definition** once something runs on its own. Proposed:
  the row counts sessions and runs, and `stop` ends those. A process that
  detached itself escapes `stop`: macOS has no cgroups to catch it.
- **Sessions outlive the daemon**, which is replaceable, so they need a
  process of their own. The helper's session and run code already compiles
  and has tests on macOS, but the helper ships for Linux only and its paths
  are fixed and root-owned (`/run/devsandbox`, `/var/lib/devsandbox`).
  Proposed: the same code run by the `devsandbox` binary itself, one
  process per instance, with a dir of its own under the data dir.
- **Ports**: a port per instance handed out through an env var the config
  names, so parallel worktrees don't fight over 3000.

## Credentials

Tools that need more than git and Claude Code do:

- a config dir per instance for those with a login file (`CODEX_HOME`,
  `GH_CONFIG_DIR`). A phantom file never lands in your real home, where it
  would replace a real login; a tool with no such variable is not wired;
- the member CA for the others (`SSL_CERT_FILE` and the per-tool ones),
  never in the login keychain, where every app would trust it. Go tools on
  macOS read `SSL_CERT_FILE` only when built with Go 1.27 or later; before
  that they fail TLS to intercepted hosts. Tools that only use the keychain
  can't be wired.

## What the sandbox's trials found

[The OS's own sandbox](../../architecture/instances/os-sandbox.md) is built.
What was measured on the way that the steps below need, on throwaway CI
machines (macOS 26.7 with Xcode 26.6, Ubuntu 24.04 with bubblewrap 0.9):

- **Cutting the network** (not a step yet). On Linux, with no network at all,
  one socket bound in reached a server outside. That socket is the
  instance's alone, so
  [the bridge is the identity](../../architecture/credentials/decisions.md#the-bridge-is-the-identity)
  holds again, and abstract sockets close too. On macOS one loopback port
  can be left open, for the broker's listener, and
  [the proxy password](../../architecture/credentials/decisions.md#a-password-is-the-identity-on-the-host)
  still tells instances apart.
- **AppArmor** (step 1). Ubuntu 24.04 refuses `bwrap` as installed. The
  profile in `apparmor-profiles` works there, and stops a `bwrap` inside
  ours; one that only allows `userns` lets it nest. 26.04 loads a profile
  for it, and 22.04 has the restriction off (`bwrap` itself wasn't run
  there).
- **Sessions** (step 2). Without `--die-with-parent`, what runs inside
  outlives a killed `bwrap`.
- **The simulator.** Its service isn't on every Mac: Xcode's own package
  installs it, the Command Line Tools don't. An app builds for it inside the
  sandbox; its tests weren't seen to pass under the trial's rules, which
  were wider on `/private/tmp` than the ones built.
- **Signing** with a real identity needs the keychain, which is closed. Not
  tried.

## Installing what a config needs

`devsandbox install deps` sets up what the sandboxes of the current config
need on this host, and nothing else: gVisor for `isolation = "gvisor"`, on
the engine each one uses; on Linux, `bwrap` and where needed its AppArmor
profile for `"none"`. macOS has `sandbox-exec` already. It keeps the rules of
`install gvisor`: everything is shown first, nothing changes before a yes,
what runs as root is one script shown whole, and set up already is a success.

The same check runs when a sandbox is created or started:

- **On a terminal**, what is missing is listed, with the question whether to
  install it. A yes installs it and goes on with the start.
- **In the dashboard**, a modal asks the same. A yes leaves the full-screen
  view for the install, as other commands that need the terminal do, so
  `sudo` asks for its password itself and devsandbox never sees it. Then the
  dashboard comes back and the start is tried again. The verb runs in the
  daemon, so its refusal has to name what is missing in a form the dashboard
  can read, not only in a message.
- **With no terminal** (`--json`, a dispatcher's child, autostart, the web
  page), it is refused as today, naming the command.
- **On another machine**, it is refused naming the command to run there:
  this terminal's `sudo` is not that host's.

A config can only pick from what devsandbox knows how to install, never name
a package or a script: it comes with the repository, and this runs as root.

## Terminals from elsewhere

A terminal from a peer or a paired device reaches a container today; here it
would be a shell on this host. It stays refused until this host allows it,
with an allowance of its own apart from the existing trust, since people
granted that for containers. A dispatcher's child and placed work stay
refused.

## Steps

1. `devsandbox install deps`, and the offer at a start, on a terminal and in
   the dashboard, for gVisor and `bwrap`.
2. Sessions and tracked runs, then terminals from other machines behind
   their own allowance.
3. Ports, services, and the tools that need a config dir.

Each is usable alone.

## Open questions

- Is the OS's sandbox boundary enough for some of what `"none"` refuses from
  elsewhere (placed work, a peer's terminal, a dispatcher's child)? Built:
  the same refusals.
- On macOS, whether signing with a real identity can work with the keychain
  closed.
- Whether the network can be cut on both, leaving the broker's listener.
