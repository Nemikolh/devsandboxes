# Worktrees

How devsandbox keeps two instances from ever sharing a working tree: git
worktrees for repeat instances and `folders` entries, the files seeded into
them, and the locks that keep containers from pruning them. Read before
touching worktree creation, branches, `.worktreeinclude`/`worktree-link` or
`rm`'s cleanup.

Code: `src/commands/run/worktree.rs` (`create_worktree`,
`create_new_branch_worktree`, `create_detached_worktree`,
`worktree_start_point`, `fetch_origin`, `fetch_origin_branch`, `git_companion_mount`,
`lock_worktree`, `unlock_worktree`, `copy_worktree_includes`,
`link_shared_files`), `src/commands/run/folders.rs` (`mount_folders`,
`needs_worktree`, `folder_owned`, `folder_directly_mounted`,
`merge_folder_mounts`), `src/commands/run/mod.rs` (`base_in_use`,
`prepare_worktree`, `worktree_branch`, `link_store`, `gc_keeps_worktrees_env`),
`src/commands/rm.rs` (`branch_plan`, `branch_action`, `remove_or_prune`,
`clones_left`), `src/commands/run/clone.rs` (`path`, `ensure`, `refresh`),
`src/serve/fleet/code/repo.rs` (`copy_checkout`), `src/commands/fetch.rs`
(`clone_trees`), `src/serve/fleet/code/fetch.rs` (`clone_back`,
`clone_prefix`).
Config fields: [config-toml-spec](../../../skills/config-toml-spec/SKILL.md).

