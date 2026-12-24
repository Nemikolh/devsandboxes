# Host sandboxes: no container

Status: exploring, not agreed. Nothing built.

`isolation = "none"`: an instance devsandbox tracks but runs straight on
the host, as your user. For work a Linux container can't do (Xcode, the iOS
simulator, macOS signing, a GPU through Metal) that should still get a
worktree per instance, a row in the dashboard and terminals reachable from
your other machines. The other isolation levels are in
[isolation](../active/isolation.md).

It isn't a sandbox in the security sense, and nothing below makes it one:
whatever runs there can read `~/.ssh`, devsandbox's credential files and
its daemon's socket. So it is opt-in by name, never a fallback for a host
with no runtime, and every listing marks it as `host`.

## What carries over

| part | on the host |
|---|---|
| worktrees, branches, `checkout = "clone"`, `.worktreeinclude`, `rm`, `done` | as is: host-side git already |
| names, records, profiles, dashboard rows | as is, plus a kind on the record |
| `exec`, resumable sessions, tracked runs | need a host-side home (below) |
| terminals from another machine or the web page | work once sessions do, but give a shell on this host: own permission (below) |
| lifecycle commands | run on the host, in the worktree |
| `containerEnv`, `remoteEnv` | the session's env |
| VS Code | opens the folder, no attach |
| ports | already on the host: no forward, but two instances of one dev server collide |
| services | kept where the host has a runtime, reached on published loopback ports instead of by name |
| credentials | convenience only (below) |
| `image`, `build`, `features`, `mounts`, `caches`, `privileged`, `containerUser`, `remoteUser`, `identity` | no meaning: refused at config load, inherited ones included |
| `autostart` | reruns `postStartCommand` after a boot |

## Shape

- **Not a `Backend`.** The trait is container-shaped (images, networks,
  labels, inspect), and its callers splice `exec` argvs. A fake backend
  would answer "not applicable" to most of it. The record says where the
  instance runs, a container on a runtime or the host, and the few verbs
  that mean something there branch on it once.
- **Liveness needs a definition.** The runtime is the truth for containers
  ([files are the truth](../../architecture/decisions.md#files-are-the-truth));
  here nothing runs until a session does. Proposed: the instance is `ready`
  while its worktree exists, with a count of sessions and runs; `stop` ends
  those. A process that detached itself escapes `stop`: macOS has no
  cgroups to catch it.
- **Sessions outlive the daemon**, which is replaceable, so they need a
  process of their own. The helper's session and run code already compiles
  and has tests on macOS, but the helper ships for Linux only and its paths
  are fixed and root-owned (`/run/devsandbox`, `/var/lib/devsandbox`).
  Proposed: the same code run by the `devsandbox` binary itself, one
  process per instance, with a dir of its own under the data dir.
- **Ports**: a port per instance handed out through an env var the config
  names, so parallel worktrees don't fight over 3000.

## Credentials

The aim: a terminal opened here uses devsandbox's logins, not the ones in
your home. All of it is env, set for the instance's sessions only:

- `HTTPS_PROXY` and base URLs pointing at broker listeners on loopback;
- `GIT_CONFIG_*` for git, clearing the helpers it would inherit (Apple's
  git comes with `osxkeychain`);
- a config dir per instance for tools with a login file
  (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GH_CONFIG_DIR`). A phantom file
  never lands in your real home, where it would replace a real login; a
  tool with no such variable is not wired;
- the member CA through env (`SSL_CERT_FILE` and the per-tool ones), never
  in the login keychain, where every app would trust it. Go tools on macOS
  read `SSL_CERT_FILE` only when built with Go 1.27 or later; before that
  they fail TLS to intercepted hosts. Tools that only use the keychain
  can't be wired.

What changes in the broker's guarantees:

- **[The bridge is the identity](../../architecture/credentials/decisions.md#the-bridge-is-the-identity)
  doesn't hold.** There is no bridge: any process of any user on this host
  can connect to a loopback port. The phantom becomes the only proof, so
  calls the broker serves without one (`bare` routes) must be refused here.
- **The credential isn't kept from the process**: it can read the file, or
  approve its own request through the CLI. What's left is one login per
  account, the scopes and fences against mistakes, and `access.log`.

## Who may start one

A host sandbox is code execution on the host, so every path that starts or
enters one from elsewhere has to be closed first:

- **Dispatchers**: a container asking for a host child would be an escape
  by design. Refused, with no allowance.
- **Fleet**: placed work is refused by the worker policy unless
  `member.toml`'s `[allow]` says so, as `initializeCommand` is.
- **Terminals from a peer or a paired device**: today those reach
  containers; here they'd be a shell on this Mac. Off until allowed on this
  host, apart from the existing trust, since people granted that for
  containers.
- **`extends`**: a template can't bring `isolation = "none"` in; the
  sandbox itself says it.

## First cut

1. A host instance: the config key, the refusals above, worktree, record,
   dashboard row, `rm`. `exec` runs a plain process in the worktree.
2. Sessions and tracked runs, then terminals from other machines behind
   their own allowance.
3. Credentials by env, git and Claude Code first.
4. Ports and services.

Step 1 alone tells whether the rest is worth it.

## Open questions

- The word: `isolation = "none"` under `[sandbox.*]`, or a table of its own
  (`[host.*]`) so nothing unsandboxed is ever called a sandbox?
- Is step 3 worth it against keeping your host logins, given it protects
  nothing from the process itself?
- A middle level that limits writes to the worktree with the OS's own tools
  (Seatbelt on macOS, bubblewrap on Linux, as Claude Code's sandbox does)?
  Xcode's own use of Seatbelt may not nest.
- Would a macOS guest do instead? Lima 2.1 announced them; a guest would
  keep a real boundary. Not looked into.
