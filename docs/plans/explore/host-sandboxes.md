# Host sandboxes: no container

Status: ideas, none agreed. `isolation = "none"` is built:
[lifecycle](../../architecture/instances/lifecycle.md#on-the-host), the OS's
own sandbox around it
([os-sandbox](../../architecture/instances/os-sandbox.md)), what it needs
installed ([missing-deps](../../architecture/instances/missing-deps.md)) and
its logins ([host.md](../../architecture/credentials/host.md)). Below is what
it doesn't do, and what was measured that would help. The other isolation
levels are in [isolation](../active/isolation.md).

## What's missing

| part | on the host |
|---|---|
| `logs` | what a lifecycle command or an `exec` prints isn't kept |
| credentials | not in the lifecycle commands, nor for other tools than those four |
| extra `folders` | their targets are container paths: needs a meaning on the host |
| `autostart` | reruns `postStartCommand` after a boot |

## What the sandbox's trials found

[The OS's own sandbox](../../architecture/instances/os-sandbox.md) is built.
What was measured on the way that the rest needs, on throwaway CI
machines (macOS 26.7 with Xcode 26.6, Ubuntu 24.04 with bubblewrap 0.9):

- **Cutting the network** (not planned yet). On Linux, with no network at all,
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

## Open questions

- Is the OS's sandbox boundary enough for more of what `"none"` refuses from
  elsewhere (placed work, a dispatcher's child, a peer's `run`)? Built: the
  same refusals.
- On macOS, whether signing with a real identity can work with the keychain
  closed.
- Whether Codex's own sandbox can start inside ours on macOS. Not tried.
- Whether the network can be cut on both, leaving the broker's listener.
