# Host sandboxes: no container

Status: agreed, in small steps. What exists (the key, worktree, record,
row, `rm`, `exec` and its sessions, from other machines and the web page too
once allowed, `stop`):
[lifecycle](../../architecture/instances/lifecycle.md#on-the-host), the OS's
own sandbox around it:
[os-sandbox](../../architecture/instances/os-sandbox.md), what it needs
installed: [missing-deps](../../architecture/instances/missing-deps.md), and git
and Claude Code logged in there:
[host.md](../../architecture/credentials/host.md). The rest below is
proposed.

For work a Linux container can't do (Xcode, the iOS simulator, macOS
signing, a GPU through Metal), or that needs the Linux host itself (its GPU
stack, KVM). It is a weaker boundary than a container, and only its own user,
on its own host, may start one:
[why](../../architecture/instances/decisions.md#no-container). The other
isolation levels are in [isolation](isolation.md).

## What's missing

| part | on the host |
|---|---|
| `logs` | what a lifecycle command or an `exec` prints isn't kept |
| ports | already on the host: no forward, but two instances of one dev server collide |
| services | kept where the host has a runtime, reached on published loopback ports instead of by name |
| credentials | git and Claude Code in `exec`; not the lifecycle commands, nor tools that need a config dir (below) |
| extra `folders` | their targets are container paths: needs a meaning on the host |
| `autostart` | reruns `postStartCommand` after a boot |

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
- **AppArmor**. The profile
  [`install deps`](../../architecture/instances/missing-deps.md#bubblewrap)
  loads on Ubuntu 24.04 stops a `bwrap` inside ours; one that only allows
  `userns` lets it nest. 26.04 loads a profile for it, and 22.04 has the
  restriction off (`bwrap` itself wasn't run there).
- **The simulator.** Its service isn't on every Mac: Xcode's own package
  installs it, the Command Line Tools don't. An app builds for it inside the
  sandbox; its tests weren't seen to pass under the trial's rules, which
  were wider on `/private/tmp` than the ones built.
- **Signing** with a real identity needs the keychain, which is closed. Not
  tried.

## Steps

1. Ports, services, and the tools that need a config dir.

## Open questions

- Is the OS's sandbox boundary enough for more of what `"none"` refuses from
  elsewhere (placed work, a dispatcher's child, a peer's `run`)? Built: the
  same refusals.
- On macOS, whether signing with a real identity can work with the keychain
  closed.
- Whether the network can be cut on both, leaving the broker's listener.
