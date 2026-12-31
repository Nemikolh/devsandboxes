---
name: config-toml-spec
description: Reference for devsandbox's `devsandboxes.toml` format — `[template.*]`, `[sandbox.*]`, `[services.*]`, `[profiles.*]`, `[updates]`, `extends` merge rules, `${…}` variables, and which devcontainer properties are implemented. Use when writing, editing, reviewing, or debugging a devsandbox config (e.g. porting a devcontainer.json to it).
---

# devsandbox `devsandboxes.toml` spec

`devsandboxes.toml` is one file, outside any project, describing every sandbox of a workspace (separate config dirs split workspaces, e.g. work vs personal, not projects). It replaces per-repo `devcontainer.json`: same property names, TOML syntax, plus devsandbox extras.

## Files

The *config dir* is `-C <dir>` (default `.`). It holds one of `devsandboxes.toml`, `devsandboxes.yaml` or `devsandboxes.yml`; more than one is an error. YAML has the same schema and rules (`sandbox: {web: {image: …}}` for `[sandbox.web]`) and hashes like its TOML equivalent; `null` isn't a valid value. A legacy `config.toml` is read when none exist and renamed to `devsandboxes.toml` (left alone without a `sandbox`, `template` or `services` table).

Top-level tables, all optional:

```toml
[template.<name>]   # reusable, never run directly
[sandbox.<name>]    # runnable: `devsandbox run <name>`
[services.<name>]   # sidecar containers a sandbox lists in `services`
[profiles.<name>]   # profiles a sandbox lists in `profiles`
[updates]           # how often each feature update runs
```

Any other top-level table is an error.

