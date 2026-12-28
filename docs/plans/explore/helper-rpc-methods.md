# Helper RPC methods: processes, stand-ins, container → host

Status: explored, not agreed. Methods on the helper's `RPC` channel
([protocol](../../architecture/helper/protocol.md#rpc)) beyond the
daemon-owned runs of [helper-rpc](../active/helper-rpc.md), which they'd
build on.

## Interactive and untracked processes

Interactive and untracked processes on the same wire shapes as runs:

| Method | Shape | Replaces |
|---|---|---|
| `run.attach` | live run I/O (`stdin`/`stdout`/`resize`/`signal`) | — (interactive runs) |
| `proc.spawn` | untracked process, I/O + `exit`, optional PTY | lifecycle / `vscode-goto` exec |
| `fs.write` | path, mode, owner, atomic; body in `stdin` | boot file, workspace file |

- **PTY**: `run.attach` in TTY mode and `proc.spawn` with a PTY reuse the
  pty code of `src/devsbd/pty_session.rs`
  ([libc by hand](../../architecture/helper/decisions.md#libc-by-hand)).
- **Host policy** in `HelperClient` says who may ask: e.g. no
  `proc.spawn` for dispatcher-originated calls.
- A supervised run with `run.attach` is the shape
  [background agents](../active/background-agents.md#open-questions)
  needs to keep a stdio-only agent running when its client goes.
- **Lifecycle commands via `proc.spawn`?** Central log and queue, but
  makes `run` depend on `serve`. Probably not.

## Worktree stand-ins (`worktrees.sync`)

Worktrees devsandbox didn't make stay unlocked, so `git worktree prune` in
a container still deletes their records
([worktrees](../../architecture/instances/worktrees.md)). The daemon finds
repo `.git` dirs from `/proc/self/mountinfo` and keeps stub `.git` files at
the other worktrees' recorded paths; the result lists the stand-ins
created and removed. `serve` calls it on bridge attach and when `run`/`rm`
add or remove a worktree of a repo the container mounts. No watcher, no
host file.

`checkout = "clone"` doesn't make it moot: it's an opt-in per checkout,
and repeat instances still get worktrees
([One working tree per instance](../../architecture/instances/decisions.md#one-working-tree-per-instance)).

## Container → host `RPC`

The container may open `RPC` streams to the host with the same envelope,
so `CONTROL` can migrate later. Nothing pushes it yet: the
[broker](../../architecture/credentials/broker.md) uses the `HTTP_PROXY`
channel, and new container → host requests are still `CONTROL` ops.
