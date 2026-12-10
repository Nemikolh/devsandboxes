# Git guard

Status: step 1 in progress, what's built in [status](../../status.md#in-progress)
(*Rollout*). Split from
[credentials](credentials.md); best effort by design.

The first instance binds your checkout read-write, `.git` included, and
repeat instances and dispatcher children share that `.git`
([worktrees](../../architecture/instances/worktrees.md)), so code in the
sandbox can plant what your own git runs as you on the host, or point it
at another repo. devsandbox's own host git is hardened against that
(`commands::run::git::host_git`, [Host git](../../architecture/instances/decisions.md#host-git));
yours isn't.

## Goal

- **The guard, best effort**: the paths listed in *Checks* are set aside
  (or, for a `core.hooksPath`, moved into the sandbox's own git config;
  hook files the sandbox writes never reach your checkout) moments after
  a sandbox writes them while the daemon runs; with it down, and off
  unix, at the next devsandbox command; a nested git dir (8, 9) at the
  next devsandbox command or index change. A newly found path is one
  more check. Nothing here makes a live bind safe.
- **Opt-in clones** (`checkout = "clone"`): the only full protection, and
  the default meant to flip to it.
- Escape hatches: `guard keep`, `git-guard = false`, the record of what
  was there first.

## The guard

### Checks

Each path tested against your plain `git status`, `diff`, `log`,
`fetch`, `pull` and `push` (git 2.56.1).

The *checked git dirs* are the common dir, each linked worktree's admin
dir and each submodule's git dir. The root `.git` is resolved as
`git_dirs` resolves it (a dir; a linked worktree's gitfile naming
`<common>/worktrees/<n>`, whose `commondir` names the common dir), plus
what the record holds: a `--separate-git-dir` gitfile's target is the
git dir and the common dir (a main git dir, which 1 refuses a
`commondir` in). A *checked config* is one of theirs or a file one
includes.

1. What `host_git` refuses (`commands::run::git::check_repo`, turned
   into a findings form `host_git` makes its error: one definition of
   dangerous), in every checked git dir; a `core.hooksPath` the record
   doesn't hold moves into the instance's git config (*Hooks*), not set
   aside.
2. Each file in a checked git dir's `hooks/` the record doesn't hold, but
   `*.sample`. The sandbox writes its hooks into its own dir bound over
   that `hooks/` (*Hooks*), so a file here is one you added on the host
   since the first run, or one written around the bind (`.git` renamed
   and rebuilt, a submodule git dir made after create): set aside, or,
   in a git dir with no bind yet, moved into the instance's hooks dir
   for it. A `hooks` symlink the record holds (a shared hooks dir) is
   yours: 2 doesn't follow it.
3. Each `worktrees/<n>/`: a plain dir whose `commondir` names the common
   dir, its files checked as `check_dirs` checks an admin dir
   (`symlinks`, `config.worktree`); when its `gitdir` resolves on
   the host, that is a worktree's `.git` gitfile naming the admin dir back
   (`git_dirs`' `resolves_to` checks, lifted to
   `commands::run::git::resolves_to`; the `commondir` check alone passes a
   `gitdir` naming a planted `sub/.git`). One that doesn't
   resolve is a worktree made in the container (`git worktree add` under
   `/workspaces/<name>`, an agent's `.claude/worktrees/`): your git only
   lists or prunes it, and 5 skips it; the pass decides once and 5 takes
   its answer, so a path planted after it is tested at the next pass.
   And each bound worktree's own `.git` (repeat instances' and dispatcher
   children's under `.worktrees/`, `lstat`): a gitfile naming its admin
   dir under the common dir's `worktrees/`.
4. Each submodule git dir under `modules/` and `worktrees/<n>/modules/`
   (walked: names may hold `/` and nest), in 1 and 2, `core.worktree`
   accepted when it names that submodule's path back.
5. Each gitlink (mode `160000`) of every index (the checkout's, each
   linked worktree's at the `gitdir` 3 found on the host, each accepted
   submodule git dir's; *The index read*): its `<path>/.git` (`lstat`, a
   symlinked parent counting as absent) is absent or a gitfile naming the
   matching `modules/` git dir, whose `core.worktree` names that path
   back.
6. Every URL value of a checked config is recorded or a *passing repo's*:
   a GitHub repo of the instance's fence (as `credentials::fence::normalize`
   matches) or of a fenced or recorded repo's fork network (its `source`,
   `GET /repos/{owner}/{repo}` through the fence's lookup with the
   instance's credential or anonymously, cached by URL; no answer is a
   finding). The values: `remote.*.url`, `pushurl`; `submodule.*.url` and
   a submodule git dir's `remote.origin.url` (`.gitmodules` vouches for
   nothing: the sandbox commits it); `lfs.url`, `lfs.pushurl`, matched
   as a passing repo's URL with `.git` optional and `/info/lfs` appended
   (`lfs.<url>.access` and `locksverify` are settings); `branch.*.remote`,
   `branch.*.pushRemote`, `remote.pushDefault` unless a configured
   remote's name or `.`; and the name of a remote whose URL list is empty
   (no `url`, or emptied by a `url =` reset), which git fetches from by
   that name. Also findings unless recorded:
   `remote.*.mirror` true (it deleted every upstream branch the checkout
   lacked), `push.default` `upstream` or `tracking` (a rewritten
   `branch.*.merge` then picks the branch pushed), legacy `remotes/<name>`
   and `branches/<name>` files.
