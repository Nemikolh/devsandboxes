# Mounts and host state

What gets mounted into an instance container, where devsandbox keeps
host-side data, the VS Code integration files, and the host git wrapper that
guards every git call on a sandbox's repo. Read before adding a mount,
touching host paths, or running git on the host.

Code: `src/commands/run/mounts.rs` (`resolve_mounts`, `last_wins_by_target`,
`sort_parents_first`, `resolve_folders`, `resolve_caches`, `global_cache_warning`,
`provision_shell_history`, `resolve_shell_rc`, `shell_rc_wiring`,
`write_workspace_file`, `feature_mount_decision`, `merge_volumes`),
`src/commands/run/git.rs` (`host_git`, `host_git_bare`, `host_git_new`, `check_repo`),
`src/commands/run/editor.rs` (`write_vscode_name_config`),
`src/commands/vscode.rs` (`launch`), `src/commands/run/ssh_agent.rs`,
`src/commands/run/binds.rs` (`Fence`, `check_argv`, `warnings`),
`src/commands/run/mod.rs` (`materialize`, `run_container`),
`src/commands/run/clone.rs` (`ensure`), `src/config.rs`
(`Mount`, `MountContext`, `known_cache`, `SandboxProperties::caches`),
`src/git_guard/hooks.rs` (`seen`, `Sandbox::prepare`, `install`).

## Config is the mount boundary

Every host path a container gets comes from the config layer or from
devsandbox itself: the workspace, `folders`, `mounts`, `caches`,
`persist-shell-history`, `shell-rc`, feature mounts, and devsandbox's own
companions. No CLI flag or control request adds a mount; a dispatcher's
child is a sandbox of the same config (`dispatcher.spawn`) with only extra
env. An agent driving the CLI gets run/start/exec/stop, not arbitrary host
paths.

## What run mounts

In `materialize` / `run_container`:

