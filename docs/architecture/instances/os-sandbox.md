# The OS's own sandbox

What stands around the processes of an `isolation = "none"` instance
([on the host](lifecycle.md#on-the-host)): bubblewrap on Linux, Seatbelt
(`sandbox-exec`) on macOS. Read this before starting a process for such an
instance, or changing what one may touch.
[Why it is there, and what was rejected](decisions.md#no-container).

Code, in `src/commands/run/os_sandbox/`: `mod.rs` (the one way in,
`os_sandbox::command`, and the rest of the I/O), `policy.rs` (the rules,
pure), `places.rs` (what they name on this host), `caches.rs` (where tools
keep what they download), `seatbelt.rs` and `bwrap.rs` (the rules written
out, pure).

It is weaker than a container: the host's kernel, most of its files and its
network stay in view. What it takes away is what a process has no reason to
touch: your logins, your other files, and your running programs.

## When

Every process devsandbox starts for the instance goes through
`run::host::command`: `exec`, so the dashboard's terminals, and all the
lifecycle commands, `initializeCommand` included, since code inside can edit
what a hook runs. Children inherit it.

`run` decides once, before it makes anything (`os_sandbox::settle`), and
records it on the instance (`state::OsSandbox`): only `off`, from
`os-sandbox = false`, and the resolved `os-sandbox-write` paths are written.
A record without the field means sandboxed. `exec` goes by the record and
never reads the config for this.

`run`, each `exec` and each hook first check that the sandbox works here
(`Host::ready`). When it doesn't, nothing starts and the error says
what to do. What devsandbox can install, it
[offers](missing-deps.md#the-offer). There is no way on without it.

## The policy

Everything is readable and nothing writable until a rule says otherwise; the
deepest rule holding a path decides, and of two on one path the stricter
(`policy::Policy::new`). Paths are resolved first, as both systems go by
where a path really is. One that isn't UTF-8 or has a line break is refused.

| access | what |
|---|---|
| writable | the instance's folder; the shared git dir; its own `tmp`, `claude`, `codex`, `gh`, `npm` and `cache` ([below](#its-own-dir)); the `os-sandbox-write` paths; the `worktree-link` store when it has one |
| writable, less other programs' sockets | macOS only: `/private/tmp`, `DARWIN_USER_TEMP_DIR`, `DARWIN_USER_CACHE_DIR`, which Xcode and clang need |
| read-only inside those | what your own programs act on outside, below; devsandbox's cache dir |
| hidden, neither read nor written | devsandbox's data, config, state and runtime dirs; the logins, browser profiles and shell histories of `places::hidden`, where they usually are and where `XDG_*`, `GH_CONFIG_DIR`, `DOCKER_CONFIG`, `CARGO_HOME`, `GNUPGHOME`, `KUBECONFIG` and the like moved them |
| sockets shut | those `SSH_AUTH_SOCK`, `DOCKER_HOST`, `CONTAINER_HOST`, `TMUX` and VS Code's variables name; the engines' usual ones; every other one in your home, unless it is in a writable path |

A path between a kept one and what is writable is **pinned**
(`Policy::pins`): moving `.git` aside and putting another in its place would
otherwise get past a rule on `.git/config`.

**Kept read-only, because your own git and devsandbox act on them:**

- `config`, `config.worktree`, `hooks`, `commondir` and `gitdir`, in the
  shared git dir, the instance's own `worktrees/*` and every `modules/*`
  (`git_guard::hooks::submodule_dirs`);
- the `.git` file of each worktree, and the whole admin dir of the worktrees
  that aren't this instance's;
- `devsandboxes.toml` and its other names in the config dir of every
  recorded instance.

Commits, branches, fetches and new objects work. What writes git's config
doesn't: `git push -u` pushes and then fails to record the upstream.

The home's tool caches are read-only: a package cached from inside would be
run by your next build outside. Tools have [caches of the instance's
own](#tools-caches) instead, and a sandbox names the home's it accepts to
share with `os-sandbox-write`. A path that is or holds the home, or holds or is inside
a hidden one, is refused (`policy::refused`).

**What inside could have changed** since the last start is checked: the
folder and each `os-sandbox-write` path must still be where they were
recorded, not a link to somewhere else (`os_sandbox::unmoved`), and so must
its own `codex` and `gh` dirs.

### The env

The caller's, less what leads outside (`os_sandbox::DROPPED`:
`SSH_AUTH_SOCK`, `SSH_AGENT_PID`, `DOCKER_HOST`, `CONTAINER_HOST`,
`DBUS_SESSION_BUS_ADDRESS`, `TMUX`, `DISPLAY`, `WAYLAND_DISPLAY`,
`XAUTHORITY` and VS Code's), then these, then the instance's recorded env,
which wins:

| variable | value |
|---|---|
| `TMPDIR`, `TMUX_TMPDIR` | the instance's temp dir |
| `CLAUDE_CONFIG_DIR` | the instance's `claude` |
| `CODEX_HOME`, `GH_CONFIG_DIR` | the instance's `codex` and `gh`, with a login or without: the user's are hidden or read-only |
| `npm_config_userconfig` | an empty file: npm fails on a `~/.npmrc` it can't read |
| `XDG_RUNTIME_DIR` | Linux: a private one |
| the tools' cache variables | dirs in the instance's `cache` ([below](#tools-caches)) |

A socket the sandbox's own env names in `SSH_AUTH_SOCK` or `DOCKER_HOST` is
left open. `DEVSANDBOX_INSIDE` holds the instance's name, and any
`devsandbox` started with it refuses (`os_sandbox::refuse_inside`): its data
isn't there.

### Tools' caches

Installing dependencies works with no configuration: `caches::CACHES` points
each tool at a dir of the instance's `cache`. The policy's own paths, such as
devsandbox's cache dir, are found from the caller's env, before this.

| variable | in `cache` | what else it moves |
|---|---|---|
| `CARGO_HOME` | `cargo` | `config.toml`, `credentials.toml` and `bin`, [below](#cargo_home) |
| `npm_config_cache` | `npm` | npm's logs and what `npx` fetched |
| `npm_config_store_dir`, `pnpm_config_store_dir` | `pnpm-store` | nothing. pnpm up to 10 reads the first, later ones the second |
| `YARN_GLOBAL_FOLDER` | `yarn-berry` | Yarn 2+'s shared cache; in Yarn 1, the packages of `yarn global add` |
| `BUN_INSTALL_CACHE_DIR` | `bun` | nothing: global installs stay in `BUN_INSTALL` |
| `DENO_DIR` | `deno` | compiled modules and `localStorage` |
| `GOPATH` | `go` | `bin`, where `go install` puts programs; the checksum database's state (`pkg/sumdb`), which `go mod tidy` writes and no other variable moves; `src`, for code built without modules |
| `GOMODCACHE` | `go/pkg/mod` | the Go toolchains a `go.mod` asks for. Set though it follows `GOPATH`, as the user may have set it |
| `GOCACHE` | `go-build` | nothing |
| `PIP_CACHE_DIR` | `pip` | nothing |
| `UV_CACHE_DIR` | `uv` | nothing: Pythons and tools uv installs stay in the home |
| `XDG_CACHE_HOME` | `cache` itself | every other tool that goes by it, corepack and Yarn 1 on Linux among them |

- **The sandbox's own env wins**, name by name; npm's and pnpm's names count
  in any case, as they read them.
- **A cache opened with `os-sandbox-write` stays in use.** When the dir a
  tool would use outside (the caller's variable, else its usual place on this
  OS) overlaps an opened path, the variable is set to that dir. Set, not left
  alone: a tool with no variable of its own set would follow
  `XDG_CACHE_HOME`. A path inside two of them, such as `~/.cache/uv`, counts
  for the narrower only. Opening a part is enough, as `~/.cargo` itself
  can't be opened: it holds a login.
- **`YARN_CACHE_FOLDER` is not set**: in Yarn 2+ it would replace the
  `.yarn/cache` a repo commits. Yarn 1 finds a dir it can write by itself.
- **npm warns** about `npm_config_store_dir` ("Unknown env config") at each
  command. It is set all the same: without it pnpm 10 picks the home's store
  when the project is the instance's folder, and fails.
- **What was only read is out of sight** with `XDG_CACHE_HOME` moved, as with
  the others: browsers Playwright downloaded, models of Hugging Face, package
  managers of corepack. They are downloaded again, or the sandbox's
  `containerEnv` points the variable back.

#### CARGO_HOME

- `PATH` keeps `~/.cargo/bin`. `cargo install` puts programs in the
  instance's `cargo/bin`, where cargo finds its subcommands.
- `~/.cargo/config.toml` is still read when the folder is under the home, as
  cargo looks for `.cargo` in each dir above the one it runs in. When the
  folder is elsewhere, or the user's `CARGO_HOME` isn't `~/.cargo`, it isn't.
  It isn't carried over: relative paths in it would lead elsewhere, it can
  hold a registry token, and run from a dir under the home, cargo would load
  it twice and join its arrays twice.
- rustup's dir (`RUSTUP_HOME`) is not moved, and stays read-only: the
  toolchains installed work, and one that isn't can't be added.

## Its own dir

`on-host/<instance id>/` in the data dir, by id so that `rename` moves
nothing. `rm`, or a rolled back `run`, deletes it, the read-only dirs of
Go's module cache included (`os_sandbox::forget`).

| dir | |
|---|---|
| `tmp` | temp files, shared by the instance's `exec`s, so a tmux started in one is reached from the next |
| `claude` | Claude Code's config dir. `~/.claude` can't be writable, as its settings run commands outside, and its login is hidden. Seeded to skip the onboarding when devsandbox's login is wired |
| `codex` | Codex's config dir, with [devsandbox's login](../credentials/host.md#codex) when it is wired. With `os-sandbox = false` it is there only then |
| `gh` | `gh`'s config dir, empty at first |
| `npm` | the empty user config |
| `cache` | [what tools download](#tools-caches) |
| `ca` | [the CA files](../credentials/host.md#the-ca-files), read-only inside |
| `sessions`, `runs` | records and sockets of [what still runs](lifecycle.md#what-still-runs). Hidden inside, as the rest of the data dir, so code there can't list, forge or connect to them |

## Ways out

What each rule closes. A plain rule on files leaves most of these open.

| way out | macOS | Linux |
|---|---|---|
| a credential file, `~/.ssh` | denied | an empty mount over it |
| writes elsewhere | `(deny file-write*)` | `--ro-bind / /` |
| the daemon, a container engine, ssh-agent, a tmux server | `network-outbound` denied on the socket's path | the socket is masked, or gone with the private `/run` and `/tmp` |
| git's config and hooks, devsandbox's config | denied, and the dirs above can't be unlinked | read-only mounts, and the dirs above are mounts, which can't be moved |
| `commondir`, a file that points git at another config | creating it is denied, in any case of its letters | moved away after the process, with a warning (`places::set_aside_commondir`): what isn't there can't be mounted over |
| starting a process outside | `launchctl`, `at`, `cron` and `sudo` fail in any profile; `lsopen`, `appleevent-send` and `job-creation` are denied | `systemd-run` and D-Bus are gone with `/run`; `sudo` has no privileges to gain |
| keychain, clipboard | the lookups of `SecurityServer`, `securityd.xpc` and the pasteboard are denied | D-Bus and the display's variables are gone |
| other apps' settings (`defaults write`) | `user-preference-write` denied | none |
| signals to your processes | every signal but to the same sandbox denied | a pid namespace |
| another process's env and arguments | `process-info*` but of the same sandbox, and `kern.procargs`, denied | the same namespace, with its own `/proc` |
| typing into your terminal, to be run once the command ends | the `TIOCSTI` ioctl denied | a seccomp filter on `TIOCSTI` and `TIOCLINUX` |

What stays open is in [status.md](../../status.md#known-limitations). Two
things no rule here can close: code in the worktree that you later build or
run outside, and the network.

## macOS

`/usr/bin/sandbox-exec -p <profile>`: everything allowed, then the denials,
then the policy's rules from the outside in, as the last match wins
(`seatbelt::profile`).

- **Each start has a name**, `devsandbox.run.<id>`, that its profile alone
  allows it to look up, so that
  [what it left running](lifecycle.md#what-still-runs) is found from outside.
  Nothing answers to that name.
- `(target others)` means another process group, so a `deny signal` with it
  lets a process signal its terminal's other programs. `(deny signal)` and
  `(allow signal (target same-sandbox))` is the form that holds. "Same" is
  one start: an `exec` can't signal what another one started.
- `/private/tmp` can't be shut as a whole, as Xcode's test runner has its
  socket there. The entries other programs keep their sockets in are
  (`seatbelt::OTHERS_IN_TEMP`): launchd's, ssh's, tmux's, podman's, VS
  Code's.
- **The simulator is left reachable.** `simctl spawn` has a service outside
  start the program, and denying the service means no app is built for or run
  in a simulator. `run` says so on a Mac that has Xcode's `CoreSimulator`.
- A process in one Seatbelt sandbox can't start another, so an `exec` typed
  in an agent's own sandbox is refused (`sandbox_check`), and what starts one
  itself fails: `swift build` needs `--disable-sandbox`.
- Setuid programs don't run in any profile, `ps` and `sudo` among them.

## Linux

`bwrap`, looked for in the system's own dirs (`os_sandbox::BWRAP_DIRS`) and
never through `PATH`, which a config can set.

- **The command line shows nothing.** bwrap starts with an empty env and
  reads its arguments, the process's env among them, from a file in memory
  (`--args`). Anyone on the host can read a command line; and an
  `LD_PRELOAD` from the config would otherwise load into bwrap itself, before
  there is a sandbox.
- **Mounts go from the outside in**, so a folder under `/tmp`, `/run` or the
  data dir is put back after the mount that covers it.
- `/tmp` and `/var/tmp` are the instance's temp dir. `/run` is empty but for
  what name resolution, NixOS and GPU drivers need (`bwrap::FROM_RUN`).
  `/dev` is bwrap's own, plus `/dev/kvm`, `/dev/dri`, `/dev/kfd` and
  `/dev/nvidia*`.
- Namespaces for processes, IPC, the host name and cgroups. Not the network.
- **No `--die-with-parent`**, so a tmux started inside outlives its `exec`.
  **No `--new-session`**, which would break Ctrl-Z: the seccomp filter
  refuses what it is meant to stop. The filter knows the calling conventions
  of x86_64 and aarch64 kernels, 32-bit and x32 included, and another CPU is
  refused.
- `config.worktree` and `hooks` are created empty where they are missing, as
  only what exists can be mounted read-only. A guarded path that is a symlink
  is refused.
- **Ctrl-C** has to reach the program and not bwrap, which would leave it
  behind. bwrap is started ignoring it, and what it starts first is
  `devsandbox` itself (`os_sandbox::enter_if_asked`), which takes the signals
  back and becomes the program.
- **A session's terminal belongs to the program**, not to bwrap
  (`os_sandbox::hand_terminal`): bwrap leads a session without a terminal, and
  `devsandbox` inside starts another, takes the terminal and becomes the
  program, as in a container. With bwrap leading, the terminal's process group
  is one that can't be seen from inside, and `dash` ends with an error when it
  gives the terminal back. A process group alone wouldn't do: Ctrl-Z would
  stop a program that nothing resumes.
- **The caller's stdin, stdout and stderr go to the program alone**
  (`os_sandbox::Handed`). A process of bwrap's lives as long as anything in
  the namespace, and would keep a pipe open that its reader waits on. So
  bwrap gets them under other numbers, which it closes itself, and
  `devsandbox` inside puts them back. What bwrap itself says is kept in
  memory and shown once the program has ended.
- `bwrap` says on a pipe (`--info-fd`) which process is the namespace's first
  (`os_sandbox::first_in_namespace`):
  [what still runs](lifecycle.md#what-still-runs) is found and ended by it.
- Ubuntu 24.04 and later refuse unprivileged user namespaces but to programs
  with an AppArmor profile that allows them. 26.04 loads one for bwrap; on
  24.04 [`devsandbox install deps`](missing-deps.md#bubblewrap) does.