7. Each file a checked config includes (`include.path`,
   `includeIf.*.path`, every condition taken as met, relative to the
   includer, to git's depth of 10) under a bound path, in 1 and 6; one
   under the work tree or a checked git dir (a tracked `.gitconfig`) is
   recorded by hash, a different hash or a file that isn't regular a
   finding. A file outside every bound path (your `~/.gitconfig-work`)
   no sandbox writes: left alone.
8. A `.git` entry, or a `HEAD` beside `objects` and `refs` (any entry
   type) or beside a `commondir`, in any ancestor dir of the index's
   paths (a few `lstat`s per dir, no walk), but the root's `.git` and a
   gitlink's accepted by 5: any git started at or below it reads it
   (`crates/.git` above `crates/foo/` included, a bare git dir by plain
   dirs or symlinks).
9. A bound root that isn't a repo's root (a `folder` or `folders` entry
   inside your repo, `repo::probe` finding no `.git` there): a `.git`, or
   a `HEAD` as 8 says, at that root (a sandbox's `git init` of the bound
   root); and,
   when git's own upward search from the root on the host finds an
   enclosing repo, 8 over that repo's index paths under the root.

`host_git`'s check doesn't take 3, 4, 8 and 9 (its `-c` reaches the
gits it runs) and keeps refusing includes.

### The index read

5, 8 and 9 never depend on `host_git` accepting the config:
`host_git_index` (new, beside `host_git_bare`, `-C` or `--git-dir`)
takes `host_git`'s pointer checks (`git_dirs`, and `check_dirs` but its
key refusal) with what the record holds passing them (a
`--separate-git-dir` gitfile, `clone --shared` alternates, a symlink
such as a linked `hooks` dir), since it reads only the index and the
config, and `host_git`'s argv plus `GIT_NO_LAZY_FETCH=1`. It runs only
`ls-files --sparse --stage -z` (git 2.35 and later; an older git without
`--sparse`), after 1-4 and 7 passed for that dir, under a timeout, so a
sparse index is never expanded (a sparse-directory entry naming a
missing tree makes an expanding read die): its sparse-directory entries
(mode `040000`) are dirs 8 checks like any. No key runs a command there
(tested on git 2.56.1; without the variable, a promisor remote's
`core.sshCommand` ran). A FIFO include hangs git: 7 finds it
first, the timeout bounds it. `safe_env` gains the variable for every
`host_git` (git 2.44 and later), and `refusal` refuses
`extensions.partialclone` as it refuses `remote.*.promisor`, for older
gits.

A read that fails, or that `host_git_index` refuses, sets that index
aside (none put back) and is told: your git then shows every file
deleted and untracked and runs nothing in a gitlink; `git reset`
rebuilds it from `HEAD` (what was staged lost, kept in the set-aside
copy), or `guard keep <id>` puts it back.

### Hooks

Hooks the sandbox sets, whoever writes them (husky, pre-commit, lefthook,
simple-git-hooks, git-lfs or anything else), keep running in the sandbox
and never in your host git: hook files never reach your checkout, and a
`core.hooksPath` leaves it for the instance's own git config. The bind
and the include below are in every instance that binds a checkout,
whatever `git-guard` says, so turning the guard on needs no rebuild.