- **Workspace**: the instance's `folder` (base checkout, worktree, or with
  `checkout = "clone"` its clone, never the checkout: [worktrees](worktrees.md#clones))
  at `workspaceFolder` (default `/workspaces/<basename>`), also the workdir.
- **Git companion** (worktree instances, and each `folders` worktree's base):
  `<base>/.git` read-write at the identical path, the clone's for a
  worktree of a clone ([worktrees](worktrees.md)).
- **The sandbox's own hooks** (every instance whose bound checkout or
  companion has a `.git` dir, the git guard on or off; none under a worker
  policy): `<data-dir>/devsandbox/git-hooks/<instance_id>/include/`
  read-only at `/run/devsandbox/git-hooks`, and the instance's
  `<n>/hooks` read-write over each git dir's `hooks/` the container sees
  ([Git guard](#git-guard), *Hooks*).
- **`worktree-link` store**: `<config dir>/shared-files/<repo>-<hash8>/` at
  its host path.
- **`mounts`**: devcontainer shorthand or object, `${…}` substituted
  ([config](../config.md#variables)), collapsed to the last entry per target
  (`last_wins_by_target`: `extends` concatenates `mounts` base-first, so the
  more downstream table replaces an inherited mount by re-mounting its target
  instead of the runtime rejecting a duplicate mount point; it runs before any
  source is created, so an overridden mount leaves no stub behind). Missing
  bind sources are created: a file when the source template's basename, each
  `${…}` (a `${localEnv:NAME:default}`'s default included) read as a dot-free
  name, has a dot after any leading dots, else a directory; a trailing `/`
  makes it a directory (`Mount::resolve` sets
  `ResolvedMount::source_is_file`). So `${sharedVolumes}/claude/${instance}`
  is a dir even for an instance named `web.2`, and `${devcontainerId}.json` a
  file. A bind's `sourceKind` (`"file"` / `"dir"`; shorthand
  `source-kind=file|dir`) overrides the guess, e.g. for a dotted dir `foo.d`;
  it is refused on other mount types and never reaches the runtime's argv. A
  feature update's mount is always a dir. An existing source is left as it
  is. A volume named with `${instance}` / `${devcontainerId}` is
  per-instance: recorded in `Instance.volumes`
  (accumulated across rebuilds) and deleted by `rm`. So is a bind source
  named with one that `run` created itself (`provision_bind_source`, for
  config and feature mounts alike; one that already existed, or with a `..`
  in it, is never recorded): its canonical path goes in
  `Instance.bind_dirs` (accumulated across rebuilds) and `rm` deletes it,
  so a later instance reusing the id starts without the old one's files.
  The instance's hooks dir (`git-hooks/<instance_id>/` in the data dir,
  [Git guard](#git-guard)) is recorded the same way, and is the one bind
  dir outside the config dir `rm` and `gc` delete: exactly that path for
  that `instance_id` (`commands::rm::own_hooks_dir`), never a symlink or
  a path that resolves elsewhere. It isn't open to phantom files.
  `run` also adds it to the host's bind-dir record
  (`<data-dir>/devsandbox/bind-dirs.toml`, `bind_dirs::Record`: config
  root, state key, `instance_id`, canonical path; a write failure is a
  warning), from which `rm` and a rolled-back `run` drop an entry only once
  its dir is gone, and `gc` reaps a dir whose instance left `state.toml`
  another way ([services](services.md#gc)).
  One that already existed (left by a failed `rm`, a lost `state.toml`,
  made by hand) is left unrecorded, never adopted
  ([decisions](decisions.md#per-instance-bind-dirs)): every `run` and
  `rebuild` warns, while its canonical path isn't among the instance's
  `bind_dirs`, that phantom files skip it and `rm` keeps it
  (`commands::run::mounts::instance_bind_warnings`).
  These per-instance volumes and bind dirs, and only these (by exact
  volume name or bind source), are where a credential claim's phantom
  files may be written ([images and features](images-and-features.md#credential-claims),
  *Phantom files*).
- **`folders`**: each entry (or its detached worktree, or its clone) at its
  container path.
- **`caches`**: one entry per name, the last one winning
  (`SandboxProperties::caches`), bind-mounted at
  `/var/cache/devsandbox/<dir>` plus the tool's env var(s) pointing there
  (`known_cache`: pnpm → `pnpm-store`, cargo, npm, yarn, go → `go-mod`,
  pip). A per-instance cache (a bare name, or `scope = "instance"`) is
  `<config dir>/shared-volumes/caches/<instance_id>/<dir>`: keyed by the
  id, it survives `rebuild` and rename, and `caches/<instance_id>` goes in
  `Instance.bind_dirs`, so `rm` deletes it, other instances' fences refuse
  it, and `gc` reaps an orphaned one. A global cache (`scope = "global"`)
  is `<config dir>/shared-volumes/<dir>`, shared by every sandbox of the
  config root that lists it globally; `run` warns of each one every time
  (`global_cache_warning`: a writable dir other sandboxes run code from).
  No home directory is involved (a non-root user can't reach `/root`,
  0700), so the same target serves any `remoteUser`/`containerUser`; the
  host-created source is as writable in the container as the workspace.
  Whatever the scope,
  an npm, pnpm, yarn or cargo cache also sends its public registry's
  traffic through the daemon's package store, which only the daemon
  writes ([package cache](../daemon/package-cache.md#wiring)).
- **`persist-shell-history`**: `shared-volumes/history/<instance_id>/` at
  `/commandhistory`, `HISTFILE` set in env and pinned in `~/.zshrc` /
  `~/.bashrc` (VS Code's shell integration resets the env value before
  `~/.zshrc` is sourced, so only a line in the rc file survives every
  startup path). A directory, since Apple `container` can't bind files. An
  existing history file is reused untouched, and keying by the id keeps it
  across rename and `rm` + `run`. Kept on `rm`; `gc` reaps orphans.
- **`shell-rc`**: each file's parent dir read-only at `/devsandbox/rc/<i>`,
  sourced from the rc files, as `remoteUser` so `$HOME` is theirs, by a line
  guarded with `[ -r … ]` (a shell still starts if the mount is gone) and
  added once (a missing rc file is created). A missing host file is an
  error: unlike `mounts`, creating an empty snippet would hide a typo.
- **Feature mounts** last: a target already claimed wins
  ([images and features](images-and-features.md)).

`sort_parents_first` orders all `--mount`s by target depth (then path,
stable) so nested mounts stay visible on every runtime: docker sorts this
way itself (moby `container.SortMounts`), but that is undocumented and not
something to rely on for Apple `container`.

Under a worker policy, a host path devsandbox is about to create must
resolve (symlinks, `..`) under the fleet root (`guard_create`): the bind
check on the final argv comes after the create, and a container that can
write `shared-volumes/` could plant a symlink there pointing at any host
dir.

## What no bind may reach

`src/commands/run/binds.rs` (`Fence`) refuses, on every host and with or
without credential claims, read-only too, a bind whose source:

- covers a config root: the running one or any an instance in
  `state.toml` came from (`Instance.config_dir`). A sandbox that needs
  config files binds them read-only, one bind each; a config inside its
  own `folder` (`folder = "."`, or a config dir inside the repo) is refused
  even when the instance gets a worktree, since its companion `.git` is
  the config's: the config moves beside the repo;
- covers a whole `<root>/shared-volumes/` (a subdir is fine);
- covers or lies in another instance's worktree (`.worktrees/<id>/`,
  `.worktrees/<id>.folders/`, its recorded `worktree` and `folders`
  worktrees) or per-instance bind dir (`Instance.bind_dirs`, its
  shell-history dir);
- for an instance on clones (`checkout = "clone"`), covers a checkout it
  clones (its `Instance.checkout`, each `FolderMount.checkout`) or lies in
  that checkout's `.git` (`Fence::cloning`; `Fenced::Cloned` says the
  sandbox works on a clone of it). `${localWorkspaceFolder}` stays the
  checkout, as devcontainer defines it, so this is what keeps a `mounts`
  entry of it, or of its `.git`, from bringing the checkout back; a dir of
  its work tree outside `.git` passes. `materialize` adds them once each
  checkout passed the fence itself and its clone is seeded, and
  `binds::check_argv` from the instance's record (`Fence::for_instance`);

and a mount of another instance's per-instance named volume
(`Instance.volumes`). Sources are compared as `key_guard` compares them
(`key_guard::source_forms`: `~` expanded, cleaned lexically, and with
symlinks resolved), and `key_guard` refuses what it guards
([fleet](../daemon/fleet.md)). The other instances are every record whose
`instance_id` isn't this one's, so a `rebuild` passes its own paths.
Checked on `folder` and `folders` before anything is created
(`Fence::check_folders`), on `mounts` before their sources are created
(`resolve_mounts`), and over the final argv (`binds::check_argv` in
`run_container`, next to `key_guard::check_argv`). Build contexts and
dockerfiles aren't binds: a config root may be one.

`binds::warnings` adds, before the container is created:

- the host-class warning, when this host brokers a credential
  (`credentials.toml` has an entry) and the sandbox can act as the host:
  it runs privileged, a bind covers a runtime socket
  (`worker_policy::host_sockets`, or a file named like one), or a bind
  covers or lies in the host's display or session sockets
  (`binds::session_sockets`: `/tmp/.X11-unix`, `$XDG_RUNTIME_DIR`, an
  absolute `$WAYLAND_DISPLAY`, the session bus's `unix:path=`). One line,
  every reason;
- for an instance with credential claims (an enabled feature declares
  one), each writable bind other instances run code from: a global cache's
  dir of any config root, another instance's checkout or base (its `.git`,
  the companion mount). Without claims nothing the broker keeps from an
  instance is gained, so it stays quiet. The global caches the sandbox
  itself lists are skipped here: their own line from `run`
  (`global_cache_warning`) says the code runs with the claims.

Who owns what lands in these binds is the identity plan's
([identity](identity.md)): it relabels binds under SELinux, and
`devsbd identity apply` hands empty root-owned named-volume mount points
(feature volumes included) to the adopted account, moves the ones the
image seeded with its old ids along with a remap, and adds it to the
docker socket's group when a bind brings the socket in.

## ssh-agent

Relay first: with an embedded `devsbd` helper (unix), nothing is mounted;
the helper serves the agent socket over `exec` ([helper](../helper/)).
Builds without the helper fall back to bind-mounting the host agent through
a re-pointable symlink `<data-dir>/devsandbox/agent/<instance_id>.sock`
(refreshed on `start`), only on runtimes with file binds. `rm` deletes the
link; `gc` sweeps leftovers.

## Host paths

| path | what |
|---|---|
| `<data-dir>/devsandbox/state.toml` (+ `state.lock`) | every instance, all config roots ([lifecycle](lifecycle.md#statetoml)); `$XDG_DATA_HOME`, else `~/.local/share` |
| `<data-dir>/devsandbox/bind-dirs.toml` (+ `bind-dirs.lock`) | every per-instance bind dir `run` created, all config roots, for `gc` |
| `<data-dir>/devsandbox/logs/<instance_id>/build.log` | per-instance build log |
| `<data-dir>/devsandbox/agent/` | ssh-agent links (mount fallback) |
| `<data-dir>/devsandbox/git-hooks/<instance_id>/` | the sandbox's own hooks dirs and moved `core.hooksPath` values ([Git guard](#git-guard)), bound into that instance only |
| `<cache>/devsandbox/features/` | feature cache and build contexts |
| `<config dir>/.worktrees/<instance_id>/`, `<instance_id>.folders/` | worktrees |
| `<config dir>/shared-volumes/` | global caches, shell history, `${sharedVolumes}` |
| `<config dir>/shared-volumes/caches/<instance_id>/` | per-instance caches |
| `<config dir>/shared-files/` | `worktree-link` stores |

Runtime objects are namespaced by `project_id` (services, networks) or the
globally unique `instance_id` (containers); see [services](services.md).

## VS Code

- `write_workspace_file`: `/workspaces/<instance>.code-workspace` inside the
  container, written on `run`/`rebuild` (best effort). The window title is
  the file name, so the window is named after the instance. Roots: the
  workspace (named by its basename like the extra roots, else the instance
  when the basename is empty or shared with one, where the name would be
  ambiguous) then `folders`; `terminal.integrated.cwd` pinned to the
  primary root, since a multi-root workspace otherwise picks the terminal
  cwd from whichever root holds the active editor.
- `write_vscode_name_config`: the Remote-Containers `nameConfigs/<container>.json`
  for each installed product (`Code`, `Cursor`, `VSCodium`) with
  `customizations.vscode.extensions` and `remoteUser` (the instance's
  recorded exec user, `Instance::remote_user`: [identity](identity.md)),
  and `portsAttributes."<port>".onAutoForward = "ignore"` for each
  credential broker listener (`credentials::instance::ports`; other
  attributes kept), so VS Code never forwards one; written by `run` when
  any of these is set and by every `vscode` launch.
- `vscode::launch`: `code --file-uri` (or `--folder-uri` without a workspace
  file) on `vscode-remote://attached-container+<hex(name)>/…`; on Apple
  `container`, `apple-container+<hex({id, image})>`, which needs VS Code's
  `dev.containers.experimentalAppleContainerSupport`. nameConfigs extension
  install is Docker-only, so on Apple `container` the extensions go into the
  workspace file as recommendations instead. Its image is empty when
  inspect can't tell (the resolver only requires `id`). `code` runs
  detached, its output discarded. The extensions come from the sandbox
  resolved in the instance's own config root; one that doesn't resolve
  keeps the extensions `run` registered.
- `vscode::Goto` (`vscode --goto`, the dashboard's `:code --goto`): the host
  `code` runs first, as it opens or focuses the window the in-container
  CLI needs, then a root exec of the helper's `devsbd vscode-goto`
  ([in-container](../helper/in-container.md)) opens the file: root, to
  find the window whoever owns it (the helper drops to the owner for the
  CLI). The helper polls up to `vscode::GOTO_WAIT_SECS` for the window, as
  a first attach may install the VS Code server before the extension host
  appears; the host's bound (`vscode::GOTO_TIMEOUT`) adds slack for the exec and
  the remote CLI.

## Host git

Containers write the repo's `.git` (worktree instances bind-mount the base's
whole `.git`), so every host git call on a sandbox's repo goes through
`run::git::host_git` ([why](decisions.md#host-git)):

- `-c core.hooksPath=/dev/null -c core.fsmonitor=false`, stdin closed,
  `GIT_TERMINAL_PROMPT=0`, `GIT_NO_LAZY_FETCH=1` (no fetch from a
  promisor remote behind a read; git 2.44 and later),
  `GIT_DIR`/`GIT_COMMON_DIR`/`GIT_WORK_TREE` removed.
- No filter driver runs: a sandbox-written `.gitattributes` can name any
  filter the user's global or system config defines (`filter=lfs` plus an
  `.lfsconfig` URL would have host git-lfs fetch with the user's
  credentials). `GIT_LFS_SKIP_SMUDGE=1`, and for each driver name found
  there (`run::git::user_filter_names`: `git config --global|--system
  --includes -z --name-only --get-regexp`, from `/`, once per process)
  `run::git::neutral_filter_args`: `smudge`/`clean` = `cat`, an empty
  `process` (git then applies nothing and spawns nothing; `smudge`/`clean`
  = `cat` stay inert were it ever read as unset) and
  `required=false` (so that is a pass-through), passed as `--config-env`
  since a name may hold `=`. Files a host checkout writes are the blobs as
  stored: LFS files stay pointers.
- `check_repo` first: the repo's local config files are parsed as files
  (never `git config`, which follows includes) and every key checked against
  an allowlist of keys that can't run commands (it includes
  `branch.*.vscode-merge-base` and `branch.*.github-pr-*`, which VS Code's
  git and GitHub Pull Requests extensions write, gh's
  `remote.*.gh-resolved`, `remote.*.github-pr-remote` and
  `branch.*.gh-merge-base`, and the sparse-checkout, `index.sparse`,
  `submodule.*.branch` and `maintenance.auto|strategy` keys git writes;
  `remote.pushDefault` only as class (c) below binds it;
  `extensions.partialclone` refuses, as an older git without
  `GIT_NO_LAZY_FETCH` lazy-fetches through the promisor remote; git-lfs's
  `customtransfer`, `extension` and `standalonetransferagent` keys run
  commands, so they refuse); `ext::` URLs (remote, push,
  `insteadOf`, submodule) refuse too, as does any
  `objects/info/alternates`. A refusal names the file and key for the user
  to review; nothing is auto-fixed. Config files are read without
  following a symlink or blocking, at most `MAX_CONFIG` bytes.
  `run::git::dir_findings` lists, as `run::git::Finding`s, every such key,
  alternates, and the git dirs' `commondir` and symlinks below, carrying on
  past a dir it can't list; `check_repo` refuses on the first. The
  symlinks walk goes by dir handles (`nofollow::Dir`) and stops with a
  finding past `MAX_WALK_ENTRIES` entries or `MAX_WALK_DEPTH` levels.
- `check_repo` also refuses a repo whose git dirs point host git elsewhere
  (`git_dirs`, `dir_findings`, `symlinks`): a `.git` symlink; a
  `gitdir:` file other than git's own linked worktree (it must name
  `<common>/worktrees/<name>`, whose `gitdir` back-pointer names this
  checkout's `.git` and whose `commondir` names `<common>`, paths compared
  canonical); a `commondir` in a main git dir; a symlink as a direct entry
  of the git dir or common dir, anywhere under their `refs/` or `logs/`
  (a symlinked reflog makes host git append to any host file), or in
  `objects/`, `objects/info/`, `objects/pack/` (loose objects aren't
  walked: too many, and a redirected one only fails to inflate). The path
  *to* the repo may go through symlinks.
- What the git guard's record holds for the repo ([Git guard](#git-guard);
  `git_guard::held`, by canonical common dir, read without its lock; a
  missing or unreadable record holds nothing) passes `check_repo` in three
  classes only (`run::git::recordable`), each key in the file and with the
  value recorded: (a) what `host_git`'s argv neutralizes,
  `core.hooksPath`, `core.fsmonitor` and `filter.<name>.*`, each recorded
  filter name added to that repo's `neutral_filter_args`; (b) keys none of
  its commands read: `alias.*`, `core.editor`, `sequence.editor`,
  `commit.gpgsign`, `tag.gpgsign`, `user.signingkey`, `gpg.*`,
  `diff.<driver>.*`, `merge.<driver>.*`; (c) the git guard's check 6
  values `refusal` doesn't refuse outright: `remote.pushDefault`, which
  `dir_findings` lists (`run::git::PUSH_DEFAULT`) only when its value is
  neither `.` nor the name of a remote with a non-empty URL list in the
  config git reads for that git dir (`run::git::read_by`: the common
  `config`, and its own `config.worktree` only under
  `extensions.worktreeConfig`; `run::git::remote_names`,
  `run::git::names_a_remote`).
  On a clone devsandbox seeded (the record marks it `clone`,
  `run::git::Holds::clone`) the three classes pass whatever their value,
  with no record, each filter name found neutralized as a recorded one
  is: the user's git never reads a clone, and host git neutralizes or
  never reads those keys.
  The URL keys `refusal` allows pass as they did: `fetch_trusted_origin`
  fetches origin's only as the git guard trusts it. Every other key
  (`core.sshCommand`, which `fetch_trusted_origin` reads over an ssh URL,
  included), an `ext::` URL, an include and every pointer finding refuse
  whatever the record holds. `read_origin` checks the same way;
  `host_git_bare` doesn't read the record.

`rm` runs `check_repo` before tearing anything down so it never stops
half-way.

Two siblings cover the git the fleet's code moving runs
([fleet](../daemon/fleet.md#moving-code)), with the same flags and env:
`host_git_bare` for a bare repo devsandbox keeps (the control plane's repo cache: the
dir is the git dir, its `config`, alternates, `commondir` and symlinks
checked as `check_repo` checks a checkout's main git dir) and `host_git_new` for a dir with no `.git` yet (`git
init`; refused once one is there).

A third, `host_git_index`, is the git guard's index read
([Git guard](#git-guard)): `-C <work tree>` or `--git-dir <dir>` (run
from `/`, so no prefix narrows the listing) through
`run::git::IndexAt`, the same flags and env with `GIT_INDEX_FILE`
removed, and only `ls-files --sparse --stage -z` (`--sparse` dropped on
a git before 2.35, `git --version` read once per process), so a sparse
index (`index.sparse` with a cone-mode sparse checkout) is listed as
it is, never expanded. It takes `check_repo`'s pointer checks
(`git_dirs`, `dir_findings`) but neither its key refusal nor a listing
error (`Finding::Unlisted`: `ls-files` reads no refs), and a predicate
the guard passes lets through the findings the record holds; a
`--separate-git-dir` gitfile `git_dirs` refuses passes when it is the
recorded one. `run::git::read_index` runs it as `runtime::bounded`
does, under `INDEX_TIMEOUT`, its output capped at `MAX_INDEX_LISTING`
bytes, and parses the output (`run::git::parse_stage`) into
`run::git::IndexEntry`s (mode and path; `GITLINK`, `SPARSE_DIR`). A git
that ran and exited non-zero gets one control read
(`run::git::control_read`): the same command, under the same timeout
and cap, with `GIT_INDEX_FILE` naming a missing file in a fresh `0700`
dir under the temp dir, removed after. Only when the control succeeds is
the index `IndexError::Unreadable`; a control that fails too is
`IndexError::Skipped`, told with the first line of its stderr, as are a
refusal, a git that can't be spawned, one killed by a signal, the
timeout, the cap and output it can't parse.

### Trusted origin

A container can also rewrite `remote.origin.url`, so every host fetch of
origin (`run`'s start point, `rm`'s prune) is `fetch_trusted_origin`
(`src/commands/run/origin.rs`, [why](decisions.md#host-git)):

- `run::git::read_origin` reads the URL from the common dir's `config` as
  a file (the remote's first `url`, the one `git fetch origin` uses) and
  keys the repo by its canonical common dir.
- `git_guard::origin_trusted` trusts that URL as check 6 of the git guard
  does ([Git guard](#git-guard), *URLs*), from its record and cached
  GitHub answers only, never a lookup. A base the record keys to another
  common dir than the one its `.git` names now, or holds `absent`, never
  passes. Otherwise it passes when no record holds the common dir (no
  sandbox ever bound the checkout); when the checkout's guard is off for
  the recorded common dir, as `git_guard::guard` decides it
  (`git_guard::Fetcher::binds`: `git-guard = false` on every bind of the
  fetching instance keyed to that common dir, and on every running
  instance's); or when `checks::origin_passes` passes it at
  `remote.origin.url` in the common dir's `config`, check 6's own
  `Collect::verdict` over a scope of the record's bases: the record holds
  it there, as that check compares it (a held URL also passes as another
  `https://`, `ssh://` or scp-like URL of the same host, path and ssh
  user, so a switch between https and ssh passes), or it is a GitHub URL
  whose repo is a home or in a home's fork network. The fence and binds
  are the instance's (`Fetcher::of_instance`); at `run`, those check 6
  takes there: every fenced folder's recorded fence and the binds of
  `folder` and each `folders` entry. A clone's seed passes its checkout's recorded fence and
  no bind. A clone's first record, taken again whenever a seed's own
  rename places the clone, holds the URLs it was seeded with, so its
  seeded origin passes.
- A trusted URL is fetched by value with devsandbox's refspec
  (`fetch_args`: `+refs/heads/*:refs/remotes/origin/*`, or one branch),
  never the remote by name, so neither a rewrite after the check nor the
  config's `remote.origin.fetch` matters. `refs/remotes/origin/HEAD` is
  left as is.
- Otherwise nothing is fetched (`Fetched::Untrusted`), with a warning
  that the URL isn't one devsandbox can confirm is the user's.

### Git guard

`host_git` protects devsandbox's own git; the user's git on the host reads
the same `.git`. The git guard (`src/git_guard/`, [why](decisions.md#git-guard))
sets aside what a sandbox planted there that the user's git would run or
follow, best effort: an error is a warning, never a failed command.

- **When**: `git_guard::guard` runs over every checkout an instance binds
  (`git_guard::binds`: its `base_folder` with its `worktree`, and each
  `folders` entry's `base` with its `worktree`) in `run` and `rebuild`
  (`materialize`: before create, and after the lifecycle commands through
  `git_guard::After`, which also runs when anything fails once the
  container exists, and again in `run::progress::rollback` after a
  rolled-back run's container is removed), `start` (before the container
  starts), `stop` (after it stops) and `rm` (after the container is
  removed), and on the daemon's watch (`serve::guard`,
  [host poll](../daemon/host-poll.md#the-git-guard-watch)): while an
  instance that binds a checkout (`git_guard::binds_checkout`: its
  `base_folder` or a `folders` entry's `base` has a `.git`) runs, a pass
  (`git_guard::watch_pass`, the instance's binds re-read from its config)
  runs when its watch arms and moments after a write under what the last
  pass read (`checks::Watch`: the common dir and every checked git dir,
  and each dir the pass listed (`hooks/`, `worktrees/`, the `modules/`
  walk), whole; each bound root and gitlink path only for the names the
  checks read there (`checks::ROOT_NAMES`, `checks::ABSENT_ROOT_NAMES`
  for a base recorded absent, `Watch::named`); the dir of each file it
  read (configs, pointers, included files under a bound path, each
  index), for that file's name where the dir isn't a git dir; on macOS
  each of those files too). Check 8 (`Collect::nested` over the tracked
  dirs) and check 9's enclosing-repo part (`index::enclosing`) run in the
  commands' passes and in a watch pass an index change asks for
  (`Watching::deep`); every other watch pass reads the index only for
  gitlinks. A watch pass checks `Watching::stop` between scopes and index
  reads, and skips the URL check and the lookups' second pass once the
  daemon stops. A checkout `git-guard = false` turns off is skipped
  (*Hatches*).
- **Record** (`git_guard::record::Record`): `<data-dir>/devsandbox/git-guard.toml`,
  one checkout per canonical common dir, written by `git_guard::record`
  before the folder's first host git, so `host_git` reads it from its
  first call, and after the run's refusals of that folder: in `run` after
  `worker_policy` and the fence (`binds::Fence::check_path`) passed the
  main folder and before `prepare_worktree`, and in `materialize` after
  `worker_policy` and `binds::Fence::check_folders` passed the main
  folder and each `folders` entry, before `mount_folders` (with
  `git-guard = false` too). A bound base with no `.git` then is recorded
  absent (`Record::absent`, keyed by the base, its own
  `record::Checkout` from `checks::first_absent`) and never gets a first
  record of a checkout later: a `.git` there afterwards is the sandbox's
  (check 9, *Bound folders inside a repo*). A bound base no checkout holds is
  recorded at its `run` (`git_guard::first_root`): a `.git` dir, a linked worktree's
  gitfile naming `<common>/worktrees/<n>` whose `commondir` names the
  common dir and whose `gitdir` names it back, or a `--separate-git-dir`
  gitfile naming a git dir; a `.git` symlink or any other gitfile is
  refused with a warning. The checkout keeps each base and what its `.git`
  was (`record::Base`), and `checks::first_record` holds everything the
  checks flag then (hooks and other files by hash, symlinks by target,
  keys with their value, what can't be read or hashed by its `lstat`
  identity (`nofollow::identity`: dev, inode, mode, size, mtime and
  ctime, each to the nanosecond; ctime is the kernel's, which no process
  can set, so an in-place rewrite with its mtime reset still differs),
  never by the error, linked worktrees' `gitdir`s, a gitlink's embedded
  git dir (`Checkout::embedded`), nested `.git`s and bare `HEAD`s by path
  (`Checkout::nested`), held whatever they later hold, every check 6
  value git reads but a configured remote's name, with no lookup, and each
  `submodule.*.url` of each bound work tree's `.gitmodules` resolved as
  `git submodule init` resolves it (`checks::urls::submodule_url`: a `./`
  or `../` URL against the first URL of the default remote, the `HEAD`
  branch's `branch.*.remote`, else the only remote, else `origin`, or the
  work tree's path when that has none), held under the `.gitmodules`
  path so the value `git submodule init` copies passes), passing again
  until included files are hashed and embedded git dirs checked too. Recording hashes every hook and reads
  past the budget's end as nothing else does: what it can't read in
  budget is held by identity. A base of
  an already recorded common dir only joins its bases. With `checkout =
  "clone"` the checkout is recorded when its clone is seeded
  (`commands::run::clone::ensure`), as a bind's at its first `run`: no
  sandbox ever writes it. A checkout first bound, its instance then
  switched to a clone at `rebuild`, keeps the record of its first `run`,
  and the guard runs on it once more at the switch
  ([worktrees](worktrees.md#clones), *Switching*). The clone is recorded by `git_guard::record_clone`
  once seeded, and at each `run` and `rebuild` that binds it with no record
  yet, marked `clone` (`record::Checkout::clone`): only when `<clone>/.git`
  is a real dir resolving to itself, never a gitfile's or symlink's target
  (the sandbox writes the clone, and could name the checkout's git dir),
  and never over an existing record of that git dir.
- **Scope** (`git_guard::scopes`): a bind's common dir is always the one
  its base was recorded with, never what its `.git` names now. The roots
  are the bases, the bound worktrees and that common dir. A base with a
  `.git` but no record is warned about and not checked; one recorded
  absent is a scope of its own (`checks::Scope::absent`), rooted at the
  base, checked by `checks::pass_within` as *Bound folders inside a
  repo* says. A clone's scope (`Scope::clone`, from its record) checks
  only what `host_git` refuses beyond its three classes: the root
  `.git`, the pointer findings and each config's keys but those classes
  (`run::git::recordable`), in the common dir, its `worktrees/<n>` and
  submodule git dirs; no hooks, index read, URLs or legacy remotes, since
  the user's git never reads a clone. Its hooks bind stays (*Hooks*): the
  sandbox's hooks stay in the sandbox and its hook managers keep working.
- **Root `.git`**: a base's `.git` that isn't what was recorded (a
  symlink, a gitfile where a dir was, another gitfile, a dir where a
  gitfile was, missing) is a finding. A recorded gitfile goes back. A
  recorded dir goes back only from the watch, which holds each bound
  base's `.git` dir open from its arm (`git_guard::Held`, an fd opened
  `O_NOFOLLOW`): a dir there that isn't the held one (`checks::SWAPPED`)
  is a finding too, while the held dir still exists. Once what's there is
  set aside, the held dir's path (`nofollow::fd_path`: `/proc/self/fd/<n>`
  on Linux, `F_GETPATH` on macOS) must lie under the same bound root and
  `lstat` as that dir, and it is renamed back to `.git` by dir handles,
  never over an existing path (`nofollow::move_dir`, `renameat2`'s
  `RENAME_NOREPLACE` through `syscall`, `renameatx_np`'s `RENAME_EXCL`;
  where the filesystem lacks it, `EINVAL`, `ENOSYS` or `EPERM` on Linux,
  `EINVAL` or `ENOTSUP` on macOS, an `lstat` then `renameat`, told as not
  atomic: an empty dir made in between would be replaced). A put-back that
  fails is told with why (`put back nothing: <why>`). Otherwise, and in
  the commands' passes, the tell says to move it back by hand. While the
  common dir under that base is lost, nothing else in it is checked.
- **Checked git dirs** (`checks::pass`): the common dir, each
  `worktrees/<n>` admin dir and each submodule git dir under `modules/`
  (walked, names may hold `/`, nested `modules/` included) of the common
  dir and of each linked worktree whose `gitdir` resolves on the host.
  The configs, hooks, included files and pointer files below a root, and
  the listings of `worktrees/`, `modules/` and `hooks/`, go through
  `git_guard::fs::Tree`: dir handles that never follow a symlink
  (`nofollow::list`, `nofollow::read`), so nothing is read through a
  symlinked dir. A path behind one is told apart from a missing one
  (`nofollow::Mode::Blocked`, `fs::Kind::Blocked`): a symlinked
  `modules`, `worktrees` or `hooks` is itself a finding, and a recorded
  include behind one is one too (*Checks*). `run::git::pointer_findings`
  lists `refs/`, `logs/` and `objects/` for symlinks only, reading no
  content, by dir handles too (`nofollow::Dir`: each subdir opened from
  its parent's handle, never following a symlink), with at most
  `run::git::MAX_WALK_ENTRIES` entries and `run::git::MAX_WALK_DEPTH`
  levels; past either it is a `run::git::Finding::Unlisted`, which
  `host_git` refuses on as on any listing error (off unix, a plain
  `symlink_metadata` walk with the same entry cap). One path doesn't use
  handles: resolving a pointer (a worktree's `gitdir`, a submodule's
  `core.worktree`) canonicalizes its path and reads the gitfile it names
  with `run::git::read_regular`, whose leaf isn't followed: a check, then
  a use.
- **Checks**: in each checked git dir, what `host_git` refuses
  (`run::git::pointer_findings` and `run::git::file_findings` over its
  config files; `core.hooksPath` included, which moves instead where the
  instance has its hooks dir, *Hooks*), but a submodule's
  `core.worktree` naming a work tree whose `.git` names that git dir back;
  each `hooks/` file but `*.sample` (a `hooks` symlink isn't followed): one
  the record doesn't name is a finding by its name, never read (and
  copied into the instance's hooks dir in a git dir with no bind yet,
  *Hooks*); a recorded one is hashed, or, held by identity, compared by
  its `lstat` identity;
  each `worktrees/<n>`: a plain dir whose `commondir` names the common dir
  and whose `gitdir`, when it resolves on the host, names a gitfile naming
  the admin dir back (one that doesn't is a worktree made in the container,
  skipped); each bound worktree's `.git`: a gitfile naming its admin dir
  under the common dir's `worktrees/`, named back. Each included file
  (`include.path`, `includeIf.*.path` the record holds, every condition
  taken as met, relative to the includer, `~/` expanded, 10 deep) under
  the common dir or a bound work tree must match its recorded hash; one
  elsewhere is left alone. An include reached through symlinks (the file
  itself, or a dir on the way) is resolved by their link text, lexically
  against each link's dir, up to 8 links (`checks::Collect::resolve`):
  the links' text is recorded and compared, and when the end is under a
  bound path, read through `fs::Tree`, its hash too; an end outside every
  bound path (your dotfiles) is held by the links' text alone. What the
  record holds is no finding (`record::Checkout::holds`). A gitlink's
  embedded git dir the record holds is checked as a submodule git dir.
- **URLs** (check 6, `git_guard::checks::urls`, after the index read):
  per checked git dir, the config git reads there (`Collect::read_by`, as
  `run::git::read_by` reads it for `host_git`:
  the common dir's `config` and what it includes, and that git dir's own
  `config.worktree` only when the common `config` sets
  `extensions.worktreeConfig`, never a sibling's). Configured remotes and
  their URL lists come from that view alone (`run::git::remote_urls`, a
  `url =` reset emptying the list), so a remote only a file git doesn't
  read names is no remote. Values are checked in every config file the
  pass reads, read by a view or not: one no git dir reads yet (a
  `config.worktree` before `extensions.worktreeConfig`) is checked
  against its unit's homes, its remote names those of the view git would
  read once it does (the common `config` and that file), so a planted
  value is set aside before the extension turns on and never kept as a
  last good copy. The values, each a finding unless it passes: `remote.*.url`,
  `remote.*.pushurl` (a submodule git dir's `remote.origin.url`
  included), `submodule.*.url`; `lfs.url` and `lfs.pushurl`, read as a
  repo's URL once `/info/lfs` (and a trailing `/`) is stripped, so `.git`
  is optional and a URL without it is a finding; `branch.*.remote` and
  `branch.*.pushRemote` unless `.` or a configured remote's name
  (`run::git::remote_names`: a non-empty URL list). A GitHub URL passes
  when the record holds it at that key and file, or its repo is a home or
  in a home's fork network. A **home** is a repo of the instance's fence
  (`Instance.github_repos`, carried as `git_guard::Github`) or one a
  recorded value of the same unit names: the superproject (its common
  dir, linked worktrees with it), or one submodule git dir, whose units
  `submodule.<name>.url` and the recorded `.gitmodules` URLs belong to
  (`<unit>/modules/<name>`), never the superproject's. Any other value (a
  local path, another host, a name that is no remote) passes only where
  the record holds it, at that key and file (a recorded `.gitmodules` URL
  counts for the same `submodule.<name>.url` key in the superproject's
  config), and never when it resolves under a bound path
  (`Collect::bound`: a local path or `file://` URL, a relative one against
  each bound work tree, lexically or once canonical), told then. "Holds
  it" (`Collect::held_at`) compares the raw values, or both reduced by
  `remote_url` when both are remote URLs over an encrypted transport
  (`https://`, `ssh://`, or scp-like `[user@]host:path`, git's rule: a
  colon before any `/`) to the host lowercased, the path without leading
  or trailing `/` and one trailing `.git`, and for ssh the user: `git`
  counts as https's none (https userinfo is a credential, dropped), no
  user as one of its own, since ssh then logs in as `~/.ssh/config`'s or
  the local one. So `https://host/o/r.git` held passes as
  `git@host:o/r`, never as `host:o/r` or `alice@host:o/r`. A value with
  an explicit port, a `%`, `?`, `#`, `\` or `[`, a path ending in
  `/.git`, a local path, a `file://`, `http://` or `git://` URL, a
  `<transport>::` URL or anything else matches only exactly; the record
  keeps the raw values.
  `remote.pushDefault` passes only as `.`, a configured remote's name, or
  the exact value the record holds at that key and file (not under a bound
  path), as `host_git`'s class (c) passes it. Findings too, unless the
  record holds them with their value: a remote whose URL list is empty
  (no `url`, or emptied by a `url =` reset), told as `remote.<name>.url`;
  `remote.*.mirror` true (git's booleans, a bare key included);
  `push.default` `upstream` or `tracking`; and each entry of `remotes/`
  and `branches/` in the common dir and each submodule git dir
  (`Collect::legacy_remotes`), held by hash. A repo's network is
  `broker::github::fetch_network`: `GET /repos/{owner}/{repo}`'s
  `source.full_name`, or its own name when it isn't a fork, a rename's
  redirect followed once on `api.github.com`. A home is never looked up
  for its own URL, nor is any URL of a config file the pass already sets
  aside whole. No answer (a failure, a timeout, a 404, the hourly cap) is
  a finding, and the pass tells which repos, homes included, got none and
  why. A host fetch of origin asks the same verdict of the one URL it
  fetches, from cached answers only ([Trusted origin](#trusted-origin)).
- **Lookups** (`git_guard::lookup::Lookups`, unix; off unix only homes
  pass): a pass looks nothing up. When it needs an answer it hasn't
  cached (`lookup::Found::Later`: a repo's network, or the host of an ssh
  alias, which only the asking pass runs `ssh -G` for) it leaves that
  value, and its config file is no last good copy; once its findings are acted on, a second
  pass of the checkout asks (`Pass::deferred`), its tells added unless
  the first had them. The lookups run with the instance's GitHub
  credential (`credentials::home::resolve` of kind `github` with
  `access.github.credential` and the instance's profile, taken only when
  the store holds an unexpired token for it, read as it is) through
  `broker::github::Https`, else anonymously through
  `broker::github::Anonymous` (no `Authorization`), over an `Upstream`
  made at the first call (`Upstream::from_host_within`: 3 s connect, 4 s
  idle). Each call runs on a thread of its own, waited on for at most
  `CALL_TIMEOUT` (5 s), each `ssh -G` of an alias (`runtime::bounded::run`,
  at most `ALIAS_TIMEOUT`, 2 s, and 16 aliases a guard) within the same
  `BUDGET` (10 s) for all of a guard's; a failed or timed-out call ends
  that guard's calls. Each checkout gets at most
  `lookup::MAX_LOOKUPS_PER_HOUR` (30) calls an hour, counted in the
  lookups file; past it a repo has no answer. Answers are cached by repo
  for the asker (the credential, or anonymous), a network for
  `broker::github::TTL`, a 404 for `MISSING_TTL`, no answer for
  `FAILED_TTL`: in memory per process (at most `github::CACHE_CAP`
  entries) and in `<data-dir>/devsandbox/git-guard-lookups.toml`, read
  and written under the record's lock, expired entries dropped when it is
  written.
- **Index read** (`git_guard::checks::index`, `Collect::indexes`), after the
  checks above: the index of each recorded base (`-C` the base, its
  recorded gitfile passed), of each linked worktree whose `gitdir`
  resolves on the host and names it back, bound or not (`-C` the
  worktree), and of each submodule git dir and embedded git dir a
  gitlink led to (`--git-dir`, up to the `modules/` walk's depth), each
  read once per pass through `run::git::read_index`, a pointer finding
  passing when the record holds its flag as the pass derives it
  (`Collect::passes`). It waits, told, until those findings are set
  aside, when the pass found what makes reading it unsafe
  (`Collect::blocks`): in its git dir (or, for a linked worktree, the
  common dir), as the longest checked git dir holding it, a finding in
  a config file or a file one includes (a key, an include, one
  unparsable or unreadable) or a pointer finding `host_git_index`
  refuses; its work tree's `.git`; a linked worktree's `commondir` or
  `gitdir`. A hook or a listing error holds no read back. It also waits
  when the pass's read budget is spent, as configs went unread. An index
  that isn't a regular file, that git ran on and failed to read, or that
  lists a path git refuses to check out (`index::refused_path`: a `.git`
  component in any case, `.`, `..` or an empty one, which no user's
  index holds) is itself a finding (`Flag::Index`, held by its `lstat`
  identity once `guard keep` puts it back, so a kept index stays until
  it changes); a skipped read is told and the index left. Entries with
  such paths are never checked. The first record reads every index
  whatever the pass found, and a failed read there is no finding. Then,
  over each index read:
  - **Gitlinks** (check 5, `Collect::gitlink`): each mode `160000`
    entry's `<path>/.git` (`fs::Tree`, so behind a symlinked dir it
    counts as absent) is absent, a gitfile naming a checked submodule
    git dir whose `core.worktree` names that path back, or a git dir the
    record holds as embedded; anything else is a finding.
  - **Nested git dirs** (check 8, `Collect::nested`): each ancestor dir
    of the index's paths and each sparse-directory entry
    (`index::tracked_dirs`), but the work tree's root and a gitlink's
    path: a `.git` of any kind, or a `HEAD` beside `objects` and `refs`
    or beside a `commondir` (a bare git dir), a few `lstat`s per dir.
- **Bound folders inside a repo** (check 9, `Collect::absent_root`): a
  base recorded absent has a `.git`, or a `HEAD` as check 8 says, at
  its root as a finding (a sandbox's `git init`); and when git's own
  upward search from it finds an enclosing repo (`index::enclosing`:
  `lstat`s of each parent's `.git` up to a bare git dir, a
  `GIT_CEILING_DIRECTORIES` entry or a filesystem boundary, as git
  stops, unless `GIT_DISCOVERY_ACROSS_FILESYSTEM`), checks 5 and 8 run
  over that repo's index paths under the base, read through
  `run::git::read_index` with nothing held: a gitlink's `.git` there
  must name a submodule git dir under that repo's `modules/` whose
  `core.worktree` names it back. A failed or skipped read is told and
  skipped.
- **Budget** (`git_guard::fs::Budget`): per checkout per pass, a
  `PASS_BUDGET` for reads (`Tree::read`, pointer reads) and a separate
  `COPY_BUDGET` for cross-filesystem copies, so a rename spends nothing
  and reads never eat the copies' share. A read the budget refuses
  (`fs::spent`) is no finding: the path is left in place and the pass
  tells, once per checkout, that it checked the checkout only in part.
  What needs no read is still found and set aside: a hook the record
  doesn't name, a symlink, a new `commondir` or alternates. A copy that
  doesn't fit the copy budget or the per-item limits leaves the item in
  place, told (*Acts*).
- **Acts** (`acts::apply`): each flagged path moves to
  `git-guard/<checkout>/<id>/item` (`<checkout>` is the common dir's repo
  name and a hash, `<id>` `G-` and 12 Crockford characters,
  `broker::asks::fresh_id`), beside a `manifest.toml` (`acts::Manifest`:
  id, instance, checkout, the bound root it was moved from, path, time,
  what was put back and its hash, the item's hash, whether it was
  removed (a special file), every finding). The findings are of what was taken, not of the
  pass's earlier read: once moved, the item is read from the data dir
  (`acts::read_item`, at most `MAX_ITEM`) and hashed (`acts::item_hash`;
  a symlink by its target), a file finding's hash is the item's, and a
  config file's keys and include entries are found again in the taken
  bytes (`checks::rederive`, as the pass finds them, `checks::ConfigFile`
  marking what the pass read as a config; check 6 against the remotes
  the pass found in the unit's other files, `checks::Pass::remotes`),
  which also decides what goes back. A config file, a recorded hook, an included
  file under the common dir, a worktree's `commondir` or `gitdir` and a
  bound worktree's `.git` get their last good copy back
  (`git-guard/<checkout>/last/`, refreshed, mode included, with the bytes
  a pass read and found clean); a root `.git` gitfile gets the recorded
  one; new hooks, symlinks, a main git dir's `commondir`, alternates, a
  legacy remote file, a gitlink's `.git`, a nested `.git` or bare `HEAD`, and an index that
  fails its read get nothing (an index's tell says `git reset` rebuilds
  it from `HEAD`, `checks::INDEX_HINT`). A changed included file under a work tree is never written:
  whatever goes back has the include entries naming it dropped
  (`run::git::without_entries`), and when nothing else is wrong, its own
  config goes back that way. Moves and put-backs walk from the bound root
  by dir handles that never follow a symlink (`nofollow::set_aside`,
  `nofollow::put_back`), and a put-back never replaces a path that exists
  again. Reads are capped (`run::git::MAX_CONFIG` for configs and
  pointers, `git_guard::fs::MAX_ITEM` for hooks); an item on another
  filesystem is copied over (`nofollow::set_aside`: each file `fstat`ed
  once open and copied through `take` of what's left). One over
  `MAX_ITEM`, deeper than `nofollow::MAX_DEPTH`, with more than
  `nofollow::MAX_ENTRIES` entries, or past what's left of the copy
  budget is left in place, its partial copy dropped, and told at each
  pass with why (`nofollow::Moved::Left`: "too big to copy across
  filesystems"); never removed. Only a special file (a FIFO, socket or
  device: no data) is removed without a copy. The original's removal
  after a copy never recurses: subdirs are lifted into the item's top
  dir and emptied there (`nofollow::empty_dir`, up to
  `nofollow::MAX_REMOVE` entries). A recorded root `.git` that is missing has nothing to set
  aside: it is told (a recorded gitfile goes back), with no set-aside dir.
- **Hooks** (`git_guard::hooks`): hooks the sandbox sets stay in it.
  - `materialize` takes the instance's binds (`hooks::seen`: a bound base
    at its `workspaceFolder` or `folders` target, a worktree there and its
    base's companion `<base>/.git` at its host path) and the git dirs among
    them (`Sandbox::commons`: each base's `.git` that is a dir), and when
    there is one and no worker policy, makes
    `<data-dir>/devsandbox/git-hooks/<instance_id>/` and records it in
    `Instance.bind_dirs`. After the pass before create, `Sandbox::prepare`
    takes every git dir under each (`Sandbox::git_dirs`: the common dir,
    each gitlink's embedded git dir the record holds, at its work-tree path,
    and each submodule git dir under their `modules/` and
    `worktrees/<n>/modules/`), read by dir handles from the bound paths
    (`fs::Tree`), never through a symlink. No mount is built from a path a
    mount spec can't carry (`hooks::mountable`: a `,`, `"`, `=` or a control
    character, newline included, in the source or target, which would let a
    sandbox-named dir under `modules/` add its own mount fields): such a git
    dir gets no hooks dir and no bind, told, and its name is no finding. At
    most `hooks::MAX_GIT_DIRS` git dirs get one; past it, told once. Per
    git dir: a missing `hooks/` is made as the user (`nofollow::make_dir`
    from its bound path, never by the runtime); a `hooks` symlink the
    record holds whose end (resolved against the git dir) lies outside
    every bound path stays, and the bind goes to the link's end resolved
    against the git dir's path in the container (`link_end_in_container`); one leading under a bound path (tracked hooks,
    `.git/hooks -> ../.githooks`) gets no bind, told, since the bind would
    hide those files in the sandbox; any other symlink or non-dir gets no
    bind, told. `<n>/hooks` (`<n>` is `hooks::name`, the git dir's
    `checkout_name`) is made when missing and then seeded with the hooks the
    record holds: a file only when its no-follow read hashes as recorded, a
    symlink only with its recorded target, nothing through a symlinked
    `hooks`. `<n>/bound` marks it bound. Mounts, joining the `--mount`s
    sorted parents first, so each comes after the bind it sits in: the
    instance's `include/` read-only at `/run/devsandbox/git-hooks`, and
    `<n>/hooks` read-write at `<git dir in the container>/hooks`; on a
    runtime that can't bind inside a bound dir
    (`Runtime::supports_nested_binds`: Apple `container`) at
    `/run/devsandbox/git-hooks.d/<n>` instead, a sibling of the read-only
    bind, never inside it, `include/<n>.config` naming it as
    `core.hooksPath` (written once, so a moved value stays) and
    `include/config` including it as below. At create, as root over exec,
    `/etc/gitconfig` gains `[include] path = /run/devsandbox/git-hooks/config`
    (`hooks::SYSTEM_SCRIPT`, `hooks::install`); an `/etc` that isn't
    writable, or any failure, is a warning.
  - **`core.hooksPath`**: a pass given the instance's hooks dir
    (`hooks::Sandbox`: in `materialize` before create, after the
    lifecycle, and from the instance at `start`, `stop` and `rm`) takes a
    `core.hooksPath` the record doesn't hold, in a checked git dir's
    `config` or `config.worktree` the container sees, as a move, not a
    finding (`Pass::moves`). `acts::apply` moves before it sets aside:
    it rereads the file, drops its unheld `core.hooksPath` entries
    (`run::git::without_entries`), appends the recorded value when none
    is left (a `git config` in the sandbox rewrote it in place), writes
    the file through `nofollow::replace` (a temp file renamed over it, by
    dir handles, never through a symlink), writes the last unheld value to
    `include/<n>.config` (`<n>-worktree.config` for a `config.worktree`), and
    adds that file to `include/config` (`hooks::included`): `[includeIf
    "gitdir:<git dir in the container>"] path = <file>`, wildmatch
    characters escaped, no trailing `/`, and for a `config` a second
    entry `gitdir:<git dir>/worktrees/`, which a linked worktree matches.
    A new `config`'s entries go first, a `config.worktree`'s last, so a
    linked worktree's own wins; a listed file keeps its place, its patterns
    rewritten there when its git dir's container path changed (a rebuild
    with another `workspaceFolder` or `folders` target), so a later move
    only rewrites `<n>.config`. Each move is told with an id and a
    manifest (`Manifest::moved`, no item); `guard keep <id>` appends
    `core.hooksPath` to that config again and records it. An unset in the
    sandbox leaves the moved value until `rm`. Without the instance's
    hooks dir, or in a git dir the container doesn't see, it is a
    finding, set aside.
  - **Hook files**: with the bind, a file in a git dir's host `hooks/` is
    one the user added or one written around the bind, a finding as
    *Checks* says. In a git dir with no bind yet (after create, no
    `<n>/bound`: a submodule git dir made since), it is also copied into
    `<n>/hooks` (`Pass::into`, `Sandbox::take_hook`), which the next create
    binds.
- Off unix, `git_guard::fs` has no dir handles: each path is checked
  component by component with `symlink_metadata`, then used, so a swap in
  between is followed. No-follow reads and moves are unix only.
- **Tells**: each act is a `warning:` line in the command's output (in
  `run`, `rebuild` and `start` also the build notes), or a line in the
  daemon's log for a watch pass, which also shows each act as a desktop
  notice (`devsbd::desktop::notify_desktop`, rate-limited per instance by
  the watch's own `RateLimit`, a repeat at the same path within a minute
  dropped: `serve::guard::notice`, that a sandbox changed the path, which
  the user's git reads, what devsandbox did with the id and the
  `devsandbox guard keep <id>` that keeps it, then the findings, cut to
  300 characters, under the instance's name; past `MAX_WATCH_ACTS` acts
  in `ACTS_WINDOW`, one notice
  and one log line that the instance keeps rewriting a path, and no more
  watch acts for it in that window,
  [host poll](../daemon/host-poll.md#the-git-guard-watch)). A tell
  (`acts::tell`) is one line in plain words for a user who has never heard
  of the guard: which instance changed which path, when, that the user's
  own git reads it, every finding (`key = value`, `` hook `name` ``, a
  symlink's target), then what devsandbox did: set the change aside (the
  id and where the item is kept) and what it put back, removed it (why),
  or left it in place (`devsandbox left it in place: <why>`). A move's
  tell, one per move, says its hooks run in the sandbox, not in the user's
  host git. A set-aside item's tell ends with the `devsandbox guard keep
  <id>` that keeps it (for an item with no hash: records it, the item
  moved back by hand) and the `devsandbox guard dismiss <id>` that leaves
  it set aside, except in a process that will ask (`Ctx::asking`, from
  `git_guard::ask_after`): the daemon's watch and its verb subprocesses
  always name them, so a verb sent to the daemon prints them and then
  asks. Every tell and notice is one line with the sandbox-written text
  (paths, findings) stripped of control characters (`git_guard::one_line`,
  `inbox::sanitize`, newlines made spaces).
- **Answers**: each set-aside item's manifest holds the user's answer
  (`Manifest::answer`, `git_guard::Answer`): none yet (pending), `kept`
  (an item `keep` leaves in place, a directory or one too big to check; a
  kept item that went back has no manifest left), or `dismissed` (left set
  aside, never asked about again). `keep::dismiss` writes `dismissed`
  under the record's lock, refused on a kept item; `keep` still takes a
  dismissed item back; a dismiss refused on a kept item still marks its
  Inbox thread done as kept, and a keep or dismiss refused because the
  item no longer exists marks it done as gone. Either answer, wherever it came from (the
  question, `guard keep|dismiss`, the dashboard), then marks the item's
  Inbox thread done (`git_guard::asks::answered`); a failure there is a
  warning (`Kept::inbox`, `Dismissed::inbox`), never a failed answer.
- **The question**: `main` decides once per command whether it asks
  (`commands::guard::asks`: stdin and stderr are terminals, the command
  isn't `run --json`, and it isn't `--in-process`, which the daemon's
  subprocesses pass) and then turns `Ctx::asking` on
  (`git_guard::ask_after`). Each command guard pass (`git_guard::guard`)
  notes the checkouts it covered (`git_guard::noted`: the common dir the
  record holds each bind's base under, or the base recorded absent); a
  verb sent to the daemon notes those of its local instance in this
  process, before the request (so `rm` still finds them) and after it
  (`serve::verbs_client` `note_set_aside`; every local instance for a
  `--all`). Once the command succeeded (in `run`, after the lifecycle and
  every guard pass, when the terminal is free), `commands::guard::ask_noted`
  asks about each pending item of those checkouts, the watch's included,
  oldest first, with `ask::review`: the path, instance and time, the
  findings and what devsandbox did in the fold, then *Did you make this
  change?* with "Keep it: I made this change" (`keep::keep`, no hotkey,
  and input typed ahead during the command is discarded before the first
  question, so no key typed before it shows keeps a change) and "Leave
  it set aside" (`keep::dismiss`, preselected, `l`). A refused keep is a
  warning and the item stays pending; a cancel leaves it and the rest
  pending for the next command. A command that fails asks nothing:
  in-process, its tells left the commands out, so
  `commands::guard::tell_noted` names `guard keep` and `guard dismiss`
  for each pending item instead; a verb sent to the daemon asks only when
  it exits 0 and isn't detached (`verbs_client::asks_after`), its tells
  having named them.
- **The Inbox**: every pass that sets an item aside, a command's
  (`guard_noting`) or the daemon watch's (`watch_pass`), syncs its
  instance's guard threads before it lets go of the record's lock
  (`git_guard::asks::sync` in `guard_core`, through
  `inbox::ops::guard_sync`, into the `inbox.json` beside the record; the
  manifest's `owner` names the acting instance's `instance_id`): one guard
  thread per pending item, oldest first, at most `MAX_PENDING_GUARD` (10)
  per instance and one overflow thread counting the rest; titled `A
  sandbox changed <path>`, its message the item's tell in the asking
  form, then *Did you make this change?*, all shown as plain text. It
  needs the user until answered, and the dashboard's thread pane answers
  it with the question's two choices
  ([inbox tab](../dashboard/inbox-tab.md#thread-actions)), so an item the
  watch set aside no longer waits for the next command on a terminal.
  `keep_at`, `dismiss_at` and the gone path write their thread, then sync
  again (promoting the oldest waiting item), under the same lock. The
  order is always the record's lock, then the Inbox's; no Inbox writer
  takes the record's. No second desktop popup: the watch's notice already
  said it. Failing to write the Inbox is one more tell, never a failed
  pass. Rules: [inbox decisions](../inbox/decisions.md#thread-ownership).
- **Hatches**:
  - `devsandbox guard ls [--json]` (`commands::guard`,
    `git_guard::keep::list`) lists every manifest under `git-guard/`,
    newest first, each with its answer; one it can't read is a warning.
    Local, and refused on a machine.
  - `devsandbox guard dismiss <id>` (`git_guard::keep::dismiss`): the
    question's "Leave it set aside" off a terminal.
  - `devsandbox guard keep <id>` (`git_guard::keep::keep`), under the
    record's lock. A sandbox can still write the set-aside inode after a
    same-filesystem rename (a hardlink, an open fd, a cwd inside a dir), so
    nothing trusts it: the act reads the item once (`fs::content_of`: a
    file up to `MAX_ITEM` through `O_NOFOLLOW`, or a symlink's target) and
    derives both its findings and `Manifest::item_hash` (and
    `item_mode`) from those bytes; `keep` reads it once again, refuses
    when the hash differs, and otherwise writes those verified bytes as a
    new file at the path with the recorded mode, or recreates the symlink
    from its verified target (`nofollow::restore`: dir handles, no-follow,
    `O_EXCL`), never moving the set-aside inode back. The path must be
    empty or hold exactly what the act put back there
    (`Manifest::put_back_hash`), which it then replaces; anything else
    refuses, naming both paths, and nothing is recorded. The checkout then
    holds the findings it listed (`record::Checkout::hold`; a hook or
    other file by the verified bytes' hash, what is held by identity by
    the new file's), and the set-aside dir goes once the write succeeded.
    An item with no hash (a directory, a file over `MAX_ITEM`) is never
    put back: only its findings are held, its set-aside dir stays, and
    the output says to move it back by hand. A removed item has nothing
    to put back: only its findings are held, never the identity of what
    sits at its path now, so a new hook or an identity-held finding of it
    holds nothing. The output names what the record now holds and what it
    couldn't.
  - `git-guard = false` on a sandbox or template, or a `folders` entry
    (over the sandbox's), read from the config at each check
    (`git_guard::binds`, `git_guard::off`; a config that can't be read is
    on): a checkout is skipped when every bind of the acting instance into
    it says off and so does every bind into it of each other instance in
    `state.toml` whose container runs (`git_guard::binders`; when a
    runtime can't list containers, every instance on it counts, as does
    one outside the default runtime in the daemon's own checks; when the state
    can't be read, the checkout is on). The record is still written and
    `host_git` still reads it. `run` warns for each checkout its own
    setting turns off. `sandbox_hash` leaves `git-guard` out, so it's no
    drift.
- The record, its lock, the lookups' cache and the `git-guard/` tree are
  in `key_guard`'s list (`git_guard::guarded`), so no container reaches
  them. `git-hooks/` isn't: each instance's dir there is a per-instance
  bind dir, which other instances' fences refuse (`binds::Fence`).

Limitations: [status.md](../../status.md#instances)
