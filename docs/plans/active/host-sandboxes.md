# Host sandboxes: no container

Status: agreed, in small steps. What exists (the key, worktree, record,
row, `rm`, a plain `exec`):
[lifecycle](../../architecture/instances/lifecycle.md#on-the-host). Its
terminals are to use devsandbox's logins; the rest below is proposed.

For work a Linux container can't do (Xcode, the iOS simulator, macOS
signing, a GPU through Metal), or that needs the Linux host itself (its GPU
stack, KVM, a desktop session). It is no boundary, and only its own user, on
its own host, may start or enter one:
[why](../../architecture/instances/decisions.md#no-container). The other
isolation levels are in [isolation](isolation.md).

## What's missing

| part | on the host |
|---|---|
| resumable sessions, tracked runs | need a host-side home (below) |
| terminals from another machine or the web page | work once sessions do, but give a shell on this host: own permission (below) |
| ports | already on the host: no forward, but two instances of one dev server collide |
| services | kept where the host has a runtime, reached on published loopback ports instead of by name |
| credentials | devsandbox's logins, by env (below) |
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

The aim is convenience: `devsandbox login` once, and every terminal opened
here is logged in, as in any other sandbox. Without it these sandboxes are
the only ones where each tool needs a login of its own.

**First**, what env alone can do, set for the instance's processes only and
writing no file in your home:

- git: `GIT_CONFIG_*`, clearing the helpers it would inherit (Apple's git
  comes with `osxkeychain`);
- Claude Code: `CLAUDE_CODE_OAUTH_TOKEN` holding the phantom,
  `HTTPS_PROXY` at a broker listener on loopback, and
  `NODE_EXTRA_CA_CERTS`.

In a container a feature wires Claude Code. Features are refused here, so
devsandbox holds this wiring itself, for the tools it knows. The listener is
the daemon's, which a plain `exec` can use: no helper, no session.

**Later**, tools that need more:

- a config dir per instance for those with a login file (`CODEX_HOME`,
  `GH_CONFIG_DIR`). A phantom file never lands in your real home, where it
  would replace a real login; a tool with no such variable is not wired;
- the member CA for the others (`SSL_CERT_FILE` and the per-tool ones),
  never in the login keychain, where every app would trust it. Go tools on
  macOS read `SSL_CERT_FILE` only when built with Go 1.27 or later; before
  that they fail TLS to intercepted hosts. Tools that only use the keychain
  can't be wired.

What changes in the broker's guarantees:

- **[The bridge is the identity](../../architecture/credentials/decisions.md#the-bridge-is-the-identity)
  doesn't hold.** There is no bridge: any process of any user on this host
  can connect to a loopback port. The phantom becomes the only proof, so
  calls the broker serves without one (`bare` routes) must be refused here.
- **The credential isn't kept from the process**: it can read the file, or
  approve its own request through the CLI. What's left is one login per
  account, the scopes and fences against mistakes, and `access.log`. The
  OS's own sandbox (next) is what would close this.

## The OS's own sandbox around a terminal

devsandbox starts every process of the instance, so it can start each under
Seatbelt (`sandbox-exec`) on macOS or bubblewrap (`bwrap`) on Linux, as
Claude Code does for its commands. Children inherit it. The process stays on
the host, with the host's tools, and loses what it has no reason to touch:

| | rule |
|---|---|
| writes | the worktree, its git dir, temp dirs, the caches the config names |
| reads | all but `~/.ssh`, devsandbox's credential files, other tools' logins |
| sockets | not the daemon's nor a container engine's: each is a way out |
| network | open at first; only the broker's listener is the stricter step |

It is weaker than a container (the host's kernel, processes and most files
stay visible), but it makes the logins worth more than convenience: the
process holds a phantom and can neither read the credential nor approve its
own request.

**A value of its own**, not something `"none"` does when it can: the
[isolation key is a requirement](../../architecture/decisions.md#isolation-is-a-requirement),
so a host that can't give it refuses. `"none"` keeps meaning no boundary, for
the tools below that can't run inside one.

**macOS**, tried by hand on 13.7 with Xcode 15.2:

- Writes outside the worktree, reads of a denied dir and connections to a
  denied socket or address fail, in children too. One loopback port can be
  left open. Starting a process costs about 20 ms.
- git and ad hoc `codesign` work.
- **It doesn't nest**: `sandbox-exec` inside one is refused. `swift build`
  fails on its package manifest for that reason, and passes with
  `--disable-sandbox`. Claude Code's own sandbox can't start in there
  either.
- `xcodebuild` wants to write under `~/Library` and crashed without it.
  Whether a rule can be narrow enough is unknown, as is the simulator
  (`simctl` hung on that Mac without a sandbox too).
- `launchctl submit` was refused. Other ways to have something outside
  start a process (`open`, Apple events) weren't tried and must be.
- Apple marks `sandbox-exec` deprecated, with no replacement for this use.

**Linux**, from documentation, not tried:

- `bwrap` gives the process its own view of the files, so what isn't bound
  isn't there, and it can have its own network with one socket to the
  broker in it. That socket is the instance's alone, so
  [the bridge is the identity](../../architecture/credentials/decisions.md#the-bridge-is-the-identity)
  holds again. On macOS only the phantom tells instances apart.
- It is a package to install, and Ubuntu from 24.04 on restricts the user
  namespaces it needs: an AppArmor profile for `bwrap` lifts that.
- The session bus has to be hidden, as `systemd-run --user` starts a process
  outside.

## Terminals from elsewhere

A terminal from a peer or a paired device reaches a container today; here it
would be a shell on this host. It stays refused until this host allows it,
with an allowance of its own apart from the existing trust, since people
granted that for containers. A dispatcher's child and placed work stay
refused.

## Steps

1. Logins by env in `exec`: git, then Claude Code.
2. The OS's own sandbox around it. First a trial per OS: a day's work in a
   real project under it (on macOS an Xcode one), and every way out above
   tried.
3. Sessions and tracked runs, then terminals from other machines behind
   their own allowance.
4. Ports, services, and the tools that need a config dir.

Each is usable alone.

## Open questions

- What the value for the OS's own sandbox is called. `"process"` is a
  placeholder.
- Does it refuse what `"none"` refuses from elsewhere (placed work, a
  peer's terminal, a dispatcher's child), or is it boundary enough for some?
  Proposed: the same refusals until the trials are in.