All host git runs through `host_git`, which refuses repos whose config could
run code, and repos whose git dirs point it elsewhere: a `.git` symlink, a
`gitdir:` file that isn't git's own link of a worktree (the
`worktrees/<name>/gitdir` back-pointer must name the checkout), a
`commondir` outside such an admin dir, or a symlink in the git dirs. A
worktree made here is git's own link, so it passes. It also runs no filter
driver, the user's global ones (git-lfs) included: a worktree's files are
the blobs as committed, so LFS files are pointers until `git lfs pull` in
the sandbox. See [mounts and state](mounts-and-state.md#host-git). The
user's own git on the shared `.git` is covered, best effort, by the
[git guard](mounts-and-state.md#git-guard), which checks each bound
worktree's `.git` and the common dir's `worktrees/<n>` admin dirs.

## When an instance gets a worktree

`base_in_use`: the sandbox's base folder is already mounted directly by
another instance (its `folder`, or a `folders` entry without a worktree), any
sandbox, any config root; running or stopped, since a stopped one can start
anytime. It matches the mounted source, not `base_folder`: a worktree
instance carries the base's `base_folder` but has its own tree, so it must
not keep the base checkout reserved after its direct-mount instance is
removed. The first instance mounts the base checkout; the
next ones get `<config dir>/.worktrees/<instance_id>/` (an absolute path:
`git -C <base>` would resolve a relative one under the base repo; keyed by
id, so a renamed instance keeps its dir and a new one reusing the freed name
doesn't collide). A dispatcher's child
always gets a worktree: an unattended agent never works in the user's
checkout.

The worktree's `.git` file points at `<base>/.git/worktrees/<id>` by absolute
host path, so the base repo's whole `.git` is bind-mounted read-write at the
identical path (`git_companion_mount`); commits land in the shared object
store.

## Clones

`checkout = "clone"` (on the sandbox for its `folder`, or on a `folders`
entry, which wins for it) keeps the checkout's `.git` out of the sandbox
([why](decisions.md#a-clone-per-checkout)): the instance binds a clone
devsandbox keeps at `<config dir>/.worktrees/<basename>-<hash8>.clone/<basename>`
(`commands::run::clone::path`: the hash of the canonical checkout path;
the basename kept, so `workspaceFolder`'s default is a bind's), never the
checkout. `Instance.base_folder` and `folder` (a `folders` record's
`base`) name the clone, so what reads them (`base_in_use`, `folder_owned`,
`binds::Fence`, the git guard, the hooks bind, `rm`) takes the clone for
the instance's base and a clone instance never reserves the checkout;
`Instance.checkout` (`FolderMount.checkout`) names the checkout it was
seeded from. `${localWorkspaceFolder}` stays the configured `folder`, the
checkout; the fence refuses a bind covering a checkout the instance
clones or reaching into its `.git`
([mounts and state](mounts-and-state.md#what-no-bind-may-reach)). A
sandbox on a clone owns no checkout (`folder_owned` skips it).

- **Seed** (`clone::ensure_at`: in `run` and `materialize`, so `rebuild`
  too, for the `folder`; in `materialize` for a `folders` entry; each
  once the fence passed the checkout and the clone's path): when the
  clone has no `.git`, the git
  guard records the checkout, its remotes are recorded
  (`remotes::recorded`), then `serve::fleet::code::repo::copy_checkout`
  makes the copy as a placement seeds a worker's: `wip::snapshot` of the
  checkout onto a transient ref (tracked changes and untracked
  non-ignored files), one bundle of `--branches --tags` and that ref,
  then in a temp dir beside the clone (`.seeding-<pid>`) `git init`, a
  fetch of every branch, tag and the snapshot from the bundle, the
  checked-out branch (or the detached `HEAD`) checked out and the
  snapshot applied as uncommitted changes (`wip::apply_wip`); once its
  remotes, `origin`'s pin and fence record (below) are in place, the dir
  is renamed into place, so a clone found there is complete. The bundle carries every object, so the clone
  shares no file with the checkout. Host git on the checkout is
  `host_git`, with the three classes the record passes (a recorded
  `alias.*` seeds, an include refuses); on the new dir `host_git_new`,
  then `host_git`. Ignored files don't travel. A failed seed leaves no
  clone: the temp dir goes.
- **Remotes**: the checkout's recorded remotes (`State::folder_remotes`),
  `origin` at the checkout's URL when `git_guard::origin_trusted` passes
  it with the checkout's recorded fence, else the recorded one; the
  checkout's remotes record becomes the clone's (`remotes::share`), so
  its GitHub fence is the checkout's. The clone's git guard record, which
  holds the URLs it was seeded with, is taken after the seed
  (`git_guard::record_clone`), dropping one an earlier clone there left
  when this seed's own rename put the clone in place; a seed that lost the
  race to another `run`'s keeps that run's record.
  A seed replaces all three, as the first time again.
- **Reuse**: a later `run` or `rebuild` finds the clone's `.git` and
  binds the clone as it is, never seeded over; a dir there without `.git`
  refuses. The clone stays until the user deletes it: `rm` of the last
  instance binding it warns that it stays, naming its path. A clone
  deleted is seeded again by the next `run` or `rebuild`.
- **Switching** (`clone::switch`, `clone::apply`): `checkout` is hashed,
  so a change is drift, and an instance keeps its bind or clone until
  `rebuild`. For the `folder`, `rebuild` compares the sandbox's resolved
  `checkout` with `Instance.checkout` before removing the container: a
  switch to `"clone"` runs the git guard on the instance's binds (no
  instance binds the checkout after it, so nothing would guard it
  again), checks the clone's path against the fence, seeds or reuses the
  clone (`clone::ensure_at`: the checkout's record is the one from its
  first `run`, as the seed's `record` keeps any record there) and records
  the clone as `folder` and `base_folder`, the checkout as
  `Instance.checkout`; a switch back records the checkout as both and
  `checkout` as none, and warns that the clone stays, naming its path,
  and that `devsandbox fetch` reaches its work from an instance on the
  clone. The record is written before `materialize`, so it names what
  the new container binds even when the build fails. Refused before the
  container goes: a worktree instance (its branch lives in the base the
  switch changes; `rm` and `run` again), and a switch whose new base
  another instance binds directly (`folders::direct_binder`: only `run`
  makes the worktree it would need). A `folders` entry switches at any
  `rebuild`, being resolved from the config there.
- **Your newer commits** (`clone::refresh`): `run` (before the
  worktree, for the `folder`; in `materialize` for a `folders` entry)
  and `rebuild` (before `materialize`, when the clone is there) fetch
  the checkout's branches into the clone's `refs/remotes/checkout/*`:
  `host_git` on the clone runs `git fetch --prune --no-tags
  --no-write-fetch-head --no-recurse-submodules
  --upload-pack=git-upload-pack <checkout> +refs/heads/*:refs/remotes/checkout/*`,
  once `check_repo` passed the checkout with its record's classes
  ([why](decisions.md#a-clone-per-checkout)). The clone's own branches
  and tags stay; a branch gone from the checkout leaves
  `refs/remotes/checkout/`; `FETCH_HEAD` is left alone (nor does the
  seed write it), so origin's fetch before a worktree still runs. A
  failed fetch warns and the build goes on. `start` doesn't fetch.
- **Worktrees of the clone**: a repeat instance or a dispatcher's child
  on a clone takes a worktree of the clone as one on a checkout takes a
  worktree of it (*When an instance gets a worktree*, *Branches*: the
  start point is origin's, the clone's pinned `origin`, never
  `checkout/<branch>` unless `run --base` or `worktree-base` names it),
  its companion mount the clone's `.git`; a `folders` clone that needs a
  worktree (*folders worktrees*) takes a detached one of the clone. `rm`
  removes the worktree and keeps the clone. Nothing binds the checkout.
- **Its work back** (`devsandbox fetch <instance>`, `commands::fetch`):
  for each clone the instance binds (`clone_trees`: the `folder`, a
  worktree instance's worktree of the clone, and each `folders` record
  with a `checkout`, its worktree if it has one), `code::fetch::clone_back`
  lands its branch and WIP in that folder's checkout as a placement's
  fetch-back lands them ([fleet](../daemon/fleet.md#moving-code)):
  `wip::snapshot` of the tree onto `refs/devsandbox/wip/<instance_id>`
  in the clone (the previous commit kept when nothing changed), a
  bundle of `refs/heads/<branch>` and that ref `--not` the checkout's
  `repo::tips` into a temp file in the checkout's git dir, then
  `fetch::land_refs`: the objects unbundled (no ref, no `FETCH_HEAD`
  written) and only `refs/devsandbox/clone/<instance>/heads/<branch>`
  and `refs/devsandbox/clone/<instance>/wip` set, each checked to be a
  commit there (`fetch::clone_prefix`; `clone` is refused as a machine
  name). The branch is a worktree instance's recorded one, else the
  tree's `HEAD`'s, checked by `repo::check_branch`; a detached tree (a
  `folders` worktree is one) lands its WIP only, its commits under it.
  `host_git` on the clone passes its three classes and neutralizes them
  (hooks and fsmonitor off, filter drivers passed through) and refuses
  the rest, pointers and alternates included; on the checkout it runs
  with the record's classes. Your branches, index, `HEAD`, working tree
  and stash never change. A clone that fails is named and the others
  still land. An instance binding its checkout is refused: its work is
  there already. A bare name is this host's instance when
  `resolve_instance` matches one, else a placement's; `@/<instance>` is
  always this host's.
- **Tells**: `run` and `rebuild` note each clone the instance works on,
  with the checkout, the clone's path, and that its work comes back by a
  push upstream or `devsandbox fetch <instance>`.

## Branches

`worktree_branch`: `run --branch`, else `worktree-branch`, else
`sandbox/${instance}`, `${…}` substituted. A dispatcher's `--branch` is
validated and used verbatim: it comes from a container, and substitution
would expand `${localEnv:…}` from the host's environment.

`create_worktree` picks the source:

- local `refs/heads/<branch>` exists → checked out as is (refused with the
  owning path/instance if it's checked out elsewhere);
- only `origin/<branch>` → a local branch tracking it (an explicit branch
  name triggers a one-branch fetch first; a generated name like
  `sandbox/${instance}` is new by construction and skips it);
- neither → new branch, `--no-track` (from `origin/<default>` it would
  otherwise get that as upstream, aiming a bare `git push` at main), from
  the start point. A local branch wins over the remote one: it may hold
  unpushed work.

Start point (`worktree_start_point`): `run --base` / `worktree-base` →
`origin/HEAD` → `origin/main` → `origin/master` → `HEAD`; never the base
checkout's branch, which another agent may be using. A fetch of origin's
branches runs first unless `FETCH_HEAD` is under 2 minutes old; failure,
or an origin URL the git guard doesn't trust, only warns and the
last-fetched refs decide. Git records no fetch time, so `FETCH_HEAD`'s
mtime stands in (a future one, from clock skew, counts as fresh); an
existing local branch needs no start point, so no fetch either. Both fetches (this one and the one-branch fetch)
go through `fetch_trusted_origin` (see
[mounts and state](mounts-and-state.md#trusted-origin)). No `origin` → the
explicit ref if any, else `HEAD`, with no fetch. `origin/HEAD` is unset for a
repo that added the remote after `git init`; `remote set-head` would write
to the base repo, so it isn't used. An unborn start or empty result is an
error: `worktree add -b` on an unborn `HEAD` infers `--orphan` and exits 0
with an empty worktree, which would reach the container as an empty bind
mount.

`Instance.branch_created` records whether `run` made the branch; `rm` only
considers deleting branches it made (see [lifecycle](lifecycle.md#rm)).

## folders worktrees

Each `folders` entry (extra VS Code roots) has a `worktree` mode:

- `never`: bind the host dir.
- `always`: detached worktree (must be a repo root).
- `auto` (default): worktree only if the folder is a repo root (`.git`
  directory) and either the instance is a dispatcher child, the folder is
  *owned* (some sandbox of this config has it as `folder`, or any instance
  in state has it as `base_folder`), or another instance mounts it directly.
  Otherwise this instance takes the live dir.

Folder worktrees are detached at the base's `HEAD` (no branch: nothing to
delete, no "already checked out" clash), at
`.worktrees/<instance_id>.folders/<basename>-<hash8>`, each with its own
companion `.git` mount. `Instance.folders` records every entry as mounted. A
rebuild reuses a prior record that fits the current mode (recreating a
worktree that vanished); records whose entry was dropped are kept so `rm`
still cleans them.

## .worktreeinclude and worktree-link

Both run in `materialize` after `initializeCommand` (so files it generates
get adopted, and `folders` repos it clones exist) and before the container
(so lifecycle commands see them), on `run` and every `rebuild`, for the
primary repo only. Copies run on rebuild too, so adding a pattern and
rebuilding, the fix the resulting drift points at, delivers the file; the
copy never overwrites, so edits in the worktree survive.

- **Copy** (`copy_worktree_includes`, worktree instances): gitignored,
  untracked files (a checkout has none, so `.env` and friends would be
  missing) matching the base repo's `.worktreeinclude` plus the
  sandbox's `worktree-include` patterns (applied after, so they can negate)
  are copied from the base into the worktree. Git does the matching
  (`ls-files --others --ignored --exclude-from`, then `check-ignore`:
  `ls-files` given only these exclude sources ignores `.gitignore`, so
  negation behaves as written, and `check-ignore` drops anything not
  gitignored while keeping files under an ignored directory).
  Never overwrites. Best effort: problems warn. Both trees are
  container-writable, so on unix every path component below the two roots
  is opened without following symlinks (`copy_include_paths`,
  `nofollow::copy_entry`): a file behind a symlinked directory on either
  side is skipped with a warning; a leaf symlink is recreated as a symlink;
  the source is opened non-blocking, so a fifo swapped in after the stat
  can't hang it.
- **Link** (`link_shared_files`, every instance): each `worktree-link` entry
  (repo-relative, gitignored since a symlink over a tracked or untracked
  path would show in `git status`; `*`/`?` per segment, no `**`, no
  `..`/`.git`; a glob lists only the directories it names, never a
  recursive walk, and also matches what is only in the store)
  lives once in `<config dir>/shared-files/<basename>-<hash8>/` (one store
  per base repo, shared by every sandbox on it: the base checkout holds a
  single link per path, so two sandboxes on one folder must share the copy
  it points at; the hash keeps two same-named repos apart). The first sighting moves the
  base's real file into the store; the base and each worktree get an absolute
  symlink; the store is mounted at its host path so links resolve in the
  container (a directory mount, so it works on Apple `container`). Links run
  before copies, so a path in both ends up linked. Only an invalid entry fails
  `run`, and every entry is validated before anything is moved, so none is
  half adopted; everything else warns. A link into a sibling store (an
  older one-store-per-sandbox layout) is reported with how to move it by
  hand, never rewritten: an automatic move broke every instance it didn't
  relink in the same run.

`rm` and a rolled-back `run` leave the store alone.

Under a worker policy (a config placed on this host,
[fleet](../daemon/fleet.md#worker-policy)) neither runs: `materialize`
prints one warning (`worker_skip_warning`) and makes and mounts no store.
Both move, copy and link files through the store and the worktree, which a
container can write, so a symlink planted there would lead them anywhere on
the host; a placed repo's gitignored files stay on its home host anyway.

## Locking

A container sees the base's whole `.git` but none of the other checkouts, so
from inside every other worktree looks missing and `git worktree prune` (or
`git gc`) would delete their records.

- `lock_worktree`: `git worktree lock --reason …` on every devsandbox
  worktree, at creation and again on every `run`/`start`/`rebuild` (no-op
  once locked; best effort). A missing admin dir is reported, not repaired.
- `gc_keeps_worktrees_env`: containers get `gc.worktreePruneExpire=never`
  via `GIT_CONFIG_COUNT` env, covering worktrees devsandbox didn't make
  against `gc`; it lands after every other layer that sets git's
  command-scope env, extends a count already set, and leaves an unparsable
  one alone (git rejects it anyway).
- `unlock_worktree` runs before removing or re-adding one: `worktree
  remove` refuses a locked worktree, `prune` skips its record, and `add`
  won't reuse a locked missing path. With the checkout gone its `.git`
  pointer can't be read, so git is asked anyway.

## Removal

`rm` removes `folders` worktrees, then the primary worktree
(`remove_or_prune`: already-gone ones are pruned so a retried `rm` gets
past them), then the branch it decided on. Without `--force` a dirty worktree
is refused before anything is torn down. Copied and linked files are
gitignored, so they never make a worktree dirty.

Limitations: [status.md](../../status.md#instances)