- **Hook files**: per git dir the container sees, a dir under
  `<data-dir>/devsandbox/git-hooks/<instance>/`, made at `run`, gone at
  `rm` (`Instance.bind_dirs`), seeded when made with the hooks the
  record holds (copied by hash, never through a symlink), and bound
  read-write over that git dir's `hooks/` in the container: the bound
  checkout's `.git/hooks` (a repeat instance's or dispatcher child's: the
  common dir's, at its host path, whose hooks its linked worktree runs)
  and each submodule git dir's. No host git reads it, and your
  `.git/hooks` is no longer writable from the sandbox: git writes hook
  files inside `hooks/`, never renames over it, and a rename of or over
  the mount point fails (`EBUSY`); renaming `.git` itself takes the bind
  along, and the rebuilt `.git` is a swap *Acts* undoes, its hooks a
  check 2 finding. `pre-commit install` (`git config
  core.hooksPath` empty unless husky set one), `lefthook install` and
  `git lfs update --force` write into the bound dir (tested on docker, git
  2.47.3).
- A missing `hooks/` is made before create, as your user (`openat`, as
  *Acts* moves), never by the runtime: rootful docker makes a missing
  mount point root-owned in your `.git`. A `hooks` symlink the record
  holds gets the bind where it points, as the runtime resolves a mount
  point inside the container. A submodule git dir made after create has
  no bind until the next create: check 2 moves its hook files into the
  instance's dir for it, which that create binds.
- A runtime that can't bind inside a bound dir (Apple `container`,
  unverified) binds the instance's dir read-write at
  `/run/devsandbox/git-hooks/<n>/hooks` instead, `core.hooksPath` naming
  it in the include below: lefthook and git-lfs work there, and
  `pre-commit install` refuses, as it does under any `core.hooksPath`.
