# Git guard

Status: step 1 (*Opt-in clones*) in progress: the config, the seed, the
clone's bind, record and guard, the fetch of your newer commits,
worktrees of the clone and `devsandbox fetch`'s local case built
([worktrees](../../architecture/instances/worktrees.md#clones)). Split from
[credentials](credentials.md).

The first instance binds your checkout read-write, `.git` included, and
repeat instances and dispatcher children share that `.git`
([worktrees](../../architecture/instances/worktrees.md)), so code in the
sandbox can plant what your own git runs as you on the host, or point it
at another repo. devsandbox's own host git is hardened against that
(`commands::run::git::host_git`, [Host git](../../architecture/instances/decisions.md#host-git));
yours has the best-effort git guard, which no live bind makes complete
([limits](../../status.md#instances)).

## Goal

- **Opt-in clones** (`checkout = "clone"`): the only full protection, and
  the default meant to flip to it. The guard on a bound checkout is built:
  [mounts and state](../../architecture/instances/mounts-and-state.md#git-guard).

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
  your checkout within the three classes it passes from the git guard's
  record ([Host git](../../architecture/instances/mounts-and-state.md#host-git),
  `run::git::recordable`), so a checkout setting `alias.*`, signing keys
  or bun's `diff.lockb.textconv` clones as it binds, while one with an
  include is refused, as today; `origin` pinned as today
  (`commands::run::origin::fetch_trusted_origin`). Repeat instances and
  dispatcher children get worktrees of the clone.
- **The record** is taken when the clone is seeded, as a bind's is at
  the folder's first `run`: in clone mode no sandbox ever writes the
  checkout, so all of it is yours. On the clone the guard sets aside
  only what `host_git` refuses and can't neutralize or skip (its three
  classes pass with no record): your git never reads a clone.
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
| `checkout = "clone"` the default, `"bind"` the opt-out | later, the stated direction: it changes how everyone edits (work comes back by `devsandbox fetch`); the guard covers the bind meanwhile |
| the sandbox's own git dir over your checkout's working tree | no: two HEADs and indexes over one tree, each side seeing the other's commits as uncommitted changes |
| one clone per instance (bundle seed, host git's isolated env, recorded-URL fetches, `rm`'s check) and a per-instance local remote, replacing worktrees | no: the guard and opt-in clones cover the host door; per-instance clones only add isolation between your own sandboxes, for N× disk and a fetch-back each |

## Rollout

1. **Opt-in clones** (*Opt-in clones*): a sandbox never holds your
   checkout's `.git`, the default meant to flip to it. Docs: worktrees,
   mounts-and-state (the clone's record and guard), the
   `config-toml-spec` skill (`checkout`), the `devsandbox-cli` skill
   (`fetch`'s local case, `folders` clones included).

## Open questions

- Flipping the default to `checkout = "clone"`: what must hold first, say
  `devsandbox fetch` as quick as a commit landing in your checkout, and
  the disk a full copy per folder takes?
- When a clone goes: by hand, or with `rm` of a sandbox's last instance
  once `devsandbox fetch` has its work?
