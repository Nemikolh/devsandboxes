---
name: devsandbox-cli
description: |
  Use the devsandbox CLI to create, run, exec into, and tear down devcontainer-based sandboxes from a devsandboxes.toml file.
  Covers every subcommand, ordered by how useful each is to an agent, plus a devsandboxes.toml overview (full format: the `config-toml-spec` skill).
---

# devsandbox CLI

`devsandbox` manages devcontainer-style sandboxes directly on a container runtime
(docker / podman / Apple `container`) — no devcontainer CLI, no daemon to set
up (its own host daemon starts on demand, see below). One
`devsandboxes.toml`, outside of any project, holds every sandbox of a
workspace: add a sandbox to it rather than a new config per project (separate
configs split workspaces, e.g. work vs personal).

It defines templates, sandboxes, and shared services; the CLI derives containers, networks,
mounts, caches, and VS Code wiring from it.

Everything it creates is name-prefixed `devsandbox-`, so it is discoverable with a
plain `docker ps`. Docker is the source of truth for liveness; host state is a
single TOML file (see [State](#state)).

## Install

Binary name is `devsandbox`. From the repo root:

```bash
cargo install --path .        # puts `devsandbox` on PATH (~/.cargo/bin)
# or, without installing:
cargo build --release         # -> target/release/devsandbox
```

Requires a container runtime on PATH and `git` (worktrees) and `curl` (fetching
`features`). Select the runtime with `DEVSANDBOX_RUNTIME=docker|podman|container`;
default is `container` on macOS, `docker` elsewhere (a sandbox with
`isolation = "none"` needs none). An unknown value warns and
falls back to the default. A sandbox's `runtime` key wins over both, and an
existing instance stays on the runtime it was created on.

`-C <dir>` (global flag) points any command at a different config root; default is
the current directory.

`run`, `rebuild`, `start`, `stop` and `rm` do their work in the per-user host
daemon (`devsandbox serve`, started on demand; Linux and macOS) with the
calling shell's environment, and stream their output and exit code back as if
they ran in place. Killing the terminal doesn't stop them; Ctrl-C still
cancels (exit 130). With no daemon reachable they print one `warning:` line and
run in-process. `-d` / `--detach` on `run`, `rebuild` and `start` returns once
the instance is registered, printing only its name (`run -d --json`: the run
record); follow the rest with `logs --build <name> --follow`.

## devsandboxes.toml

TOML, not JSON (`devsandboxes.yaml` / `.yml` work too, same schema). Three top-level table families:

- `[template.<name>]` — reusable property sets, referenced via `extends`.
- `[sandbox.<name>]` — a devcontainer definition plus devsandbox extras.
- `[services.<name>]` — sidecar containers (databases, etc.).

Sandbox/template keys use devcontainer **camelCase** (`postCreateCommand`, `containerEnv`, …);
devsandbox extras (`folder`, `services`, `caches`, `persist-shell-history`, `shell-rc`, …) are
additions on top. Unknown keys are a **hard error**; valid devcontainer properties that aren't
implemented parse but warn at `run`. `extends` deep-merges templates: tables recurse, **arrays
concatenate**, scalars are replaced.

**For the full format** — every key, merge rules, `${…}` variables, services, what's implemented —
use the `config-toml-spec` skill.

### Minimal example

```toml
[services.database]
image = "postgres:16"
scope = "global"

[template.base]
caches = ["pnpm"]
persist-shell-history = true
[template.base.features]
"ghcr.io/devcontainers/features/node:1" = { version = "lts" }

[sandbox.web]
extends = "base"
folder = "../web"
services = ["database"]
image = "mcr.microsoft.com/devcontainers/base:ubuntu"
postCreateCommand = "pnpm install"
customizations.vscode.extensions = ["dbaeumer.vscode-eslint"]
```

## Commands (most to least useful for an agent)

`<name>` accepts an **instance name**, a **sandbox config name**, or a **repository folder basename**. An exact
instance name (or instance id) always wins: with instances `web` and `web-2`, `web` is the instance `web`. Only when
nothing matches exactly do sandbox/folder names count, and ambiguity there errors on a non-TTY (prompts on a TTY). Most commands are non-interactive-safe; anything needing a choice bails with the options
listed when stdin is not a TTY. With [machines](#machines) registered, a bare `<name>` is also looked up on every
machine; `<machine>/<name>` and `@/<name>` (this host) qualify it.

Omitting `<name>` on `exec`, `stop`, `start`, `rebuild`, `rm`, `rename` and `port` opens a pick list on a TTY
(`stop`: instances with something running, `start`: stopped ones, `rebuild`: changed config first; `rename` then asks the new
name). Off a TTY it is a missing-argument usage error (exit 2), like any required argument: **always pass
`<name>` from scripts**. `port <port>` alone forwards that port from a picked instance.

An instance whose sandbox says `isolation = "none"` has no container: it is a
folder on the host, its status reads `host`, and `exec` runs there as the
host user, inside bubblewrap (Linux) or Seatbelt (macOS) unless the sandbox
says `os-sandbox = false`. In there only the folder, its git dir, a temp
dir (`$TMPDIR`) and package caches of its own can be written, plus the
sandbox's `os-sandbox-write` paths; installing dependencies works as usual;
the user's logins, ssh keys and agent are out of reach, git's config and
hooks are read-only, and `devsandbox` itself refuses to run. On Linux it needs
bubblewrap, which `devsandbox install deps` sets up; the error says so. After
`devsandbox login github`, `anthropic` or `chatgpt`, `exec` there logs in git
and `gh` (the instance's own GitHub repos only), Claude Code or Codex; without,
they have no login, or the user's own with `os-sandbox = false`. On macOS `gh`
must be built with Go 1.27 or later. Claude Code, Codex and `gh` have config
dirs of the instance's own there, without the user's settings. `run`, `exec`, `rm`, `rename`, `done`, `profile`,
`ps` and `logs --build` work on it, `code` opens its folder, and
`rebuild`, `logs`, `inspect` and `port` without `--service` are refused, and so
is `start` when it has no services (`--all` skips it). Its `services` run in
containers, stopped by `stop`; `start` brings them back, after a reboot too, and
runs no lifecycle command. They have no hostname there: use
`127.0.0.1` and the port in the variable its `port-env` names (`$DB_PORT`). When its sandbox has `port-env`, each instance has ports of its own in
those env vars, the same until `rm`: start servers on `$PORT`, not on a fixed
port. `run` prints them (`port: PORT=3001 (3000 is taken)`), and `ports` in
`run --json` and `ps --json` has them. `ps` counts what runs in it, `host (1 session, 2 runs)`: a run is an
`exec` without a terminal or a lifecycle command that still runs or left
something in the background. `stop` ends all of it (`stop --all` too) and
succeeds when nothing runs; `rm` ends it first. With `os-sandbox = false`, a
process that detached itself (`setsid`) is neither counted nor ended. It is made, stopped and removed from that host's own
command line or dashboard only. Another machine can `exec` in it, and a paired
browser open terminals, once the user allowed it there by name (`machine set
<name> --host-terminals on`, `web set <device> --host-terminals on`), never with
`os-sandbox = false`; the refusal names the command, the user's to run, never an
agent's. To apply a config change, or after a failed lifecycle command,
`rm` it and `run` again.

1. **`exec [-i] [-t] <name> [cmd…]`** — run a command inside the instance. Runs in
   the workspace dir and honors the recorded `remoteEnv` / `remoteUser`. Exits
   with the command's own status. This is the agent's main way to do work inside a
   sandbox. `--` is only needed when the command's first word is a devsandbox
   flag (`-i`, `-t`, `-h`/`--help`, `-C`/`--dir`): those are parsed as flags
   anywhere before the command (`exec web -- -t`). Non-interactive commands
   need neither `-i` nor `-t`: with neither flag, a command gets `-i -t` only
   when stdin and stdout are both TTYs, else plain piped stdio.

   Without `cmd` it opens a login shell (zsh, else bash, else sh). With neither
   flag given that shell gets `-i`, plus `-t` when stdin is a TTY; any explicit
   flag is used as given instead.

   ```bash
   devsandbox exec web pnpm test
   devsandbox exec web          # interactive login shell on a TTY
   ```

   With a TTY, on an instance with the devsbd helper or with
   `isolation = "none"`, the command runs in a
   **session** that outlives the client (no idle timeout).
   `--sessions` lists them; `--attach[=ID]` takes one over (no ID: the one
   detached, else the one running); `--end ID` ends one (SIGHUP, SIGKILL
   after 2 s); `--session ID` runs in session ID, attaching if it is live.
   `--service NAME` opens a terminal in the instance's service container
   instead (needs a TTY, never a session; not with `isolation = "none"`).

2. **`run [sandbox] [--name <n>] [--branch <b>] [--base <ref>] [--profile <p>] [-d]`** — create/start an instance in the **background**.
   Prints the instance name on stdout, but child output (image builds,
   `docker run`, git, hooks) may precede it and an autostart pass may follow
   it with its own lines. **`--json`** sends all of
   that to stderr and prints only
   `{"schema":1,"data":{"name","instance_id","sandbox","container","workspace","folder","base_folder","worktree","branch"}}`
   (`worktree`/`branch` are `null` without a worktree, `container` with
   `isolation = "none"`) — prefer it when scripting.
   On a non-TTY the sandbox arg is **required** (a usage error listing the
   available names, exit 2). On a TTY without it, `run` asks the sandbox,
   then where to run it when more than one place can (this host, each
   machine defining it, `auto` = `--place` when the fleet has a control
   plane). Behavior worth knowing:

   - Never reuses an instance: a taken name is an error (`start <name>` restarts
     a stopped instance, `rebuild <name>` recreates a drifted one).

   - An instance name (`--name`, or the default from the sandbox key) is a
     letter or digit, then letters, digits, `_`, `.` and `-`, at most 200
     bytes, with no `..` and not ending in `.` or `.lock`; anything else is
     refused before the run starts. `/` is never part of a name:
     `<machine>/<name>` addresses another machine's instance.

   - A **second `run` against a folder already live** creates a git **worktree**
     under `.worktrees/<instance>` on a fresh `sandbox/<instance>` branch, and a
     `<sandbox>-<n>` instance name — the two containers never share a checkout.
     `--branch <name>` naming an existing branch checks it out instead (a local
     one as is, a remote-only one as a local branch tracking `origin/<name>`);
     a branch checked out elsewhere is an error naming where. `--base <ref>`
     sets a new branch's start point (e.g. `origin/develop`).

   - `--profile <p>` picks one of the sandbox's `profiles` (default: the
     last one chosen for that sandbox, else its first); `profile <name>`
     shows or switches it later.

   - `--place` asks the fleet's control plane where to run it (see
     [Machines](#machines)); `--reprobe` re-detects the runtime's
     user-namespace mode.

   - **Drift**: reusing a container that no longer matches the current config
     only _warns_, saying why (`config changed`, `build changed (<parts>)` naming
     the dockerfile or the feature references that moved, or both); `rebuild
     <name>` applies the changes without losing the worktree.

   - A failed lifecycle command aborts `run` but **keeps the container** so you can
     `exec` in to debug.

3. **`logs <name> [-n N]`** — last N lines (default 50) of the container's
   stdout+stderr, verbatim; prints `(no log output)` when empty. `<name>` also
   accepts a raw devsandbox container name (with or without the `devsandbox-`
   prefix), so service containers work: `devsandbox logs devsandbox-svc-<proj>-database`.
   First stop when a lifecycle command or service misbehaves.

   **`logs --build <name> [-f|--follow]`** prints the instance's build log
   instead: everything its last `run`/`rebuild`/`start` printed (image build,
   lifecycle commands, git, the final error), from
   `<data>/devsandbox/logs/<instance_id>/build.log` (the one before is
   `build.1.log`; `rm` deletes both, as does a rolled-back `run`). `--follow`
   keeps printing while the instance is still being built and exits once it's
   up, failed, or gone. Only the daemon's own autostart pass writes no build log.
   A build that ran on a terminal logged one's output (colours, docker's
   redrawn progress): a terminal gets it as is; piped, it's plain text, the
   redraws collapsed to their final state (with `--follow`, escapes stripped
   as they come, so redrawn lines repeat).

4. **`inspect <name>`** — pretty-printed runtime `inspect` JSON (config, mounts,
   networks, env, exit code). Same name resolution as `logs`, service containers
   included. Keys are colour-highlighted on a TTY only; piped output (or
   `--json`) is plain JSON, safe to parse.

5. **`ps [-a] [--json]`** — list instances, as the dashboard shows them: the running
   ones (and those still being created); `-a` adds stopped and missing ones. Columns:
   NAME, SANDBOX, STATUS, UPTIME, CPU, MEM (plus PROFILE when an instance has one,
   RUNTIME when they are on more than one container runtime, and MACHINE when machines are registered: `@` is this host). With machines, their
   instances are listed too; one that doesn't answer is a `warning:` line. `--json` is
   the full snapshot (sandboxes, instances, services) for scripts; an instance's or
   service's `drift` is `null` or `{"kind": "config"|"build"|"both", "parts": [...]}`. Services aren't
   listed: see `service ls`.

6. **`ls [--json]`** — list sandbox _configs_ from `devsandboxes.toml` (NAME, SOURCE, FOLDER,
   SERVICES, EXTENDS). Use to discover what can be `run` and to catch config
   parse/validation errors.

7. **`stop <name>`** / **`stop --all`** — stop the instance container + its isolated service
   containers. Idempotent (already-stopped/missing is fine). State survives;
   **`start <name>`** / **`start --all`** (`-d` as for `run`) restarts it,
   services included.

8. **`rebuild <name>`** / **`rebuild --all`** (alias `recreate`; `-d` as for `run`) — recreate the
   instance's container from the current config when it has drifted; the
   worktree, branch, instance name, and per-instance state (shell history,
   `${instance}` mounts) are kept and the lifecycle commands re-run. No drift →
   no-op (safe to run speculatively); `--force` recreates anyway (picks up
   devsandbox-side behavior changes the drift hashes cannot see). `--all`
   rebuilds every drifted instance (every instance with `--force`), skipping
   ones from other config roots. The fix for the config-drift warning. A
   changed `checkout` moves the instance's `folder` to its clone, or back to
   your checkout (the clone left, its path told); refused for a worktree
   instance, or when another instance binds the new base directly (`--all`
   skips those with a note). A `runtime` naming another container runtime than
   the instance's moves it there: the container, its isolated services (which
   start empty on the new one) and network are removed from the old runtime
   first. With isolated services it asks before deleting their data; off a
   TTY (or with `-d`) it is refused, and `--force` is not a yes: tell the user
   to run `devsandbox rebuild <name>` in a terminal. Refused with nothing
   changed when either runtime doesn't answer, when the instance has named
   volumes of its own (take the key back, or `rm` it, which deletes them, and
   `run` again), when a service's fixed host port is held by a container that
   stays (often a global service's copy on the old runtime), or when the new
   runtime lacks a required GPU or isolation. `--all` skips those and exits
   with an error. Shared volumes and global services stay on the old runtime,
   not deleted. To move back, set `runtime` to the old one and rebuild:
   removing the key moves nothing.

9. **`rm <name> [--delete-branch | --keep-branch] [--force]`** — remove container, its
   worktree, isolated services, per-instance network, and the state entry.
   Managed shell history is **kept** so a rebuilt instance inherits it. Global
   services are left for `gc`. A worktree with uncommitted or untracked changes
   makes `rm` refuse up front, removing nothing: commit, stash or discard them
   first, or pass `--force` (`-f`) to discard them. `--force` also warns and
   moves on when a teardown step fails, so the instance always leaves state.
   When the instance's container runtime doesn't answer, `rm` stops before
   removing anything: start the runtime, or pass `--force` to forget the
   instance and leave its container there (it discards uncommitted changes
   as well). Branch handling applies to the worktree's current branch (the
   recorded one when detached), never the remote's default branch:
   `--delete-branch` deletes it (`git branch -D`, unmerged commits too),
   `--keep-branch` keeps it. With neither, `rm` runs `git fetch --prune origin`,
   then deletes it without asking when all its commits are on its remote branch
   or its upstream is gone (merged PR). Otherwise it prompts on a TTY and keeps it
   off one. The recorded branch is deleted along with it when it is an ancestor.
   Scripts that need a local-only branch gone must pass `--delete-branch`.

10. **`gc [--force]`** — reap shared services no live instance references, orphaned
   networks, orphaned shell-history files, per-instance caches and
   per-instance bind dirs (`--force` skips the per-entry confirm) and agent
   links. With instances on several container runtimes it cleans each; one
   that doesn't answer is skipped with a warning, nothing on it deleted, and
   `gc` exits non-zero. Housekeeping, not part of a normal task loop.

11. Less common:
   - **`profile <name> [<profile>]`** — show an instance's profile and what
     its sandbox allows, or switch it (no restart). Exact instance name.
   - **`rename <name> <new>`** — rename an instance (state only; the
     container keeps its name). Exact instance name; the new one follows
     `run --name`'s rule. On a TTY either may be omitted: picked / asked.
   - **`done <name>`** / **`undone <name>`** — mark an instance done (kept
     as is, shown dimmed) / clear the mark.
   - **`port <name> [--service <s>] [--address <ip>] <port|host:port>…`** —
     forward instance or service ports to the host until Ctrl-C (a global
     service needs no `<name>`).
   - **`vscode <name> [--goto PATH[:LINE[:COL]]]`** — open VS Code attached
     to the instance.
   - **`service ls [--json]`** / **`service rebuild <svc>`** — list services /
     recreate one and rewire running sandboxes in place.
   - **`inbox ls|show|reply|act|submit|done|reopen`** — Inbox threads
     (docs/reference/inbox-cli.md).
   - **`update <name> [args…]`** — run a feature's update now (e.g. `gh`;
     args go to its command, e.g. a version), in a throwaway container from
     the newest sandbox image built with the feature
     (docs/reference/update-cli.md).
   - **`login <credential>[@<profile>] [--shared] [--feature <ref>]
     [--kind <kind>]`** — store a
     credential on this host for sandboxes' brokered calls (the user's to
     run: it asks for the secret, or for a code entered on the provider's
     page). A built-in claim's kind as the name or
     `--kind` (`devsandbox login anthropic`, a pasted `claude setup-token`
     token; `devsandbox login chatgpt`, a code entered at
     `https://auth.openai.com/codex/device`; `devsandbox login mcp:linear`
     (or `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`,
     `mcp:intercom-eu` for an EU-hosted Intercom workspace, `mcp:paypal`,
     `mcp:stripe`, `mcp:atlassian`), a browser
     login to that MCP server (Linear's, Cloudflare's, Intercom's and
     Stripe's also take a pasted API key or token), which every sandbox's agents then use with no MCP auth
     config) logs in with no
     approval question; otherwise `--feature` names
     the feature whose claim it is for (docs/reference/credentials-cli.md).
     `<credential>@<profile>` (`anthropic@personal`) logs in the secret
     only that profile uses, so a second account of one kind lives under
     the same credential; `--shared` logs in its shared secret; a
     bare name asks which on a terminal when several profiles are known
     (with one, it logs in that profile's own secret if the credential
     has one, else the shared secret). `--profile` is the old spelling,
     going away.
   - **`access pending`**, **`access approve <request> [--for
     once|instance|always] [--name <credential>]`**, **`access deny
     <request>`** — list and answer the permission requests sandboxes'
     calls wait on (the user's to answer, never an agent's). A login request
     (`SCOPE` `login`: a sandbox's login brought back an account's tokens)
     takes only a plain `approve` (once) or `deny`; `--name` picks the
     credential it creates when it is new.
   - **`access ls [<credential>] [--json]`** — this host's credentials,
     never a secret: claim versions, rules, and each secret (the shared
     one with the profiles it reaches, then each
     `<credential>@<profile>`) with its token state, expiry and the
     instances using it. **`access revoke <credential>[@<profile>]
     [--shared] [--version <v>] [--yes]`** (the user's to run)
     drops one profile's secret (`@<profile>`; the shared secret when
     no other profile uses it, as a login for that profile would
     replace it), the shared secret
     (`--shared`), one claim version, or the whole credential (a
     bare name; asks which on a terminal when it holds several secrets,
     `--yes` for the whole credential off one).
   - **`web start [--port N] [--reach local|network|tailscale …]`**,
     **`web stop`**, **`web status`** — the web dashboard's server, run by
     devsandbox serve: `start` runs it now and whenever the daemon starts
     (saved with its port, 7690, the next free one above while it is
     taken, and its reaches in `daemon.config.toml`; `--reach` repeats or
     takes a comma list, any combination of: `local`, this machine
     (`127.0.0.1`); `network`, plain HTTP on the LAN address only; and
     `tailscale`, HTTPS on the user's tailnet as its own
     device `devsandbox-<machine>`, at
     `https://devsandbox-<machine>.<tailnet>.ts.net/`, needing MagicDNS
     and HTTPS certificates on in the tailnet but no Tailscale app; a
     reach left out opens nothing; without `--reach` the saved set, else
     `tailscale` alone once that device has logged in, else `local`
     alone; its first
     start needs a one-time login (the user's): `web start`, `web status`
     and the dashboard's Web UI tab show `log in to add this machine's
     dashboard node to your tailnet: <url>`, `--json` the `tailscale`
     choice's `why`, `log in at <url>`; a headless machine sets `[web]
     tailscale-auth-key` instead) and prints where to reach it; `stop`
     stops it and keeps it stopped; `status` says whether it runs, each
     reach that is on with its address, the node's state, and its last error (the port in use). A browser
     opening the address pairs by a code the user approves.
     On `tailscale`, every tailnet device reaches the node under the
     default policy. A policy only allows, so narrowing it means
     **replacing** the default allow-all grant (`{"src": ["*"], "dst":
     ["*"], "ip": ["*"]}`), which changes what every device reaches: keep
     grants for the rest of the tailnet, none covering the node. The
     recommendations: own devices only, `{"grants": [{"src":
     ["autogroup:member"], "dst": ["autogroup:self"], "ip": ["*"]}]}`;
     one phone on HTTPS, both named in `hosts` (addresses from the admin
     console; IPv6 needs its own entry) with
     `{"src": ["<phone>"], "dst": ["<node>"], "ip": ["tcp:443"]}` as the
     node's only grant; or a node joined with an auth key tagged
     `tag:devsandbox`, with `tagOwners` for the tag and grants to
     `tag:devsandbox` on `tcp:443`. Never Funnel. The 6-digit pairing
     code stays the only way in whatever the policy.
   - **`web pending [--json]`**, **`web approve <code>`**, **`web deny
     <code>|<request>`** — list and answer the requests of browsers asking
     to pair with the web dashboard (the user's to answer, never an
     agent's): `approve` takes the 6 digits the device shows (`482913` or
     `482 913`), `deny` that code or the request's id (`P-…`).
   - **`web devices [--json]`**, **`web rename <device> <name>`**, **`web
     revoke <device>`** — the paired browsers: id (`D-…`), name, when each
     paired and was last seen; `<device>` is an id or a unique name.
   - **`web set <device> --host-terminals on|off`** — let that browser open
     terminals in this host's `isolation = "none"` instances: a shell on this
     host as the user, inside the OS's sandbox. Off by default; off hangs up
     what it has open. The user's choice, never an agent's. Every
     `web` command takes `--json` and goes through devsandbox serve. Local
     only.
   - **`guard ls [--json]`** — what the git guard set aside from the
     checkouts' `.git` (a planted key, hook, pointer or remote URL), or
     moved out of it (a `core.hooksPath`, into the sandbox's own git
     config), newest first: id
     (`G-…`), instance, path, time, every finding, what was put back, and
     the user's answer (`--json` `answer`: `pending`, `kept`, `dismissed`).
     `run`, `rebuild`, `start`, `stop` and `rm` on a terminal (not
     `--json`) ask the user about each pending item of the instance's
     checkouts once they succeed; a failed one names `guard keep` /
     `guard dismiss` for each instead. Each pending item is also a
     `guard` thread in the Inbox (`inbox ls`), answered in the dashboard;
     `inbox act|done|reply` refuse it, naming `guard keep` / `guard
     dismiss`.
   - **`guard keep <id>`** — record that item's findings as the user's and
     put it back (a moved `core.hooksPath` back into the checkout's
     config; the user's to run, never an agent's); refused when its
     path or the set-aside item changed since; a directory or an item too
     big to check is only recorded, left for the user to move back by
     hand. Local only.
   - **`guard dismiss <id>`** — leave that item set aside (the user didn't
     make the change), so no command asks about it again; `guard keep`
     still takes it back later. The user's to run, never an agent's. Local
     only.
   - **`fetch [<machine>/|@/]<instance>`** — bring an instance's branch and
     a WIP commit of its uncommitted work back into your checkout as hidden
     refs, leaving your branches, index and working tree alone. A local
     instance on `checkout = "clone"`: its `folder` and each `folders`
     clone land in that folder's checkout as
     `refs/devsandbox/clone/<instance>/heads/<branch>` and `…/wip` (WIP
     only for a detached tree); one binding your checkout is refused (its
     work is there already). A placed one: `refs/devsandbox/<machine>/<instance>/…`
     (needs devsandbox serve). A bare name is this host's instance when one
     matches, else a placement's. Look with `git log refs/devsandbox/clone/<instance>/wip`.
   - **`endpoint [--no-start] [--listen <path>] [<machine>/]<name> <endpoint>`** — pipe stdin/stdout to an endpoint of
     the instance (an in-container unix socket, or a command run per
     stream, one of its features declares; `ps --json` lists them), like `ssh -W`: a transport to spawn.
     Raw bytes both ways; stdout carries only the endpoint's, errors go to
     stderr (exit 1). Exits 0 when the endpoint ends its side or stdout
     closes; stdin's EOF is passed on as a half-close. A stopped instance
     is started first and the endpoint opened once its helper is up (no
     output while it waits); `--no-start` fails instead. `--listen <path>`
     serves the endpoint on a unix socket at `<path>` instead (for clients
     that connect, e.g. `codex --remote unix://<path>`): one endpoint
     stream per connection (at most 64 at once), half-closes passed on; a
     failed open is printed to stderr and closes that connection only. It
     prints `listening on <path> for [<machine>/]<instance>/<endpoint>` to
     stderr, runs until SIGINT/SIGTERM and removes the socket on exit; an
     existing socket someone listens on, or any other file at `<path>`, is
     refused, and so is an endpoint a local instance doesn't declare
     (before listening). `<machine>/<instance>` opens an instance of that
     fleet member (exact name or id there) over the fleet link, through
     this host's daemon; the member must lend it (as for a terminal), a
     stopped one is started there first unless `--no-start`, and its endpoint is
     checked only when each stream opens. The global `--machine` is
     refused. Needs `devsandbox serve` (started if needed).
   - **`install gvisor [--runtime docker|podman] [--remove] [--yes]`**: sets
     up gVisor for `isolation = "gvisor"` (Linux; docker or rootless podman).
     It changes the host, with `sudo` and a docker reload on docker: when a
     `run` refuses for want of it, tell the user to run it in a terminal
     rather than passing `--yes` yourself. Off a terminal and without
     `--yes` it only says what it would do, and fails. `--remove` is
     refused while a container uses it.
   - **`install deps [--yes]`**: installs what the sandboxes of this config
     need on this host and don't have: gVisor on the runtime each
     `isolation = "gvisor"` one uses, and on Linux bubblewrap (with its
     AppArmor profile on Ubuntu 24.04) for `isolation = "none"`. It lists
     what is missing, then shows each plan and asks. Exit 1 when something
     can't be set up, named with why. On a terminal, `run`, `start`,
     `rebuild` and `exec` offer the same and then go on. Off one, or for
     another machine, they are refused naming this command: as for
     `install gvisor`, tell the user to run it, on that machine, rather
     than passing `--yes` yourself.
   - **`serve [--keep-alive]`**, **`serve install|uninstall`**, **`api
     --stdio`** — the host daemon in the foreground, from login, and its API
     relayed over stdin/stdout (plumbing).

12. **`devsandbox`** (no subcommand) — opens the interactive **TUI dashboard** on a
    TTY; prints help and exits `2` otherwise. **Not for agents** — it takes over
    the terminal.

Output is coloured only on a TTY, unless `--color always|never` (global)
says otherwise; `DEVSANDBOX_NO_COLOR`/`NO_COLOR` turn it off and
`DEVSANDBOX_FORCE_COLOR`/`FORCE_COLOR` on (the `DEVSANDBOX_` ones win).
Piped/captured output is plain text unless forced; `--json` never has colour.

## Machines

Sandboxes on other hosts, over ssh (Linux and macOS; `machine add` offers
to copy this devsandbox there when it has none or another version). The
local host daemon keeps the list and talks to each machine's daemon; both
ends end up in one fleet.

```bash
devsandbox machine add me@my-server            # link it; its config roots are the ones it lists
devsandbox machine add ssh://me@box:2200 --name box
devsandbox machine add me@my-server --agent    # with `agent` on
devsandbox machine add me@my-server --allow gpus,publish   # what placed work may use there
devsandbox machine ls [--json]                 # NAME TARGET ROOTS AGENT HOST TERMINALS STATE VERSION CAPACITY
devsandbox machine set box --agent on|off      # change a machine's `agent`
devsandbox machine set box --host-terminals on|off   # let it `exec` in this host's `isolation = "none"` instances
devsandbox machine upgrade box [--yes]         # copy this build over its devsandbox (ssh), its daemon and link follow
devsandbox machine unlink box                  # drop this host's link only (it stays in the fleet)
devsandbox machine rm box                      # take it out of the fleet (this host's own name: leave)
devsandbox machine control-plane box           # move the fleet's control-plane role to box
devsandbox machine pending                     # on the authority: proposed membership changes
devsandbox machine approve 3 | deny 3          # sign and run one / drop it
devsandbox machine trust [worker|full]         # this host's fleet trust (show / set)
devsandbox machine roots [add|rm <path>…]      # this host's picked roots (what it lists besides its instances')
devsandbox machine allow [--gpus on|off …]     # what placed work may ask of this host (show / set)
devsandbox machine key [rotate]                # this host's member key (ed25519:<hex>) and fingerprint / replace it
```

`add` takes `--control-plane` (the machine becomes the new fleet's control
plane), `--auto-install` (copy this devsandbox there without asking),
`--yes` (take its key fingerprint without confirming; off a TTY it fails
without it), and `--allow`, `--allow-bind <path>`, `--allow-local-env
<name>` (the machine's allowances). `machine allow`'s flags: `--privileged`,
`--runtime-socket`, `--host-network`, `--global-services`, `--dispatcher`,
`--inbox`, `--initialize-command`, `--publish`, `--gpus` (each `on|off`),
`--bind-add|--bind-rm <path>`, `--local-env-add|--local-env-rm <name>`.
Changes typed on a member other than the fleet's authority (`rm`,
`control-plane`, `key rotate`) are proposed there and wait for `machine
approve`.

- `add` picks no config roots: a machine's are the ones its own daemon
  lists (`machine roots add` run there names more). The name
  defaults to the machine's member name; a name already taken is refused.
  Adding a machine means trusting it. `--agent` / `machine set <name>
  --agent on|off` (off by default, shown in `machine ls`) decide whether
  the local daemon relays your ssh-agent there: for `run`/`start`/… (e.g.
  git clones over ssh on the machine), for `exec`, `logs` and the other
  commands re-run on the machine over ssh, and for dashboard terminals;
  off takes effect at once. ssh to a machine never uses `ssh -A`. The
  daemon's ssh runs with `BatchMode=yes`: use a key in
  your agent (or a `ControlMaster` in `~/.ssh/config`).
- **Names resolve across machines.** `devsandbox run api` runs `api` where
  it's defined; `exec test`, `logs test`, `stop test` find the instance
  wherever it is. Ambiguous: a pick on a TTY, otherwise an error listing
  `@/test` and `box/test`; rerun with the qualified name. A remote `run`
  prints the instance qualified (`box/api`). Container names in `logs` /
  `inspect` stay local unless qualified.
- **`--machine <m>`** is only for commands without a name (an omitted
  name a TTY picks lists `m`'s instances): `ps`
  (once), `ls`, `gc`, `service ls` (once per root of `m`,
  each after a `==> m:<root>` line on stderr; `--json` with several roots is
  refused), `stop --all`, `start --all`, `rebuild --all`, `service rebuild
  <svc>`, `port --service <global-svc> <port>` (from `m`'s first root).
  Without it these are local only.
- `port box/api 3000` forwards a machine's instance port to this host (one
  ssh per port, until Ctrl-C), same specs and output as a local `port`.
  The dashboard's `p` on a machine's row does the same through the daemon
  (listed on its Ports tab).
- Not on machines yet: `vscode`, the Inbox. A machine needs the
  daemon: with none answering, a qualified name or `--machine` is an error.
  With no machine registered, nothing of this costs anything.

## State

- Instances: `~/.local/share/devsandbox/state.toml` (`$XDG_DATA_HOME` honored).
- Machines: `machines.toml` next to it (`[machine.<name>]`: `target`,
  optional `command`, the remote devsandbox path, set by hand). A machine's
  config roots are what its own daemon lists, not stored here.
- Persistent per-config-root data (caches, shell history, `${sharedVolumes}`):
  `<config dir>/shared-volumes/`. Caches are per instance
  (`shared-volumes/caches/<instance id>/`, deleted by `rm`) unless listed
  with `scope = "global"`, which shares them across the config root.
- Networks/containers are namespaced by a short hash of the config-root path, so
  two projects never collide.

## Browsers in a sandbox

When `DEVSANDBOX_BROWSER_SANDBOX=1` is set in an instance (`devsandbox exec
<instance> env`), Chromium's sandbox works there. Playwright turns it off by
default, so launch with `chromiumSandbox: true`, plus `executablePath:
process.env.DEVSANDBOX_CHROME` when that's set (instances whose execs run as
root: `/run/devsandbox/bin/chrome` starts the browser at a non-root uid):

```js
chromium.launch({ chromiumSandbox: !!process.env.DEVSANDBOX_BROWSER_SANDBOX, executablePath: process.env.DEVSANDBOX_CHROME })
```

Never add `--no-sandbox` by hand. Without `DEVSANDBOX_BROWSER_SANDBOX`,
keep the tool's defaults; `devsandbox inspect <instance>` prints a
`browser sandbox:` line saying why it's off and whether devsandbox set its
sandbox-off knobs.

## Debugging a sandbox

Container name for an instance is `devsandbox-<instance>`; service containers are
`devsandbox-svc-<project>-…`. `devsandbox ps -a` shows the instances,
`devsandbox service ls` the services' containers. Typical loop:

```bash
devsandbox ps -a                  # what exists, what's stopped, CPU/memory
devsandbox logs --build web       # what the last run/rebuild/start printed
devsandbox logs web               # lifecycle / container output (-n 200 for more)
devsandbox logs devsandbox-svc-<proj>-database   # a service's output
devsandbox inspect web            # mounts, networks, env, exit code
devsandbox exec web sh -c 'env; ls -la'          # poke around inside
```

All of these go through the runtime backend, so they work unchanged on docker,
podman, and Apple `container` — no need to call `docker` directly. Remember a
failed lifecycle command keeps the container around precisely so `logs` + `exec`
can diagnose it.