Beside the file devsandbox keeps `shared-volumes/` (`${sharedVolumes}`, persistent host state), `.worktrees/` (instances' git worktrees) and `shared-files/` (`worktree-link` stores). Relative paths (`folder`, `folders`, `shell-rc`, `build.dockerfile`, `build.context`, local features) resolve against the config dir.

## Templates and `extends`

- `extends = "name"` or `extends = ["a", "b"]`, on sandboxes and templates (recursive). Only templates can be extended; cycles and unknown names error.
- Merge order: the listed templates left to right, then the table's own body.
- Tables merge recursively (`containerEnv`, `build.args`, `features`, `customizations`…); scalars: the later value wins.
- **Arrays concatenate**, base first (`mounts`, `caches`, `services`, `shell-rc`, `customizations.vscode.extensions`…), so a template's mounts and extensions reach every sandbox. An inherited entry can't be removed, and diamond inheritance duplicates entries.
- `caches`: the last entry for a name wins, so a sandbox can change an inherited cache's `scope`.
- `mounts`: the last entry for a target wins, so mounting the same target again overrides an inherited mount. A target nested inside an inherited one is not an override: both apply, parents first.
- The merged result must be a valid sandbox. Templates are only validated through the sandboxes extending them.

## Sandbox properties

Devcontainer keys are camelCase; devsandbox extras are kebab-case. **Unknown keys are a hard error**, so typos surface immediately.

### Project and worktrees

- **`folder`** (string): host project dir, relative to the config dir; must exist. Required by `run`. A second instance of the same folder gets its own git worktree. Refused when it contains a config dir (`folder = "."`, a config inside the repo): keep the config beside the repo.
- **`worktree-branch`** (string): the branch of a worktree instance, `${…}` allowed. Default `sandbox/${instance}`; `run --branch` overrides. An existing local branch is checked out as is, one only on `origin` becomes a local branch tracking it, else it's created. A branch checked out in another worktree errors.
- **`worktree-base`** (string): commit-ish a new branch starts from (e.g. `origin/develop`). Default: the remote's default branch; `run --base` overrides.
- **`worktree-include`** ([string]): gitignore-syntax patterns of ignored, untracked files copied from the base repo into each worktree on `run` and `rebuild`, never overwriting. Applied after the repo's own `.worktreeinclude`, so `!pat` negates it.
- **`worktree-link`** ([string]): gitignored paths from the repo root (`.env`, `packages/*/.env`; `*`/`?` within one segment, no `**`) shared live by every instance: the file moves to `shared-files/<folder-basename>-<hash>/` and each tree gets a symlink to it. Tracked paths and conflicting files are skipped with a warning; `..`, absolute and `.git` paths error. The store is kept on `rm`.
- **`folders`** ({container path = host dir | `{ path, worktree, git-guard, checkout }`}): extra workspace roots. Keys are absolute and differ from `workspaceFolder`; paths must exist, `${…}` allowed. `worktree`: `"auto"` (default: a worktree when the dir is a git repo root that some sandbox's `folder` or another instance already uses, or for a dispatcher child; else a direct bind), `"always"` (a worktree; errors if not a repo root) or `"never"` (the live host dir). These worktrees are detached at the base checkout's `HEAD`. `git-guard` (bool): this entry's checkout's `git-guard`, over the sandbox's. `checkout`: this entry's `checkout`, over the sandbox's. Unknown keys and values error.
- **`checkout`** (`"bind"` | `"clone"`): `"bind"` (default) binds the `folder`'s checkout itself, `.git` included. `"clone"` binds a clone devsandbox keeps at `.worktrees/<basename>-<hash>.clone/<basename>` in the config dir, seeded at the folder's first `run` from the checkout (the checked-out branch with its uncommitted and untracked work, every other branch and tag, the remotes recorded then, `origin` at its trusted URL; ignored files stay), so the sandbox never holds your checkout's `.git`. Later runs reuse the clone as it is; it stays until you delete it (`rm` of its last instance says where), and once deleted the next `run` or `rebuild` seeds it again. Each `run` and `rebuild` fetches your checkout's branches into the clone as `checkout/<branch>` (`refs/remotes/checkout/*`; no tags, the clone's own branches untouched), so `run --base checkout/main` or `worktree-base = "checkout/main"` starts from your newer commits. A repeat instance or a dispatcher's child gets a worktree of the clone, as on a bind it gets one of the checkout. Work comes back by a push upstream or `devsandbox fetch <instance>`. Switching `checkout` takes a `devsandbox rebuild`: to `"clone"` it seeds or reuses the clone; back to `"bind"` it binds the checkout again and leaves the clone, saying where. `rebuild` refuses the switch for a worktree instance (`rm` and `run` it again) and when another instance binds the new base directly. `${localWorkspaceFolder}` stays the checkout, but a bind covering a checkout the sandbox clones, or reaching into its `.git`, is refused. Unix only. Inherited through `extends`.
- **`git-guard`** (bool): `false` turns the git guard off for the checkouts the sandbox binds (its `folder` and `folders` entries without their own `git-guard`): what a sandbox plants in their `.git` for your own git (a key, a hook, a pointer) is no longer set aside. A checkout is off only while every running instance binding it says off; `run` warns. Default on; inherited through `extends`.

### Environment

- **`services`** ([string]): names from `[services.*]` to start and attach.
- **`caches`** ([string | `{ name, scope }`]): persistent package caches, any of `pnpm`, `cargo`, `npm`, `yarn`, `go`, `pip` (other names and unknown table keys error). Each mounts a host dir at `/var/cache/devsandbox/<name>` and points the tool at it. `scope`: `"instance"` (the default, and a bare name) keeps the cache in `shared-volumes/caches/<instance id>/`: it survives `rebuild`, `rm` deletes it, `gc` reaps an orphaned one. `"global"` shares one `shared-volumes/` dir with every sandbox of the config root that lists it globally, any of which can plant code the others run, so `run` warns on each one. `cargo` sets `CARGO_HOME`, so `cargo install` lands in the cache's `bin/`, not on `PATH`. Whatever the scope, `npm`, `pnpm`, `yarn` and `cargo` downloads from their public registries go through the daemon's shared package store, which only the daemon writes. See [Services & caches](https://devsandboxes.com/docs/services-and-caches#caches).
- **`persist-shell-history`** (bool): per-instance shell history in `shared-volumes/history/<id>/`, mounted at `/commandhistory` with `HISTFILE` set. Kept on `rm`.
- **`shell-rc`** ([string]): host shell snippets sourced by `~/.zshrc` and `~/.bashrc`; must be existing files. Each one's parent dir is mounted read-only, so a snippet can't sit directly in the config dir: use a subdir.
- **`identity`** (`"host"` | `"image"`): `"host"` (default) gives the account `remoteUser` names (else `containerUser`, else the image's `USER`) the host's uid/gid, keeping its name, home and shell; with no account to adopt the sandbox runs as root, with a warning. `"image"`: users as written, no remapping. Unset with `updateRemoteUserUID = false` means `"image"`. `run`, `start` and `rebuild` offer to fix entries assuming root (`/root` paths). See [Who you are inside](https://devsandboxes.com/docs/going-further#who-you-are-inside).
- **`userns`** (bool): default `true`, which lets unprivileged processes create user namespaces, as a browser's own sandbox (Chromium, Electron) needs: a seccomp profile on docker, podman's default, nothing on Apple `container`. `run` checks the browser sandbox works and sets `DEVSANDBOX_BROWSER_SANDBOX=1`, else the tools' sandbox-off knobs. `false`: docker's default profile, less kernel attack surface. See [Browsers](https://devsandboxes.com/docs/going-further#browsers).
- **`isolation`** (`"gvisor"` | `"none"`): `"gvisor"` runs the container under [gVisor](https://gvisor.dev), a kernel of its own in userspace instead of the host's. On docker or rootless podman, on Linux, once `devsandbox install deps` has set it up, or `devsandbox install gvisor` (`--runtime docker|podman` for one that isn't the default). On podman, memory and CPU limits aren't enforced under it. A host that can't refuses `run` and says why; it never runs with less. Unset: the runtime's ordinary container. Image builds, feature installs and the sandbox's services stay on the engine's ordinary runtime, outside gVisor. Can't go with `privileged`, the sandbox's or a feature's. Changing it is drift, and `start` refuses a container created without it. See [Isolation](https://devsandboxes.com/docs/security/isolation).
  - `"none"`: no container. Its instances run straight on the host, as your user, inside the OS's own sandbox (`os-sandbox`, below), which is weaker than a container: for work a container can't do (Xcode, a GPU through Metal, KVM), not for code you don't trust. No container runtime is needed unless it lists `services`, and a host without one never falls back to it. It must be written on the `[sandbox.*]` itself: brought in by `extends` it is refused. Allowed with it: `folder`, `checkout`, `worktree-branch`, `worktree-base`, `worktree-include`, `worktree-link`, `profiles`, `placement`, `containerEnv`, `remoteEnv`, `access.github`, `access.anthropic`, `access.chatgpt`, `os-sandbox`, `os-sandbox-write`, `port-env`, `services`, `runtime` when it has `services`, and the lifecycle commands (`postAttachCommand` never runs). Services run in containers on `runtime`, else the default one, and `run` refuses when it isn't there. The instance can't use a service's name: it gets a port through `port-env`. `devsandbox start` brings its services back after a `stop` or a reboot. `devsandbox exec` gives git and `gh`, for the instance's own GitHub repos (`github`), Claude Code (`anthropic`) and Codex (`chatgpt`) this host's devsandbox logins when there are some; `access` picks and limits them. `gh` and Codex only when they are installed, and on macOS `gh` only when built with Go 1.27 or later. Codex then has a config dir of the instance's own (`CODEX_HOME`), without your `config.toml`; a `CODEX_HOME` in `containerEnv` or `remoteEnv` wins and leaves Codex without the login. Every other key is refused by name, inherited ones included. In the two env tables `${containerEnv:X}` is the host's env at `run` and `${containerWorkspaceFolder}` the instance's folder on the host. A dispatcher can't spawn it, `run --place` never places it, and no other machine, web page or API client can start it. One machine or paired browser can be let in for terminals, on that host's command line (`devsandbox machine set NAME --host-terminals on`, `devsandbox web set DEVICE --host-terminals on`), never with `os-sandbox = false`; no config key does. An existing instance doesn't change over: `rm` it and `run` again. Refused on Windows.
  - `"vm"` is refused as not supported yet.
- **`os-sandbox`** (bool, default `true`; only with `isolation = "none"`): everything devsandbox starts for the instance, `exec` and all the lifecycle commands (`initializeCommand` too), runs inside bubblewrap on Linux or Seatbelt on macOS. It can write its folder, its git dir, a temp dir and package caches of its own and `os-sandbox-write`, nothing else. Installs need no configuration: `CARGO_HOME`, `GOPATH`, `GOMODCACHE`, `GOCACHE`, `npm_config_cache`, pnpm's store, `YARN_GLOBAL_FOLDER`, `BUN_INSTALL_CACHE_DIR`, `DENO_DIR`, `PIP_CACHE_DIR`, `UV_CACHE_DIR` and `XDG_CACHE_HOME` point at dirs of the instance that `rm` deletes; `containerEnv` and `remoteEnv` win over them. `caches` is refused, as there is no need for it. `cargo install` and `go install` land there too, off `PATH`; rustup can't add a toolchain. Your logins (`~/.ssh`, `~/.aws`, the keychain, `~/.claude`'s, `gh`'s, Codex's and so on), devsandbox's data, ssh-agent, container engines' sockets and your other processes are out of reach, so git, `gh`, Claude Code and Codex there have devsandbox's logins or none, and the last three config dirs of the instance's own (`GH_CONFIG_DIR`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`). git's config and hooks and `devsandboxes.toml` are read-only: `git push -u` and `git config` fail to write. The rest of your files stay readable and the network open. On macOS the iOS simulator is outside it. Linux needs bubblewrap, and on Ubuntu 24.04 an AppArmor profile for it: `devsandbox install deps` sets both up. A host where it doesn't work refuses `run` and says why. `false`: no sandbox, with all your user can reach. It must be written on the `[sandbox.*]` itself: brought in by `extends` it is refused. Decided at `run`: `rm` and `run` again to change it.
- **`os-sandbox-write`** ([string]; only with `isolation = "none"`): more paths the OS's sandbox lets the instance write, created when missing. `~` is your home, a relative path starts at the config dir. Your home itself, a dir holding it, and a path that holds or is inside something hidden (`~/.config`, `~/.cargo`) are refused. What is written there can be run by your own programs later: a tool's cache is a way out. Only needed for a cache that isn't one of the instance's own (Gradle's `~/.gradle`, Maven's `~/.m2/repository`), or to share your own: a tool whose usual cache is opened, or a part of it (`~/.npm`, `~/.cargo/registry`), uses that one. For Xcode: `["~/Library/Developer/Xcode/DerivedData"]`; for SwiftPM: `["~/Library/Caches/org.swift.swiftpm", "~/Library/org.swift.swiftpm"]`, with `swift build --disable-sandbox`, as its own sandbox can't start inside this one.
- **`port-env`** ({ ENV_VAR = port | "service:port" }; only with `isolation = "none"`): a port of its own for each instance, so that parallel ones don't fight over it. `port-env = { PORT = 3000, API_PORT = 4000 }`: `run` picks the port named, or the next free one up, and sets the variable in `exec` and every lifecycle command, `initializeCommand` too, over the caller's own. The instance keeps it until `rm`; a changed `port-env` is for new instances only. `${containerEnv:PORT}` in `containerEnv` and `remoteEnv` is the port given (`URL = "http://localhost:${containerEnv:PORT}"`). The project's server has to read the variable. `DB_PORT = "db:5432"` is a port of a service in `services`: connect to `127.0.0.1:$DB_PORT` (`DATABASE_URL = "postgres://postgres@127.0.0.1:${containerEnv:DB_PORT}/app"`). For an `isolated` service each instance gets its own, published on 127.0.0.1 only, and a bare `ports` entry for it isn't needed. A `global` one is shared, so its own `ports` must fix the host port (`ports = ["127.0.0.1:5432:5432"]`), and that is the value. Merged by name through `extends`. Errors: a name also in `containerEnv` or `remoteEnv`, one the system or devsandbox sets (`PATH`, `HOME`, `TMPDIR`, `HTTPS_PROXY`…), a port outside 1 to 65535, a service not in `services`, a `global` one with no fixed port. In a container, use `forwardPorts`.
- **`runtime`** (`"docker"` | `"podman"` | `"apple"`): the container runtime its instances are created on (with `isolation = "none"`, its `services`, and only when it has some). It picks the engine and says nothing about safety: that's `isolation`. Unset: `DEVSANDBOX_RUNTIME`, else the host's default; the variable never overrides the key. A host without it, or where it doesn't answer, refuses `run`; there is no fallback, and `run --place` picks a machine that has it. `"apple"` can't go with `isolation = "gvisor"`. Changing it is drift: `start` leaves the instance where it is, and `rebuild` moves it. Its isolated services' data is deleted, after a question in a terminal (refused elsewhere); global services and shared named volumes stay on the old runtime, and the new one uses its own. A service's fixed host port held by a container that stays refuses the move. An instance with named volumes of its own isn't moved: `rm` it, which deletes them, and `run` again. Removing the key moves nothing: name the old runtime to move back.
- **`placement`** (`"home"`): experimental (fleet). `run --place` never moves this sandbox to another machine; it runs on the host whose config names it. The only value.

### Automations

- **`autostart`** (`true` | `false` | `"runtime"`): `true` starts this sandbox's stopped instances once per host boot, or runs one if it has none (dispatcher children aside), at the first of: the host daemon's start, a `run`, a `start` or the dashboard. `"runtime"` also creates the container with `--restart unless-stopped` on docker/podman, and an in-container hook re-runs `postStartCommand` on every container start; podman restarts at boot only with `podman-restart.service` enabled. Apple `container` has no restart policy and behaves as `true`.
- **`dispatcher`** (`{ spawn = [string], max-instances = int }`): its instances may create, start, stop and remove *child* instances through the in-container control API (`devsbd ensure|ls|branches|stop|rm|done|exec|run …`). `spawn` names the sandboxes of this config it may instantiate; `"*"` is every non-dispatcher one, privileges included; omitted: none. A dispatcher is never spawnable. `max-instances` caps its children, stopped ones included (default 10). Children are `<sandbox>-<key>`, each on its own worktree, and outlive the dispatcher. A child's `--env` may not set loader or shell variables (`PATH`, `HOME`, `LD_*`, `GIT_*`, …). Unknown keys error.
- **`inbox`** (bool): `true` lets instances own Inbox threads (`devsbd thread put|send|withdraw|rm|ls`, `devsbd events`); without it those are denied. Plain `devsbd notify` never needs it. Separate from `dispatcher`: a dispatcher wanting threads sets both.

### Credentials and keys

- **`profiles`** ([string]): the `[profiles.*]` this sandbox's instances may be in, preferred first. Unset: every declared profile, in name order. An undeclared name errors; repeats are dropped.
- **`access`** ({kind = table}): what the sandbox takes of this host's credential for a feature's claim kind (`[sandbox.web.access.sentry]`; kinds are lowercase letters, digits and `-`, starting with a letter, optionally after `mcp:`, the namespace of devsandbox's built-in MCP claims, quoted as a key: `[sandbox.web.access."mcp:linear"]`). All keys optional, unknown ones error. See [Features](https://devsandboxes.com/docs/features#credential-claims) and [GitHub & Git](https://devsandboxes.com/docs/security/github).
  - `scopes` ([string]): the claim's scopes calls may use; unset or empty: all of them, within the credential's grant.
  - `ask` ([string]): scopes whose calls are held for a permission request (answered in the dashboard, the desktop popup or `devsandbox access approve|deny`), within the claim's `hold`; on a repo-fenced claim only routes naming a repo can be asked.
  - `credential` (string): a credential from `credentials.toml` (`"sentry-work"`) to take instead of the one the instance's profile would resolve, for when several are granted. It names a credential, not a secret: the instance's profile picks the secret (its own, `sentry-work@<profile>`, when the credential holds one, else the shared one if the credential's `profiles` grant that profile, else none, and calls are refused), and a `"sentry-work@work"` here is an error.
  - `repos` ([string], `github`): repos (`owner/repo` or a URL) the repo fence allows beyond the remotes recorded at the folder's first `run`.
  - `orgs` ([string], claims with an org fence, e.g. `sentry`): the org slugs calls may name, within the credential's `orgs` in `credentials.toml`; unset or empty: all of the credential's.
  - `as` (`"user"` | `"app"`): the token kind, for claims declaring kinds (github); default `user`. `app` is refused as not supported yet.
  - `branches` ([string]): parsed, not enforced yet.
  - `enabled` (bool): with `isolation = "none"`, for `github`, `anthropic` and `chatgpt`: `false` wires no devsandbox login in `devsandbox exec`: with `os-sandbox = false` the tool keeps your own, else it has none. Elsewhere, for a native claim's kind only (a claim devsandbox wires itself in every sandbox, with no feature); the native kinds are `"mcp:linear"`, `"mcp:notion"`, `"mcp:sentry"`, `"mcp:cloudflare"`, `"mcp:intercom"`, `"mcp:intercom-eu"`, `"mcp:paypal"`, `"mcp:stripe"` and `"mcp:atlassian"` (quote the key: `access."mcp:linear".enabled = false`), and any other kind errors. `false`: devsandbox doesn't wire it. `true`: wired even where `run` would skip it because the sandbox sets its own proxy or CA variables (image `ENV`, `containerEnv`, `--env`, `remoteEnv`) or the runtime injects a proxy, with a warning; never off unix, without the helper, on a placed instance or with an unreadable `credentials.toml`. Unset: wired unless one of those holds, noted once per run (silently off unix or without the helper). Changing it is drift.

  The broker reads `credential`, `scopes`, `ask` and `repos` on every call, so edits apply without a rebuild; `enabled` applies at the next rebuild.
- **`ssh-keys`** ([`{ key, destinations, signing-only }`]): for a sandbox with a git-host claim (e.g. the `gh` feature), the host agent's keys the agent relay offers; unset: none. `key`: `"SHA256:…"` as `ssh-add -l` prints it, or the public key line. `destinations`: hosts as `known_hosts` names them (`"[git.corp]:2222"`); a login is signed only to a host whose key is in **this host's** `known_hosts`. An empty list errors. **A key without `destinations`, or listing a claimed git host, can push over ssh past the repo fence.** `signing-only = true`: git commit signatures only, no `destinations`. Unknown keys error.

### Implemented devcontainer properties

- **`image`**: base image. Exactly one of `image` and `build`.
- **`build`**: `{ dockerfile (required), context = ".", args = {}, target, cacheFrom = str|[str], options = [str] }`. `cacheFrom` is ignored with a warning where the runtime lacks it.
- **`features`**: `{ "<ref>" = { opts } | "version" | true | false }`; `false` disables an inherited one. `<ref>` is an OCI ref (`ghcr.io/devcontainers/features/node:1`) or a local folder starting with `./`, `../` or `/` holding `devcontainer-feature.json` and `install.sh`; no https or tarball refs. Ordered by `installsAfter`. Feature `mounts` (a sandbox mount on the same target wins), `privileged` and `entrypoint` apply; `capAdd` is ignored. A feature's credential claim gives the sandbox a stand-in token while the real one stays on the host; `run` refuses a claim version not yet approved (`devsandbox access approve`) and two features claiming one kind.
- **`workspaceFolder`**: container path of the working tree. Default `/workspaces/<folder basename>`; `${…}` allowed.
- **`mounts`**: `"source=…,target=…,type=bind[,readonly][,source-kind=file|dir]"` or `{ type, source, target, readonly, sourceKind }`; `type` defaults to `bind`, which needs `source`. A missing bind source is created: a file when the source's basename as written, each `${…}` counted as a dot-free name, has a dot after its leading dots (`creds.json`, `${devcontainerId}.json`), else a dir (`.zshrc` and `${instance}` become dirs, whatever the instance's name). `sourceKind = "file" | "dir"` (`source-kind=` in the shorthand) sets it instead, e.g. for a dotted dir; bind mounts only, and feature mounts accept it too. A `volume` named with `${instance}` or `${devcontainerId}` is per instance and deleted on `rm`; others are shared. Refused: a bind covering a config dir, a whole `shared-volumes/`, the member key or a dir above it (`~`, the data dir, `/`), or another instance's worktree or volume.
- **`containerEnv`**: the container's env. Values are `${…}`-substituted (beyond the spec); `${containerEnv:X}` there reads the image's env, so `PATH = "${containerEnv:PATH}:/opt/bin"` extends it. Wins over devsandbox's own exec env.
- **`remoteEnv`**: env of every `exec` and lifecycle command, `${…}`-substituted; wins over devsandbox's own exec env. With an intercept credential claim, setting `HTTPS_PROXY` or `NO_PROXY` warns: execs would bypass the broker. With a git-host claim, `GIT_CONFIG_*` entries here or in `containerEnv` go before the claim's git settings, never replacing them.
- **`containerUser`**, **`remoteUser`**: under `identity = "image"`, `docker run --user` and the user of execs, lifecycle commands and VS Code. Under `"host"`, the account adopted (`remoteUser` first). On rootless docker execs run as root, with `HOME` set to that account's home (`remoteEnv.HOME` overrides).
- **`updateRemoteUserUID`** (bool): `false` with `identity` unset means `identity = "image"`; `true` changes nothing.
- **`init`**: `true` runs the container with `--init`.
- **`privileged`** (bool): `--privileged`, OR-ed with enabled features' `privileged`, so `false` can't veto one. Skipped with a warning on Apple `container`; an error with `isolation = "gvisor"`, a feature's included.
- **`hostRequirements`**: only `gpu` is acted on: `true` (required), `false`, `"optional"`, or `{ cores, memory }` (required; both warned as not enforced). It means every NVIDIA GPU (`--gpus all` or CDI); none on Apple `container`. Required with no usable GPU fails `run`; optional warns and runs without. A fleet worker needs `[allow] gpus = true`. `cpus`, `memory` and `storage` take any value and are warned; other keys error. See [GPUs](https://devsandboxes.com/docs/going-further#gpus).
- **`initializeCommand`**: runs on the **host**, in the config dir, before anything is created (with `isolation = "none"`, inside the OS's sandbox, which can't write the config dir).
- **`onCreateCommand`**, **`updateContentCommand`**, **`postCreateCommand`**, **`postStartCommand`**, **`postAttachCommand`**: run in that order in the container after create, as the exec user, in `workspaceFolder`, with `remoteEnv`. A feature's command of the same hook runs first, features in install order. `start` re-runs only `postStartCommand`.
- **`customizations.vscode.extensions`** ([string]): installed via VS Code (as workspace recommendations on Apple `container`).
- **`forwardPorts`** ([int | string]): forwarded to `127.0.0.1` on the host by the host daemon while an instance runs. `3000` is the instance's port, `"db:5432"` a port of a service in `services`; `"8080:3000"` and `"15432:db:5432"` pick the host port to start from (a leading number is always the host port). A taken port moves to the next free one, remembered per instance. Duplicates are dropped; other forms error. See [Port forwarding](https://devsandboxes.com/docs/profiles#port-forwarding).

Lifecycle commands take `"shell string"` (run with `sh -c`), `["argv", "..."]`, or a table `{ name = "cmd" | [argv] }`, whose entries run **one after another**, in key order, not in parallel.

### Accepted but ignored (warned at `run`)

`name`, `appPort`, `portsAttributes`, `otherPortsAttributes`, `runArgs`, `workspaceMount`, `overrideFeatureInstallOrder`, `userEnvProbe`, `overrideCommand`, `shutdownAction`, `capAdd`, `securityOpt`, `hostRequirements` but `gpu`, `waitFor`, `secrets`, `customizations.vscode.settings`, any other `customizations.vscode.*` or `customizations.<tool>`.

Not accepted (hard error): the compose keys `dockerComposeFile`, `service`, `runServices`. Use `[services.*]` instead.

## `${…}` variables

Substituted in `mounts` (source and target), `workspaceFolder`, `worktree-branch`, `shell-rc`, `folders` (keys and values), and `containerEnv` and `remoteEnv` values. Unknown expressions stay verbatim. `${containerEnv:NAME}` resolves only at create, once the image exists: in `mounts`, `shell-rc`, feature mounts, `containerEnv` and `remoteEnv`; elsewhere, and in `ls`, it stays verbatim.

| var | value |
|---|---|
| `${configDir}` | absolute config dir |
| `${sharedVolumes}` | `${configDir}/shared-volumes` |
| `${localWorkspaceFolder}` | absolute host `folder` (the base repo, even for worktree instances) |
| `${localWorkspaceFolderBasename}` | its basename |
| `${instance}` | persistent instance id (the name at creation; stable across renames) |
| `${devcontainerId}` | same as `${instance}` |
| `${localEnv:VAR}` | host env var, empty if unset |
| `${localEnv:VAR:default}` | host env var if set (even to empty), else `default` (everything after the `:`) |
| `${containerEnv:NAME}` | the sandbox's `containerEnv`, else the image's `ENV`, else for `HOME` the home of the user the container runs as; empty if unset. `${containerEnv:NAME:default}` as for `localEnv`. `target=${containerEnv:HOME}/.claude` lands in that user's home |

## Services (`[services.<name>]`)

Unknown keys error. Services take no `extends`. See [Services & caches](https://devsandboxes.com/docs/services-and-caches#services).

| key | type | meaning |
|---|---|---|
| `scope` | `"isolated"` (default) \| `"global"` | isolated: one container per instance, on its own network; global: one container per config dir, or one per container runtime, each with its own data, when its instances are on several. |
| `image` / `build` | as for a sandbox | exactly one required. |
| `env` | {string = string} | env vars. |
| `ports` | [string] | `docker run -p` specs (`"5432"`, `"5432:5432"`, `"127.0.0.1:5432:5432"`). A bare container port gets the same host port when free, else one the runtime picks. A host port already published elsewhere errors. |
| `command` | string \| [string] | appended after the image. A string is **one** argument, not shell-split. |
| `hostRequirements` | table | as for a sandbox; `gpu` is checked before the image is built or pulled, other keys are ignored silently. |

Sandboxes reach a service by its name as hostname; with `isolation = "none"`, by a port from `port-env`. `devsandbox gc` reaps unreferenced service containers; `devsandbox service rebuild <name>` recreates one and rewires running sandboxes without restarting them.

## Profiles (`[profiles.<name>]`)

A profile is a named collection of sandboxes: those listing it in `profiles`, plus every sandbox that sets no `profiles`. The table takes no keys yet (any key errors). Names are `[a-z0-9][a-z0-9_.-]*`. `devsandbox run --profile <name>` picks an instance's profile (else the last one picked for that sandbox, else its first allowed); `devsandbox profile <instance> <name>` switches it. A dispatcher's children share its profile.

```toml
[profiles.work]
[profiles.personal]

[template.work]
profiles = ["work"]

[sandbox.api]
extends = "work"
```

## Updates (`[updates]`)

A feature can declare updates: a command refreshing a shared dir its sandboxes mount read-only, every `7d` unless it sets another interval. `[updates]` overrides that by update name for the whole config dir: `"<n>h"`, `"<n>d"`, `"<n>w"` (`n` ≥ 1) or `"never"`. Names are `[a-z0-9][a-z0-9-]*`, at most 32 characters; a bad name or value errors. The host daemon runs due updates; `devsandbox update <name>` runs one now.

```toml
[updates]
gh = "1d"
node = "never"
```

## Drift

Containers carry a hash of their merged sandbox (or service) table and of their dockerfile's contents, plus, for a sandbox, its local features' files. Any change, including through a template, marks existing instances as drifted until `devsandbox rebuild <instance>`. Exceptions, applied without a rebuild: `autostart`, `dispatcher`, `inbox`, `placement`, `forwardPorts`, `profiles`, `access` (but `access.<kind>.enabled`), `ssh-keys`, `git-guard` (on the sandbox or a `folders` entry) and `[updates]`. A `folders` entry restating the default (`{ path = "x" }`, or `checkout` as the sandbox has it) hashes like `"x"`, and so does `checkout = "bind"` on the sandbox. Switching `checkout` is drift, applied by `rebuild`. A registry feature counts by the version last pulled on the host: once `run` or `rebuild` pulls a newer release of its tag (checked at most every 5 minutes), every instance built from the older one is drifted. The build context isn't hashed.

## Checking a config

- `devsandbox -C <dir> ls` resolves and validates every sandbox (merge and types) without touching the container runtime. It doesn't check that `folder`, `shell-rc` or `folders` paths exist, or that `services` names are defined: `run` does.
- The dashboard's config view shows a sandbox's table as written and as resolved.

## Example

```toml
[template.base]
init = true
worktree-branch = "me/${instance}"
caches = ["pnpm", "cargo"]
persist-shell-history = true
mounts = ["source=${sharedVolumes}/claude,target=${containerEnv:HOME}/.claude,type=bind"]

[services.postgres]
image = "postgres:16"
env = { POSTGRES_PASSWORD = "postgres" }

[sandbox.web]
extends = "base"
folder = "../web"
build = { dockerfile = "dockerfiles/web.Dockerfile" }
services = ["postgres"]
containerEnv = { DATABASE_URL = "postgres://postgres:postgres@postgres/postgres" }
postCreateCommand = "pnpm install"
customizations.vscode.extensions = ["dbaeumer.vscode-eslint"]
```
