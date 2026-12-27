# Host sandboxes: no container

Status: agreed, in small steps. What exists (the key, worktree, record,
row, `rm`, a plain `exec`):
[lifecycle](../../architecture/instances/lifecycle.md#on-the-host), and git
and Claude Code logged in there:
[host.md](../../architecture/credentials/host.md). The rest below is
proposed.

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

The credential isn't kept from the process, which can read the file or
approve its own request through the CLI. The OS's own sandbox (next) is what
would close this.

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
own request, once every way out below is closed.

**It comes with `"none"`**, which keeps meaning "no container". It is then a
requirement like the other levels
([why](../../architecture/decisions.md#isolation-is-a-requirement)): a Linux
host without `bwrap` offers to install it (next section) or refuses, and
never starts one bare. What can't run inside one (signing with the keychain,
Swift macros in an Xcode project, tools that start a sandbox of their own)
turns it off with a key the sandbox itself has to write, as for `"none"`.

### What the trials found

Run on throwaway CI machines with fake secrets: macOS 26.7 with Xcode 26.6
building and testing Alamofire, and Ubuntu 24.04 with bubblewrap 0.9
building and testing this repository. An older trial by hand on macOS 13.7
agrees where they overlap. In both, plain rules on files leave the ways out
below open: each needs a rule of its own.

| way out | Seatbelt | bubblewrap |
|---|---|---|
| the credential file, `~/.ssh`, writes elsewhere | closed by the file rules | closed: not mounted, or read-only |
| the daemon's socket | closed by a rule on its path | a read-only bind still connects: it has to be hidden |
| container engine | not tried, a socket like the daemon's | open until `/run` is hidden |
| a process started outside | `launchctl`, `cron`, `at` and `sudo` fail in any profile; `open` and Apple events need `lsopen` and `appleevent-send` denied | `sudo`, `cron` and `at` fail; `systemd-run --user` until `/run` is hidden |
| a tmux server outside | closed by a rule on its socket | closed by a private `/tmp` |
| ssh-agent | open until its socket is denied | the same, wherever the socket is |
| hooks and config in the shared git dir, run by your next `git` outside | open until both are read-only; commits in a worktree still work | the same |
| keychain, clipboard | open until their services are denied | not tried |
| `defaults write`, which changes other apps' settings | open until `user-preference-write` is denied | none |
| signals to your other processes | **still open**: `(deny signal (target others))` didn't stop a `kill` | closed by a pid namespace |
| abstract sockets | none | open until the network is cut too |
| the iOS simulator | **open**, below | none |

**macOS**

- **The simulator is a way out**, accepted as a documented limitation.
  `simctl spawn` has a service outside start the program, which read the
  denied file and wrote where it pleased. Denying the service closes it, and
  then nothing builds for or runs in a simulator.
- The service isn't on every Mac: Xcode's own package installs it
  (`CoreSimulator.framework` under `/Library/Developer/PrivateFrameworks`),
  the Command Line Tools don't. So devsandbox can tell, and says it only
  where it applies.
- Without the simulator a day's work passes: git, `swift build`, `xcodebuild`
  for macOS and for a generic iOS device, both unsigned, and the macOS tests.
- With it, an app builds for the simulator. Its tests weren't seen to pass:
  the rule that closes ssh-agent (every socket under `/private/tmp`) also cut
  Xcode off from its test runner, so ssh-agent's needs a narrower one.
- **It doesn't nest.** SwiftPM and the compiler's macro plugins start a
  sandbox of their own and fail. `swift build --disable-sandbox` and
  `OTHER_SWIFT_FLAGS="$(inherited) -disable-sandbox"` get past it, and
  devsandbox can't set either for an Xcode project by env.
- Signing with a real identity needs the keychain, which has to be closed.
  Not tried.
- One loopback port can be left open, for the broker's listener. A process
  costs about 20 ms more to start (both on 13.7).
- Apple marks `sandbox-exec` deprecated, with no replacement for this use.

**Linux**

- With `/run` and `/tmp` private and namespaces for processes and IPC, only
  abstract sockets and an ssh-agent socket left in view stayed reachable.
  Cutting the network closes the first.
- With no network at all, one socket bound in reached a server outside. That
  socket is the instance's alone, so
  [the bridge is the identity](../../architecture/credentials/decisions.md#the-bridge-is-the-identity)
  holds again. On macOS
  [the proxy password](../../architecture/credentials/decisions.md#a-password-is-the-identity-on-the-host)
  still tells instances apart.
- A day's work passes: git, `cargo check`, and 4782 of this repository's
  unit tests. 64 failed, those seen mostly for want of a container engine or
  the embedded helper; the list was cut short. The site's build failed as
  Astro writes under `~/.config`: caches and tool config need naming.
- `/dev/kvm` works when passed in. A process costs 3 ms more to start.
- **Ubuntu 24.04 refuses `bwrap` as installed.** It takes an AppArmor
  profile, loaded with `sudo`. The one Ubuntu ships in `apparmor-profiles`
  works, and stops a `bwrap` inside ours; one that only allows `userns` lets
  it nest.
- Without `--die-with-parent`, what runs inside outlives a killed `bwrap`.

**Claude Code** starts and sends its requests under both, against a stand-in
server. With `~/.claude` read-only it still runs but can't save its
sessions, so it needs a `CLAUDE_CONFIG_DIR` of its own, or that dir
writable. Its own sandbox can't start inside Seatbelt, nor inside `bwrap`
under Ubuntu's profile.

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

1. The OS's own sandbox around `exec` and the lifecycle commands, on Linux,
   then macOS. Until step 2 a Linux host without `bwrap` is refused, with
   how to install it.
2. `devsandbox install deps`, and the offer at a start, on a terminal and in
   the dashboard, for gVisor and `bwrap`.
3. Sessions and tracked runs, then terminals from other machines behind
   their own allowance.
4. Ports, services, and the tools that need a config dir.

Each is usable alone.

## Open questions

- Does it refuse what `"none"` refuses from elsewhere (placed work, a
  peer's terminal, a dispatcher's child), or is it boundary enough for some?
  Proposed: the same refusals, as both leave the host's kernel and most of
  its files in view.
- On macOS, how signals to the user's other processes are stopped, and
  whether signing with a real identity can work with the keychain closed.