- **`core.hooksPath`** (check 1): the instance's `git-hooks/<instance>/`
  `config` and `<n>.config` files are bound read-only at
  `/run/devsandbox/git-hooks/`, and at create, as root over exec,
  `/etc/gitconfig` gains `[include] path =
  /run/devsandbox/git-hooks/config`, as `git::SYSTEM_SCRIPT` includes
  `/etc/gitconfig.d/devsandbox`
  ([git](../../architecture/credentials/git.md#the-system-copy)). The
  container's env isn't used: it's fixed at create, and tools that clear
  it would miss it.
- `config` holds, per git dir whose `core.hooksPath` moved,
  `[includeIf "gitdir:<its path in the container>"] path = <n>.config`,
  no trailing `/`; for a common dir, then a second entry,
  `gitdir:<common>/worktrees/` (git matches all under it), with the same
  file, as a linked worktree (a repeat instance, an agent's worktree)
  takes the common dir's `core.hooksPath`; a linked worktree's own (its
  `config.worktree`'s) comes after both and wins. `<n>.config` holds the
  value the sandbox set (a relative one resolves where hooks run, as git
  resolves it). Tested on git 2.56.1: husky's `.husky/_` hook ran in the
  checkout and a linked worktree, a second worktree ran its own, your
  host git none. A manager's later write moves the same way, replacing
  the old; an unset in the sandbox (`git config --unset core.hooksPath`)
  finds none in the repo's config, so the moved value stays until `rm`.
- System scope ranks below the repo's own config, which no longer sets
  it, and below the container user's `~/.gitconfig`. A git that doesn't
  read `/etc/gitconfig` (nix, conda, `GIT_CONFIG_NOSYSTEM`), or an image
  whose `/etc` isn't writable (a warning at create), runs no moved
  `core.hooksPath` in the sandbox; hook files in the bound dir still run,
  and your host is unaffected either way.
- What the record holds (hooks and a `core.hooksPath` you had before the
  first `run`, git-lfs's included) stays. One you add on the host later
  is set aside or moved too, as the guard can't tell your writes from
  the sandbox's: `guard keep <id>` puts it back. So a checkout first
  given LFS in the sandbox pushes no LFS objects from the host until `git
  lfs install` there and `guard keep`; a hook manager's hooks on the
  host are likewise yours to install there.

### Record

What the checks find at the folder's first `run`, binding the checkout
or seeding its clone (in clone mode no sandbox ever writes the checkout,
so all of it is yours): your hooks by hash and a `hooks` symlink by
target, `core.hooksPath`, URLs and remote values, an `lfs` filter,
`.gitmodules` URLs resolved as `git submodule init` resolves them,
linked worktrees' `gitdir`s, a `--separate-git-dir` gitfile, `clone
--shared` alternates, a gitlink's embedded git dir (checked as a
submodule's), included files by hash, 8's and 9's nested `.git`s and
bare git dirs by path (a tracked fixture, `testdata/repos/a.git/`: kept
whatever it later holds), and what `guard keep` adds. A recorded item
that later differs is put back; one that's gone (`git remote remove`,
`pre-commit uninstall`) leaves the record, as a removal is never a
finding; a 6 value may change to any value 6 passes (`git branch -u
upstream/main`, `gh repo fork --remote`).

`host_git`'s check lets through what the record holds or the guard
passes in three classes only: (a) what its argv neutralizes (hooks and
`core.hooksPath` under `SAFE_ARGS`, `core.fsmonitor=false`,
`filter_args` extended to the record's filter names); (b) keys none of
`host_git`'s commands read: `alias.*`, `core.editor`, `sequence.editor`,
`commit.gpgsign`, `tag.gpgsign`, `user.signingkey`, `gpg.*`,
`diff.<driver>.*`, `merge.<driver>.*` (tested on git 2.56.1);
not `core.sshCommand`, which `fetch_trusted_origin` reads over an ssh
URL; (c) 6's values. Every other key, an `ext::` URL and includes it
refuses whatever the record holds, and the record never relaxes
`host_git`'s pointer checks (only `host_git_index`'s): never weaker than
today. In `<data-dir>/devsandbox/git-guard.toml` by canonical common
dir; each checked file's last good copy under `git-guard/<checkout>/last/`,
set-aside items under `git-guard/<checkout>/<id>/`; all in
`key_guard`'s list.

### When

On file events, debounced, under each running instance's bound `.git`,
the dirs the checks read, each bound worktree's `.git`, each gitlink path
and each bound root (inotify; kqueue on macOS, also per file read); when
a watch arms; in `run` (before create, after the lifecycle commands),
`start` (before the container starts), `stop` and `rm` (after it
stops). 8 and 9's enclosing-repo part only at those commands and when
an index changes: a watch per tracked dir would exhaust inotify. A bound
checkout holds the daemon (`serve::host::expects_host`); with the daemon
down, and off unix where there's none, only those commands check.
`folders` checkouts the same; a clone only 1, setting aside only what
`host_git` can't neutralize or skip (classes (a) to (c) pass with no
record): your git never reads a clone.

### Acts

A finding the record doesn't hold moves to `git-guard/<checkout>/<id>/`,
never deleted, and its last good copy comes back (a config file, an
included file under a checked git dir, a worktree's `commondir`, a bound
worktree's `.git` gitfile); what had none (a config file new since the
record, a main git dir's `commondir`, alternates, a legacy remote file,
a symlink, a gitlink's `.git`, a nested `.git` or bare `HEAD`, an index
that fails its read) leaves nothing. An included file under the work tree
whose hash changed (a tracked `.gitconfig` a pull rewrote) is never
written: the include entry naming it is set aside from its config, so
your git stops reading it until `guard keep`, and the tree stays clean.
A swapped root `.git` is set aside and the git dir the watch holds open
put back. Moves and put-backs go through directory handles that never
follow a symlink (`openat`, `O_NOFOLLOW`), under the bound paths only.

### Tells

A desktop notice (`devsbd::desktop`: fast, but skipped headless and
rate-limited), the output of `run`, `start`, `stop` and `rm`, and
`devsandbox guard ls`, each with the id, instance, path, time and every
finding (a config's `key = value`, a hook's name, a pointer's path). A
moved `core.hooksPath` is told once per git dir: its hooks run in the
sandbox, not in your host git, `guard keep <id>` to put them back in
your checkout.

### Hatches

- `devsandbox guard keep <id>` on the host records the findings that id
  listed and puts back only those. Needed once for a key, hook or remote
  you add on the host, a remote outside the fence's networks (or
  `access.github.repos` names it) and a submodule upstream adds.
- `refusal`'s allowlist grows by harmless keys gh, git and editors
  write: `remote.<name>.gh-resolved`, `remote.<name>.github-pr-remote`,
  `branch.<name>.gh-merge-base`, `remote.pushDefault` (bound by 6),
  `core.sparseCheckout`, `core.sparseCheckoutCone`, `index.sparse`,
  `submodule.<name>.branch`, `maintenance.auto`, `maintenance.strategy`.
- `git-guard = false`, on a sandbox or template (`extends` passes it on)
  or a `folders` entry, as `checkout` is, turns the guard off for the
  checkouts it binds (the record still kept for `host_git`), with a
  warning at `run`; off only when every running binder of a checkout
  says off. Read at each check, like `access`, so no rebuild.

### Accepted as open

Besides paths not found yet:

- the window before undoing (the debounce; the next devsandbox command
  with the daemon down, off unix and for 8 and 9), and a harmless write
  to a config file in a finding's window, set aside with it;
- code you run from the work tree: hooks behind a `core.hooksPath` or a
  `hooks` symlink you had before the first `run` that lead into it (the
  sandbox writes what they run), tracked hooks, `.envrc`, editor
  settings, build scripts;
- a `.git` or bare git dir under no tracked path (`node_modules/x/.git`):
  only a git started there reads it, and finding it means walking the
  whole tree; likewise one recorded at the first run;
- a rewritten `branch.*.merge`: your `git push` pushes or refuses another
  branch of the same repo; a push to another repo of the fork network 6
  passes, public when the network is;
- a driver your global config defines, picked by a sandbox-written
  `.gitattributes` or `info/attributes` (a `textconv` on `git diff`);
- `.lfsconfig`, tracked so never set aside: its `lfs.pushurl` or
  `remote.*.lfspushurl` makes your `git lfs push` (and a recorded
  git-lfs `pre-push` hook) upload the checkout's LFS objects to the
  endpoint it names (git-lfs 3.6.1 ignores its keys that run code);
- `.gitmodules`: `git submodule update --init` fetches a URL the sandbox
  committed there before the guard sees it in your config (`update =
  !command` is taken only from your config);
- data a sandbox writes in `.git` (`info/exclude`, refs, `shallow`,
  `FETCH_HEAD`, the index) and the sequencer's todo, whose `exec` lines
  run only on your `git rebase --continue` or `cherry-pick --continue`,
  after `git status` showed them.

## Opt-in clones

`checkout = "clone"` on a sandbox or a `folders` entry keeps your
checkout's `.git` out of the sandbox altogether:

- It binds a clone devsandbox keeps under the config root's
  `.worktrees/`, seeded at that folder's first `run` from your checkout:
  the branch checked out with its uncommitted work, as a placement seeds
  a worker's copy (`serve::fleet::code`), every other branch and tag and
  the recorded remotes; a full copy, no hardlinks (a hardlinked object
  is a file the container could rewrite). The seed (`code::offer`,
  `repo::probe`) and the fetch-back (`fetch::land`) run `host_git` on
  your checkout within *Record*'s three classes, so a checkout setting
  `alias.*`, signing keys or bun's `diff.lockb.textconv` clones as it
  binds, while one with an include is refused, as today; `origin` pinned
  as today (`commands::run::origin::fetch_trusted_origin`). Repeat
  instances and dispatcher children get worktrees of the clone.
- **Your newer commits reach it** at each `run`: `host_git` fetches your
  checkout's branches into the clone's `refs/remotes/checkout/*`.
- **Its work comes back** by a push upstream, or by `devsandbox fetch
  <instance>`, which gains the local case and `folders` entries: for each
  clone the instance binds, its branch and a WIP snapshot land in that
  folder's checkout as a placement's fetch-back lands them
  (`fetch::land`, [fleet](../../architecture/daemon/fleet.md#moving-code)),
  at `refs/devsandbox/clone/<instance>/heads/<branch>` and
  `refs/devsandbox/clone/<instance>/wip`, `clone` refused as a machine
  name as `wip` and `root` are (`fetch::hidden_prefix`).
- **Switching `checkout`** is drift (`commands::drift_decision`): an
  instance keeps its bind or clone until `devsandbox rebuild`, which
  seeds the clone on a switch to `"clone"`, and on a switch back binds
  your checkout again and leaves the clone (*Open questions*).

## Ideas weighed

| idea | verdict |
|---|---|
| read-only binds of `.git/config` (and `config.worktree`) over the read-write checkout | fails: git writes its config by renaming a lock file over it, and a bind's mount point can't be renamed over (`EBUSY`; docker, git 2.39.5: `git push -u` dropped its tracking config, `git config --local` exited 4) |
| the instance's own dir bound read-write over `.git/hooks` | chosen: git and every hook manager write hook files inside `hooks/` and never rename over it, so the bind holds where a config bind can't; the sandbox's hooks keep working and your `.git/hooks` stays yours. A read-only bind there fails: lefthook and `git lfs update` write into it |
| hook files moved to a read-only instance dir behind a system-scope `core.hooksPath` | no: `pre-commit install` refuses any `core.hooksPath` ("Cowardly refusing"), lefthook and `git lfs update --force` fail writing the dir, and an entry keyed on the common dir ran no hook in linked worktrees |
| a warning alone when `.git` gains an entry that can run commands, or a remote URL naming another repo | no: your next `git status` or `git fetch` acts on it before you read the warning |
| a guard proven complete | no: each review found one more path into your git; the guard closes those listed, and clones are the full protection |
| refusing the next `run` or `start` on a planted key, as `host_git` does | no: the sandbox stays broken until a hand fix; setting it aside keeps both sides working |
| `checkout = "clone"` the default, `"bind"` the opt-out | later, the stated direction: it changes how everyone edits (work comes back by `devsandbox fetch`); the guard covers the bind meanwhile |
| the guard on the daemon's host poll (every 5 s) | no: slower than a `git status` you run right after the sandbox wrote |
| telling your writes from the sandbox's (fanotify's writer pid, a wrapper around host git) | no: fanotify needs root, a wrapper misses editors and other gits; the record plus `guard keep` is the hatch |
| keeping a set-aside key from the desktop notice or a dashboard modal | no: a notice carries no action on every desktop and isn't shown headless |
| a narrower list of keys that run commands, apart from `refusal` | no: two lists drift; the allowlist grows instead |
| a guard of its own per file, apart from `host_git`'s check | no: two holes found were ones `host_git` already closed; one check, one record, extended only where your git goes and `host_git` never does |
| `host_git`'s check extended to submodules' git dirs | no: git writes `core.worktree` there, which `refusal` refuses, so every repo with a submodule would be refused |
| any public repo's URL passing 6 (a fork PR's remote) | no: a branch's push could go to a public repo you can write that isn't the project's |
| a hook manager's `core.hooksPath` into the work tree and its `.git/hooks` shims passed, told once (a fixture per manager and release) | no: the sandbox enables host hooks with one `git config`, and a hook git runs that the manager doesn't write (husky's gitignored `.husky/_/reference-transaction`) ran on your `git fetch`; the bound hooks dir and the moved `core.hooksPath` keep them in the sandbox only, with no fixtures |
| hooks set aside, kept only by hand | no: every `npm install` of a husky project would lose the hooks the project runs in the sandbox |
| a moved `core.hooksPath` through `GIT_CONFIG_*` on the container's env | no: fixed at create, and tools clearing the env miss it; the system include reads a file the guard rewrites |
| a failed index read only told | no: the planted gitlink stays live for your next `git status`; the index is set aside instead |
| removing only the planted entry from a config file (its span) | no: putting back the last good copy covers config, hooks and pointers alike |
| the sandbox's own git dir over your checkout's working tree | no: two HEADs and indexes over one tree, each side seeing the other's commits as uncommitted changes |
| one clone per instance (bundle seed, host git's isolated env, recorded-URL fetches, `rm`'s check) and a per-instance local remote, replacing worktrees | no: the guard and opt-in clones cover the host door; per-instance clones only add isolation between your own sandboxes, for N× disk and a fetch-back each |

## Rollout

1. **The guard** (*The guard*), best effort. `guard ls` shows what was
   set aside or moved, `guard keep` and `git-guard = false` are the
   escape hatches; full protection is step 2. Docs: worktrees,
   mounts-and-state, an instances decision,
   [git](../../architecture/credentials/git.md#the-system-copy) (the
   hooks include beside the system copy), the `config-toml-spec`
   (`git-guard`) and `devsandbox-cli` (`guard ls|keep`) skills.
2. **Opt-in clones** (*Opt-in clones*): a sandbox never holds your
   checkout's `.git`, the default meant to flip to it. Docs: worktrees,
   the `config-toml-spec` skill (`checkout`), the `devsandbox-cli` skill
   (`fetch`'s local case, `folders` clones included).

## Open questions

- Flipping the default to `checkout = "clone"`: what must hold first, say
  `devsandbox fetch` as quick as a commit landing in your checkout, and
  the disk a full copy per folder takes?
- When a clone goes: by hand, or with `rm` of a sandbox's last instance
  once `devsandbox fetch` has its work?
