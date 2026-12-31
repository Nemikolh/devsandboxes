# Instance decisions

The rules that shape how instances are created, isolated, rebuilt and run,
each with why and what was rejected.

## Host git

Host git on a sandbox's repo runs only through `host_git` and its siblings:
hooks, fsmonitor and filter drivers off; a repo refused when its config
holds a key that can run commands (but one the git guard's record holds
that host git neutralizes or never reads, or a `remote.pushDefault` it
holds), an `ext::` URL, alternates, or
git dirs git didn't make; origin fetched by value, only from a URL the git
guard's check 6 trusts.
Host copies never follow a symlinked dir, and per-instance dirs go with the
instance. Mechanism: [mounts and state](mounts-and-state.md#host-git).

- Why: a container writes the checkout and the base `.git`, so the next
  host git call (a dispatcher can trigger one) would run its hooks or
  config as the host user, or fetch elsewhere with the user's credentials.
- Why the record passes three classes only: a checkout setting `alias.*`,
  signing keys or bun's `diff.lockb.textconv` before any sandbox would
  otherwise be refused for good, yet those keys are either neutralized on
  host git's command line or read by none of its commands, so passing them
  is never weaker than refusing. The third is the git guard's check 6
  values `refusal` doesn't take whole: `remote.pushDefault` (gh and `git
  remote` write it) is no refusal when it names `.` or a remote with a
  URL in the config git reads for that git dir, and otherwise only as the
  record holds it, as check 6 binds it.
  `core.sshCommand` stays refused (`fetch_trusted_origin` reads it over an
  ssh URL), and so do includes, `ext::` URLs and pointers, whatever the
  record holds.
- Why origin's trust is check 6's: check 6 already judges every
  `remote.*.url` against the record and the fence's fork networks, so one
  mechanism decides, and a change the user made is accepted one way, as
  the guard accepts it.
- Rejected: a separate first-use pin of origin's URL (a second vocabulary
  and command for the same check, and weaker: the pin was taken at the
  first fetch, not before any sandbox).
- Rejected: trusting `git config` (follows includes); sandboxing host git,
  or turning global/system config off (loses the credential helpers and
  `insteadOf` fetches need); refusing fetches while a sandbox runs (repeat
  runs and `rm` need fresh refs).
- Code: `commands::run::git::host_git`, `commands::run::git::check_repo`,
  `commands::run::origin::fetch_trusted_origin`, `Instance::bind_dirs`

## Git guard

What a sandbox plants in a bound checkout's `.git` for the user's own git
(a key `host_git` refuses, a hook, a pointer, a changed included file) is
set aside at `run`, `start`, `stop` and `rm`, and moments after a write
while the daemon runs (its watch), never deleted (left in place,
told, when too big to copy), and the last good copy put back where one is kept; what the record of the folder's
first `run` holds stays. Hooks the sandbox sets stay in it: its hook
files land in its own dir bound over `.git/hooks`, and a `core.hooksPath`
moves into its own git config. Best effort: an error warns and never fails or
blocks the command. Mechanism: [mounts and state](mounts-and-state.md#git-guard).

- Why the sandbox's hooks stay in it: what husky, pre-commit, lefthook
  or git-lfs install is the project's, so it must keep running in the
  sandbox, and never in the user's host git. git and every hook manager
  write hook files inside `hooks/` and never rename over it, so a bind of
  the instance's own dir there holds (a rename of a mount point fails,
  `EBUSY`), and the user's `.git/hooks` is no longer writable from the
  sandbox. Rejected: a read-only bind there (lefthook and `git lfs
  update` write into it); a read-only instance dir behind a system-scope
  `core.hooksPath` (`pre-commit install` refuses any `core.hooksPath`,
  lefthook and `git lfs update --force` fail writing it, and an entry
  keyed on the common dir ran no hook in linked worktrees); a manager's
  `core.hooksPath` into the work tree and its `.git/hooks` shims passed,
  told once (the sandbox enables host hooks with one `git config`, and a
  hook git runs that the manager doesn't write, husky's gitignored
  `.husky/_/reference-transaction`, ran on the user's `git fetch`); hooks
  set aside, kept only by hand (every `npm install` of a husky project
  lost the hooks the project runs in the sandbox).
- Why `core.hooksPath` moves, not set aside: set aside, a hook manager's
  hooks stop running in the sandbox too. It moves into a file only the
  container's git reads, through an include in `/etc/gitconfig`, per git
  dir by `includeIf "gitdir:…"`, with a common dir's `worktrees/` entry
  so linked worktrees (repeat instances, an agent's worktrees) take it,
  as they take the common dir's, and a linked worktree's own after both
  so it wins. Rejected: `GIT_CONFIG_*` on the container's env (fixed at
  create, and tools that clear the env miss it; the include reads a file
  the guard rewrites). The recorded value is put back when the sandbox's
  `git config` rewrote it in place, since the record holds it.
- Why the bind and the include are in every instance that binds a
  checkout, the guard on or off: turning the guard on needs no rebuild.
- Why a host hook file is still set aside: with the bind, a file in the
  host `hooks/` is one the user added since the first run or one written
  around the bind, and the guard can't tell which; `guard keep` is the
  hatch. Only in a git dir with no bind yet (a submodule git dir made
  after create) did the sandbox write it there for lack of one, so it is
  also copied into the instance's dir, which the next create binds.
- Why a git dir's `hooks/` is made by devsandbox: rootful docker makes a
  missing mount point root-owned in the user's `.git`.
- Why no mount is built from a path holding `,`, `"`, `=` or a control
  character: the sandbox names the dirs under `modules/`, and docker's
  `--mount` lets a repeated key win, so a submodule git dir named
  `a,source=/home/u/.ssh,target=/x` would bind any host path read-write.
  Such a git dir gets no bind, told; its name isn't a finding, since
  nothing the user's git runs comes of it.
- Why a recorded `hooks` symlink into a bound path gets no bind: the bind
  would land on the tracked hooks (`.githooks/`) in the container and
  hide them there; those hooks are the work tree's, which the sandbox
  writes anyway ([status](../../status.md#instances)). One leading outside every bound
  path is bound at its end, which devsandbox resolves against the git
  dir's path in the container rather than leaving it to the runtime:
  runc follows the dangling link and makes the mount point, crun refuses
  to.
- Why the read-only include dir and the hooks dirs are siblings: a
  runtime that can't bind inside a bound dir can't nest the read-write
  hooks dir in the read-only bind either, so on Apple `container` they
  go to `/run/devsandbox/git-hooks.d/<n>` beside `/run/devsandbox/git-hooks`.
- Why a cap on git dirs given a bind (`MAX_GIT_DIRS`): the sandbox makes
  submodule git dirs, and one mount each would let it grow the runtime's
  argv and mount table without bound.
- Why the hooks dir is keyed by `instance_id`: instances key their
  on-disk state by id ([Instance id](#instance-id)), so a rename moves
  nothing; it is the one bind dir outside the config dir that `rm` and
  `gc` delete, and only at exactly that path.
- Why no hooks dir under a worker policy: a worker's binds stay under
  its fleet root, which the data dir isn't; the guard then sets a
  `core.hooksPath` aside as it would without the instance's dir.

- Why set aside, not refuse: refusing the next `run` or `start`, as
  `host_git` refuses, leaves the sandbox broken until a hand fix; setting
  aside keeps both sides working, and the item stays for the user to
  review.
- Why the record is the hatch, and a question opens it: the guard can't
  tell the user's writes from the sandbox's, so what was there before any
  sandbox is the user's, and only the user, on the host, can say a change
  since is theirs. The common case is a false positive the user caused
  (an ssh `origin`, a hook, `git lfs install`), and a tell naming
  `guard keep` made them learn the threat model first; so a command on a
  terminal asks about each unanswered item of its checkouts once it
  succeeded, in plain words: keep it as yours, or leave it set aside (a
  failed one names the commands instead, since its error is what the
  user reads next). Keeping has no hotkey, and input typed ahead is
  discarded before the first question: a key typed during a long `run`
  (an arrow, Enter) must never say a change is the user's. The
  answer stays in the item's manifest, so a dismissed item isn't asked
  again. Off a terminal (and under `--json`, or in the daemon's
  subprocesses, which have no stdin) the tell names `guard keep` and
  `guard dismiss` instead. The question comes after the command, not at
  each pass: in `run` a pass runs before create and after the lifecycle,
  whose commands may own the terminal, and one place asks about the
  watch's items too. Each item is also an Inbox thread the dashboard
  answers with the same two choices, run on the host: an item the watch
  set aside while the user works in the dashboard is asked about there,
  not at some later command, and whichever answer comes first marks it
  answered everywhere. Rejected: keeping a set-aside item from the
  desktop notice (it carries no action on every desktop and isn't shown
  headless).
- Why a base with no `.git` at its first run is recorded absent: a
  `.git` there later is the sandbox's, and a first record of it would
  hold the sandbox's writes as the user's; so it is set aside, and what
  the enclosing repo tracks under the base is checked for nested git
  dirs and gitlinks as a checkout's tracked dirs are, its gitlinks
  against that repo's `modules/`.
- Why the index is read at all, and only by `ls-files --sparse --stage`
  under `host_git_index`: gitlinks and the tracked dirs nested git dirs
  hide in are only known from the index, which the sandbox writes; the
  read takes no key that runs a command there, and a sparse index (while
  `index.sparse` and a cone-mode sparse checkout are on) isn't expanded
  (an expanding read dies on a missing tree). Rejected: a walk of the
  work tree (a `.git` under no tracked path, `node_modules/x/.git`,
  stays unfound: only a git started there reads it).
- Why the read waits only on what makes it unsafe: it reads the git
  dir's config, what that includes and the pointers `host_git_index`
  checks, so a finding there (a key, an include, a config it can't parse
  or read, a pointer), its work tree's `.git`, a linked worktree's
  `commondir` or `gitdir`, or a spent read budget (configs went unread)
  holds it back until set aside. A hook or a listing error (`ls-files`
  reads no refs) doesn't. Rejected: waiting on any finding of the dir (a
  permanent warning-only state, too many refs, blinded the read for
  good).
- Why a failed index read sets the index aside, and only git's own:
  told alone, a planted gitlink stays live for the user's next `git
  status`; set aside, the user's git runs nothing in a gitlink and `git
  reset` rebuilds the index from `HEAD`. Only a git that ran and exited
  non-zero on it, and a control read without the index succeeds, counts
  (a config git refuses, a `core.repositoryformatversion = 1` with an
  unknown extension or another object format, or git's dubious-ownership
  check fails both: told, the index left); so does an index that isn't a regular file or
  lists a path with a `.git`, `.` or `..` component, which git refuses to
  check out and no user's index holds (the sandbox writes the index, and
  git doesn't verify its paths on read). Kept by `guard keep`, it is held
  by its `lstat` identity, so a host git too old to read the user's
  index doesn't set it aside at every pass. Rejected: a failed read only
  told.
- Why everything else about the read is told and skipped, never a
  set-aside: a git that can't be spawned or is killed, `INDEX_TIMEOUT`,
  `MAX_INDEX_LISTING` bytes of output and a `host_git_index` refusal all
  say nothing is wrong with the index, and setting it aside would cost
  the user their staged work (a big monorepo's index, a slow disk, git
  missing). A refusal means the config or a pointer changed between the
  checks and the read: that change is found at the next pass. The read
  passes a pointer finding only when the record holds its flag as the
  pass derives it, never by its path alone. Rejected: setting the index
  aside on a refusal too.
- Why the findings are of what was taken, read once: a sandbox can write
  the file between the check and the move, and still after a
  same-filesystem rename (a hardlink it made, an open fd, a cwd inside a
  dir), so the set-aside inode is never trusted. The act reads the item
  once and takes its findings and hash from those bytes; `guard keep`
  reads it once again, refuses on another hash and writes those verified
  bytes as a new file. Rejected: renaming the item back (the sandbox's
  hardlink would reach the user's file again); putting back a directory
  or an item too big to hash (nothing pins what it holds: the user moves
  it by hand).
- Why `guard keep` puts back only onto what the guard put there (or
  nothing): the path may hold the user's edit since, which a put-back
  would lose; it refuses naming both paths instead.
- Why `git-guard = false` needs every running binder: instances share a
  checkout's `.git`, so one sandbox turning the guard off would leave the
  others' writes unchecked too. The record is kept, so turning it on
  again, or `host_git`, still knows what was the user's. Read per check,
  like `access`, so no rebuild. Rejected: the acting instance's setting
  alone.
- Why the whole file and its last good copy: one act covers config,
  hooks and pointers alike, where removing a planted entry's span would
  need one per kind; only an included file under the work tree (tracked,
  so a pull rewrites it) loses its include entry instead, so the tree
  stays clean.
- Why one check: the guard reuses `host_git`'s findings
  (`run::git::dir_findings`' parts) and extends them only where the
  user's git goes and `host_git` never does (hooks, submodule git dirs,
  worktree back-pointers, includes): two lists drift, and two holes found
  were ones `host_git` already closed. Rejected: a narrower list of keys
  that run commands apart from `refusal` (its allowlist grows instead);
  `host_git`'s check extended to submodules' git dirs (git writes
  `core.worktree` there, which `refusal` refuses, so every repo with a
  submodule would be refused).
- Why the record goes by base: the sandbox writes the root `.git`, so a
  common dir taken from it can be one with no record (recorded then as
  the user's) or another repo's; the base's path is the user's, the
  common dir it named at the first `run` is the truth.
- Why reads never follow a symlink: a symlinked `modules/` would make
  another repo's config a "last good copy", put back where the sandbox
  reads it.
- Why caps: reads, hashes and cross-filesystem copies are of data the
  sandbox writes, so an uncapped one could fill the data dir's disk or
  memory, or a deep tree the stack. Each copy is bounded as it runs (the
  open file's own size, then `take` of what's left), not by a size
  measured before; an item past `MAX_ITEM`, `MAX_DEPTH`, `MAX_ENTRIES`
  or the copy budget is left in place, told at each pass, never removed:
  it may be the user's data (an index, a nested git dir), and a big file
  the sandbox planted that stays, told, costs less than deleting the
  user's. Only a special file (a FIFO, socket or device) is removed, as it
  holds no data, and a removal after a copy is iterative. Per checkout
  per pass, a `PASS_BUDGET` bounds reads and a separate `COPY_BUDGET`
  copies. The budget never causes a set-aside or a removal: a read it
  refuses is no finding (the path stays and the pass is told incomplete),
  a copy it refuses leaves the item in place, told. Only what needs no
  read is found past it (a hook the record doesn't name, found by name
  and never hashed, a symlink, a new pointer file), so a sandbox can't
  spend the budget on its own files and have the user's set aside.
  Rejected: a budget-refused read as a finding (a flood first made every
  later recorded file a finding, set aside and, across filesystems,
  removed); one budget for reads and copies (reads spent the copies'
  share, so set-aside items were removed uncopied); removing an item
  over the per-item limits without a copy (an index or nested git dir
  across filesystems was lost).
- Why hold by identity: an error's text is the same for any file that
  fails the same way, so a record holding it would hold the sandbox's
  swap too; what can't be read is held by its `lstat` identity, a
  symlink by its target. The identity has ctime to the nanosecond: dev,
  inode, mode, size and mtime all survive an in-place rewrite with
  `utimensat`, ctime is set by the kernel only.
- Why a symlinked include is hashed too when it lands under a bound path:
  the sandbox can rewrite the file the link names without touching the
  link; one landing outside every bound path is the user's (dotfiles),
  held by its text.
- Why a URL passes when it is the fence's repos' fork network: `gh repo
  fork --remote`, an `upstream` remote and a teammate's fork are the same
  project, which GitHub records as one network (`source`), so a sibling
  fork and a fenced fork's upstream pass too, with no `guard keep`.
  Rejected: any public repo's URL (a fork PR's remote): a branch's push
  could then go to any public repo the user can write that isn't the
  project's.
- Why homes go by unit: a submodule is often a public dependency, so its
  URLs as homes of the superproject would make that dependency's fork
  network a push destination for a private superproject, which the rule
  above rejects. A submodule's URLs (`.gitmodules`, `submodule.*.url`,
  its git dir's remotes) are homes for its own git dir only.
- Why remotes are read per git dir as git reads them: git reads a
  `config.worktree` only under `extensions.worktreeConfig`, and only the
  git dir's own; pooling every config file made a remote planted in a
  file git doesn't read count as configured, while the user's git pushed
  to a path of that name (a planted bare repo, its hooks run). Each git
  dir's view is the common `config` plus, under the extension, its own
  `config.worktree`; `host_git`'s `remote.pushDefault` check reads the
  same view. Values aren't held to that view: checking only what git
  reads now left a planted URL in an unread `config.worktree` clean, kept
  as its last good copy, and put back at every pass once the sandbox
  turned the extension on. Checking a value git doesn't read yet only
  costs a set-aside.
- Why no answer is a finding: a URL the guard can't place can be any
  repo, so passing it on an outage, a 404 or the anonymous rate limit (60
  calls an hour) would let a sandbox plant one then. Setting it aside
  costs one `guard keep`; the calls are bounded per call and per guard,
  `ssh -G` included, and each checkout has an hourly cap
  (`MAX_LOOKUPS_PER_HOUR`, kept in the lookups file) so a sandbox planting
  many URLs can't spend the credential's or the host's quota; answers are
  cached by the broker's TTLs, so a repo isn't asked at every command.
  Rejected: passing a URL with no answer; waiting for one.
- Why lookups wait for a second pass: a call can take seconds, and a
  planted key or hook must not stay live for the user's git meanwhile. A
  pass acts on everything it found with no call, then a second pass asks;
  a config file set aside whole is never looked up. Rejected: lookups
  inline in the one pass.
- Why only a GitHub repo moves between keys: a repo the record holds is
  the user's whatever key names it (`git remote rename`, `gh` adding a
  remote again, `git submodule init` copying a URL). A local path, another
  host or a name that is no remote says nothing about where it leads, so
  it passes only at the key and file the record holds it (a recorded
  `.gitmodules` URL at the same `submodule.<name>.url`), never as a push
  URL or target it wasn't recorded as, and never when it resolves under a
  bound path, which the sandbox writes (a planted bare repo there runs
  its hooks for the user's git), recorded or kept. A `.gitmodules` URL
  counts only as the first record resolved it: the sandbox commits
  `.gitmodules`. Rejected: any held value under any key (a recorded local
  fetch path became a push URL).
- Why a scheme switch isn't a finding: on a forge `https://host/o/r.git`,
  `git@host:o/r` and `ssh://git@host/o/r/` lead to the same repo, and
  users switch between them (`gh` prefers ssh, a credential helper
  https), so a held URL passes at its key and file as any remote URL with
  the same host, path and ssh user (`checks::urls::remote_url`). On a
  plain sshd host a home-relative scp path and an absolute one can
  differ; accepted, since it is the same host and user. Only the
  comparison is loosened, and it fails closed: whatever could connect
  elsewhere than it reads matches exactly (an explicit port overrides
  `~/.ssh/config`; `%` is decoded and `?`/`#` end curl's authority before
  the host is read, so `https://evil.invalid#@host/o/r` reaches
  `evil.invalid`; `[` and `\` have their own parsing); an ssh user other
  than `git`, no user included, is part of the identity (another user is
  another account's keys and home, and with none ssh logs in as
  `~/.ssh/config`'s or the local one); local paths and `file://` stay
  exact (their bytes are where they lead); the record keeps raw values; a
  URL is still held only at its key. Rejected: normalizing paths
  (`file://` vs a path, `..`), which the bound-path rule judges by where
  they resolve;
  normalizing `http://` and `git://` (a sandbox could switch a held
  `https://` origin to plaintext for the host's fetch).
- Why `remote.pushDefault` passes only as a remote's name, `.` or as
  recorded, exactly: `host_git` refuses any other value with no set-aside
  item to keep, so a URL the guard would pass by its network or by a
  scheme switch is set aside instead, and the two never disagree.
- Why file events, not the daemon's host poll: the poll's 5 s (60 s with
  a live event stream) is slower than the `git status` a user runs right
  after a sandbox wrote; inotify (kqueue on macOS) on what the last pass
  read wakes a pass within `DEBOUNCE`. The set is what the pass read, so
  a check that reads a new path watches it with no second list to keep
  in step. A bound checkout holds the daemon (`expects_host`) so the
  watch runs while its sandbox does. Rejected: the guard on the poll's
  tick; a watch per tracked dir.
- Why check 8 and check 9's enclosing-repo part run only at the commands and
  on an index change: they look in every tracked dir, and a watch on each
  would exhaust inotify's per-user watches on a big repo; the tracked
  dirs only come from the index, so a sandbox adding one writes the index,
  and that event asks for the part. Rejected: those checks on every watch
  pass (an `lstat` of every tracked dir each time the sandbox writes
  `.git`).
- Why the watch holds the root `.git` open: a dir swapped for the git dir
  (`mv .git .git2 && git init`) passes every check of the new dir, and
  the commands can't tell it from the recorded one; the held fd names the
  original wherever it was renamed, so the pass sets the new one aside
  and moves the held one back, but only from under the same bound root
  and never through a symlink or over a path that exists again. A held
  dir that no longer exists makes no swap finding: the dir there may be
  the user's re-clone, and there's nothing to put back.
- Why past its cap an instance falls back to the commands, not a partial
  watch: a set cut short would miss writes with no sign of it; told once,
  the user knows the commands are what guard it. A pass that panics rests
  its instance the same way, so one bug neither stops the others' watch
  nor loops.
- Why a bound root is watched only for the names the checks read there:
  the work tree is where editors, builds and logs write all day, and a
  pass per save would run `ls-files` and lookups for nothing. Rejected:
  every write under the root.
- Why the watch acts at most `MAX_WATCH_ACTS` times per `ACTS_WINDOW` for
  an instance: a sandbox planting the same path in a loop would otherwise
  pile set-aside items into the data dir and notices onto the desktop;
  past the cap the commands still act, uncapped, and the user is told once
  which path keeps coming back. Rejected: a cap on the commands too (a
  `run` would leave a planted path live).
- Rejected: a warning alone (the next `git status` acts before it is
  read); read-only binds of `.git/config` (git renames its config into
  place, which fails over a mount point); telling writers apart
  (fanotify's pid needs root, a host git wrapper misses editors); a guard
  claimed complete (each review found one more path: clones are the full
  protection).
- Code: `git_guard::guard`, `git_guard::first_root`,
  `git_guard::checks::pass`, `git_guard::checks::index`,
  `commands::run::git::host_git_index`, `git_guard::acts::apply`,
  `git_guard::record::Checkout`, `git_guard::fs::Tree`,
  `git_guard::keep::keep`, `git_guard::asks::sync`, `git_guard::off`, `commands::run::git::recordable`,
  `git_guard::checks::urls`, `git_guard::lookup::Lookups`,
  `broker::github::fetch_network`, `git_guard::hooks::Sandbox`,
  `git_guard::watch_pass`, `git_guard::Held`, `serve::guard::Watcher`

## No container

`isolation = "none"` makes an instance that is a folder on this host. No
container stands around its processes. The OS's own sandbox does by default,
bubblewrap or Seatbelt, which is still weaker than one: it shares the
kernel, the network and the sight of most files. Its status reads `host` so
that nothing suggests more. Mechanism: [lifecycle](lifecycle.md#on-the-host),
[os-sandbox](os-sandbox.md).

- **A key on an ordinary `[sandbox.*]`.** Names, worktrees, profiles, `rm`
  and the rows are the same thing for both. Rejected: a table of its own,
  which would repeat all of it.
- **The sandbox itself says it.** From `extends` it is refused, and so is
  every property that needs a container, inherited ones included. Why: a
  template is shared, and one line there would move every sandbox under it
  onto the host; an image or a mount that is silently ignored reads as if it
  applied. `SandboxProperties::needing_a_container` destructures every
  field, so a new one has to be sorted.
- **Services are containers still**, as a database has no reason to run on
  the host, and only a sandbox that lists some needs a runtime.
- **Never a fallback.** A host with no runtime refuses a sandbox without the
  key: a sandbox written for a container trusts it to be there.
- **The OS's sandbox is on by default, and a requirement.** Why: a host
  instance is for what a container can't run, not for code trusted with your
  ssh keys, and most of that work passes inside one. A host where it doesn't
  work refuses the `run` and says what to install, as for
  [the other levels](../decisions.md#isolation-is-a-requirement). Rejected:
  off until asked for, which nobody asks for; a warning and a bare start,
  which reads as protected.
- **`os-sandbox = false` is on the sandbox itself**, for the reason `"none"`
  is: a shared template can't take it away. It is recorded at `run`, so a
  config edited from inside doesn't free an instance that exists.
- **Lifecycle commands are inside too.** They run files of the worktree,
  which code inside can edit before the next `run`. Rejected: trusting
  `initializeCommand` because it comes from the config: what it calls
  doesn't.
- **git's config and hooks, and devsandbox's config, are read-only inside**,
  though the git dir is writable. Why: your next `git status` outside runs
  what they name. The git guard protects devsandbox's own
  git, not yours. Rejected: a clone per instance, which loses the shared
  branches; the git dir read-only but for its known writable children, as
  deleting a ref, a stash and a rebase make lock files at its top.
- **Tools' caches are the instance's own**, set by env, so that installing
  dependencies works with no configuration, and `rm` deletes them. Why: what
  is cached inside would be run by your next build outside, the rule of
  [per-instance caches](#per-instance-caches). The home's are shared only
  where the sandbox names them. Rejected: the home's writable, which is how
  other sandboxes do it and a way out that nobody sees; the home's read-only
  as a seed, which most tools have no setting for, and copying them costs
  what downloading does. The cost: each instance downloads its own.
- **Its own `CLAUDE_CONFIG_DIR`.** The user's holds settings that run
  commands outside. Rejected: a copy of the user's settings, whose hooks and
  servers may name what isn't reachable.
- **bubblewrap and `sandbox-exec`, not rules of our own.** Landlock
  only adds rights below a path, so it can't hide one file in a readable
  home, and connecting to a unix socket isn't covered on the kernels in use.
  Apple offers a command line program nothing but `sandbox-exec`, deprecated
  or not.
- **Not a `Backend`.** The trait is container-shaped (images, networks,
  labels), and its callers splice `exec` argvs. The record's `container` is
  a name or `false`, and what reaches a runtime goes through
  `Instance::container_ref` or `Instance::contained`, so code that forgets
  the case doesn't compile, and a verb with nothing to do there says so.
  Rejected: a backend answering "not applicable"; an empty container name,
  which docker would be asked about.
- **Only this host's user, from this host, starts one.** Its own command
  line and dashboard do; a dispatcher's child, placed work, a fleet member
  (whatever its trust), a client of the API, the web page and a paired device
  are refused, with no allowance. The default is to refuse: the daemon passes
  `--no-host` to `run` and `stop` for every caller it doesn't know as this
  user's own `cli` or `tui`.
- **Terminals from elsewhere are a permission of their own**, off by default,
  given by name to one machine or one paired device, from this host's command
  line only. Why: a shell in it is a shell on the host, and the machines and
  devices were trusted with containers. It is given where the user is known to
  be, so a stolen phone or a taken-over member can't widen itself. Rejected: a
  higher `Trust` or an `[allow]` entry, which would give it to every member at
  once, and to those trusted before it existed; a config key, which a
  repository's branch could carry; a request the web page sends for approval,
  which trains one to say yes; the dashboard, which a session on this host's
  screen drives, for a choice made once.
- **It never opens an instance with `os-sandbox = false`.** Why: that is all
  the user can do on this host, for whoever holds the phone. Checked from the
  record where the program starts, not only in front, since a name can be
  looked up twice. Rejected: a second permission for those.
- **A machine is known by its member key**, a device by its token's record,
  never by a name. Why: a name can be given again. The grant follows the
  log's rotations and ends with the member, as the agent's does.
- **A machine's permission covers `exec` without a terminal**: it is the same
  power. Processes, signals, `stop` and `rm` stay refused: nothing asked for
  them, and each is one more way in.
- **A session leaves the service through a scope of its own.** Why: systemd
  ends a unit's whole cgroup, and a session must outlive an upgrade. Rejected:
  `KillMode=process`, which would also leave the web server, its Tailscale
  sidecar and the engines' clients behind at every stop and restart, and only
  takes effect once the unit is installed again.
- **What that check is worth**: the client's name is its own word, so it
  separates honest callers. A process of this user that lies about it could
  as well run `devsandbox` itself; one of another user can't connect as this
  one, and a peer is told by its link, never by a name.
- **A session is a process of `devsandbox` each**, outside the sandbox, with
  the helper's own session code. Why: it is the shape sessions have in a
  container, one that dies takes no other along, and there is nothing to
  start first or keep alive. Rejected: one process per instance, which adds a
  protocol to talk to it and a life of its own to manage; the daemon as the
  owner, which is replaced on every upgrade; a second implementation.
- **Runs have no process of their own.** An `exec` without a terminal must
  stay the caller's child, with its stdio and signals. A record and a look at
  the process table say what still runs. Rejected: a supervisor in between,
  as the helper's tracked runs have, which nothing on the host starts.
- **What belongs to a run is proven, not guessed**: by its pid namespace or
  its Seatbelt sandbox, which nothing inside can leave, else by descent. A
  signal to a wrong pid here is one to your own programs. Rejected: matching
  a command line or a folder, which others share; process groups alone, which
  any shell with job control leaves.
- **macOS: a lookup only that run's profile allows, asked with
  `sandbox_check`.** Why: macOS has no namespace or cgroup, and this finds
  even what detached itself. It is a private call, already used to tell that
  a process is sandboxed. Rejected: a mark in the env, which a program can
  drop and another user of the same env has.
- Code: `config::ResolvedSandbox::on_host`, `state::Container`, `on_host`,
  `state::OsSandbox`, `commands::run::host`, `commands::run::os_sandbox`, `serve::daemon::own_command_line`,
  `serve::fleet::lent::refuse_on_host`

## A host instance keeps its ports

Each `port-env` entry is chosen once, at `run`, and recorded until `rm`
([ports](lifecycle.md#ports)).

- **Why recorded**: a bookmark, a `.env` file and an OAuth callback keep
  working, and a lifecycle command and a later `exec` agree. A stopped dev
  server's port isn't given to another instance meanwhile.
- **The preferred port first, then upwards**, so a single instance has the
  port everyone expects, and the next ones are easy to guess.
- **Chosen under the state lock.** Two `run`s at once would otherwise both
  find the same port free.
- **An env var the config names**, as only the project knows what its server
  reads. It wins over the caller's own `PORT`, and a second source for the
  name is refused, so there is one answer.
- Rejected: port 0, or a random one each time, which changes at every start; a
  hash of the name, which collides, may be taken and moves with a name;
  forwards, since the server itself binds the host's port here and two still
  meet on it; holding the port open, which the server would then find taken.

## A host instance reaches a service by a port

With `isolation = "none"` a service's port is published on 127.0.0.1 and
given in an env var, `port-env = { DB_PORT = "db:5432" }`
([mechanism](lifecycle.md#services-on-the-host)).

- **A port, not a name.** Why: two instances each have a `db`, and this host
  has one namespace for names. The port is the instance's own, and it
  is found the way its other ports are. Rejected: writing `/etc/hosts`,
  which needs root and is shared by both; the daemon's forwards, which stop with it
  and need its helper in the service's container.
- **A global service needs a fixed port in its own `ports`.** Why: it is one
  container, made by whichever instance comes first, and a port can't be
  added to a container that exists. Rejected: choosing one per instance; a
  port chosen at the first `run`, which would then need a record of its own.
- **The services' runtime is recorded in a field of its own**
  (`services_on`). Why: `runtime` means a container of the instance's to
  every reader: status, stats, moves, boot. Rejected: `runtime` with
  `container = false`.
- **Published on loopback only**, whatever a container's `ports` default is,
  as nobody asked for it to be seen from the network.

## Only known dependencies are installed

What a sandbox lacks on the host is one of a closed list (`deps::Dep`), and
devsandbox installs those. Mechanism: [missing-deps](missing-deps.md).

- **A config picks, it never names.** Why: it comes with the repository, and
  this runs as root. The same goes for a daemon's or another machine's
  answer: an unknown name makes the whole list void. Rejected: a key
  for packages to install.
- **Missing is what the start's own check says.** Why: two ways to tell would
  end up disagreeing, an install that says "already set up" beside a start
  that refuses.
- **Asked in the user's foreground process.** The daemon has no terminal,
  and `sudo` asks for its password itself: devsandbox never sees it.
  Rejected: a password field in the dashboard; polkit, which a server
  doesn't have.
- **Never for another machine.** This terminal's `sudo` isn't that host's.
- **One question per dependency.** Why: docker's script holds hashes of
  what was unpacked, so it can't be shown before the download. What is
  missing is listed first. Rejected: one question before the scripts are
  known, a yes to something not yet seen. In the dashboard the modal is the
  question, and the script is printed before `sudo` runs.
- **Once.** A command goes on once after an install. Refused again, asking
  again would change nothing.
- **A profile that is there stays.** Another file at `/etc/apparmor.d/bwrap`
  is someone's choice. Rejected: replacing it, with a backup; turning the
  kernel's restriction off, which opens it for every program.
- Code: `deps`, `commands::install`, `tui::app::missing_deps`

## One working tree per instance

A `run` on a folder another instance mounts directly, and every dispatcher
child, gets a locked git worktree on a fresh branch started from the remote
default branch; contested `folders` repo roots get detached ones.
Mechanism: [worktrees](worktrees.md).

- Why: containers on one checkout trample each other's files, index and
  branch; a worktree is cheap, shares the object store, and `rm` drops it
  without touching anyone else's work.
- Rejected: one shared checkout (the trampling); a clone per instance
  (slow, no shared objects); branching from the base's `HEAD` (another
  agent may be mid-work there); unlocked worktrees (a container's
  `git worktree prune` would drop the ones it can't see).
- Code: `commands::run::base_in_use`, `commands::run::folders::needs_worktree`,
  `commands::run::worktree::worktree_start_point`,
  `commands::run::worktree::lock_worktree`

## A clone per checkout

`checkout = "clone"` binds one clone per checkout, kept under the config
root's `.worktrees/`, seeded from the checkout at its folder's first
`run` and reused as it is from then on, never seeded over, and kept until
the user deletes it. Mechanism: [worktrees](worktrees.md#clones).

- Why: the only full protection of the user's host git from a sandbox. No
  live bind makes the [git guard](#git-guard) complete; a clone's `.git` is
  one the user's git never reads.
- Why a full copy (a bundle unpacked, no hardlinks): a hardlinked object
  is a file the container could rewrite.
- Why the placement's seed (`serve::fleet::code::repo::copy_checkout`,
  through `host_git` on the checkout): one snapshot and bundle machinery,
  and the record's three classes pass there as for a bind, so a checkout
  setting `alias.*`, signing keys or bun's `diff.lockb.textconv` clones as
  it binds, while one with an include is refused. The record is taken at
  the seed: in clone mode no sandbox ever writes the checkout.
- Why the three classes pass on a clone with no record, in `host_git` and
  the guard: they're keys host git neutralizes or never reads, and the
  user's git never reads a clone, so the guard sets aside only what would
  make host git refuse the clone.
- Why `base_folder` names the clone: every rule keyed on the base
  (reservation, fence, guard, hooks bind, remotes) then applies to what
  is bound, and a clone instance never reserves the checkout;
  `Instance.checkout` keeps where it was seeded from.
- Why never seeded over, and kept: it holds the sandbox's work until that
  is pushed or fetched back; deleting it is the user's call. A deleted one
  is seeded again by `run` or `rebuild`, as at the first `run`. `rm` of
  its last instance only says it stays and where. Rejected: `rm` of a
  sandbox's last instance deleting it once `devsandbox fetch` has its
  work (a fetch lands refs, not the ignored files and other state the
  tree holds, and another sandbox on that checkout may still want it).
- Why switching `checkout` waits for `rebuild`, as any drift does, and
  a switch back leaves the clone: the clone may hold work not pushed or
  fetched, and the user deletes it (above). Why a switch to a clone
  guards the checkout first: no instance binds it after, so nothing would
  set aside what the sandbox planted there; its record stays the one from
  its first `run`, a sandbox having written it since. Why a worktree
  instance, or a new base another instance binds directly, is refused
  rather than given a new worktree: the worktree's branch lives in the
  old base's git dir, and making one is `run`'s, with its branch and
  start-point rules; `rm` and `run` again does that, and a refusal before
  the container goes leaves the instance as it was.
- Why the instance's checkouts are fenced from its own mounts:
  `${localWorkspaceFolder}` stays the checkout, as devcontainer defines
  it, so a `mounts` entry of it or its `.git` would bring the `.git` back.
  Rejected: the variable naming the clone (a config's mounts would change
  meaning with `checkout`).
- Why the checkout's branches land in `refs/remotes/checkout/*`, fetched
  at `run` and `rebuild`: the clone's own branches hold the sandbox's
  work, so a fetch into them would move them under it (or refuse on the
  checked-out one); a remote namespace of its own is what git does for
  any other source. `--no-tags` keeps tags the sandbox made from being
  clobbered; `--prune` mirrors branches the user deleted;
  `--no-write-fetch-head` keeps origin's freshness mark
  (`worktree::fetch_origin` reads `FETCH_HEAD`'s mtime) true. `start`
  doesn't: it restarts a container and does no git. Rejected: a bundle
  per fetch, like the seed (the same `pack-objects` in the checkout,
  for more moving parts).
- Why the checkout passes `check_repo` before that fetch: a fetch from a
  path runs `upload-pack` in the checkout, which reads the checkout's
  config and gets none of host git's `-c` (git drops
  `GIT_CONFIG_PARAMETERS` on the local transport). The record's three
  classes pass, as for the seed: `upload-pack` runs no hook (its
  `packObjectsHook` is read from protected config only) and no driver,
  alias or editor. `--upload-pack` is pinned to git's own.
- Why repeat instances and dispatcher children take worktrees of the
  clone, starting from origin as on a checkout: the same reservation and
  worktree rules then hold for both modes, and the clone's `.git` is one
  the sandbox may write. `checkout/<branch>` is a start point only when
  named (`run --base`, `worktree-base`): the user's branch may be work
  in progress, as the base checkout's is for a bind.
- Why a clone is recorded only from a real `.git` dir, never over a
  record: the sandbox writes the clone, so a gitfile there can name the
  checkout's git dir, and a record taken through it would mark the
  checkout a clone, its three classes passing for the user's own repo.
- Why `devsandbox fetch` brings a clone's work back as a bundle unpacked
  into the checkout plus two `update-ref`s, never a `git fetch` from the
  clone: the clone is sandbox-written, and a fetch would run
  `upload-pack` on its config with none of host git's `-c`, while
  `bundle create` runs under `host_git` in the clone and `bundle
  unbundle` writes objects only, so the refs set are the two named
  under `refs/devsandbox/clone/<instance>/`, nothing the clone lists. It
  reuses the placement fetch-back's snapshot and landing
  (`code::fetch::land_refs`) so both paths hold one rule. A detached tree
  lands its WIP only (a `folders` worktree is always detached; the WIP's
  parent carries its commits). A bare name is this host's instance first:
  a clone instance is local, and `<machine>/` still names a placement.
  Rejected: refusing a detached tree, as a placement's fetch-back does
  (every `folders` worktree would be refused); landing under the
  checkout's own branches (the sandbox would move your refs).
- Later, the stated direction: `checkout = "clone"` the default and
  `"bind"` the opt-out. Not now: it changes how everyone edits (work
  comes back by `devsandbox fetch`); the guard covers the bind meanwhile
  ([status](../../status.md#parked)).
- Rejected: the sandbox's own git dir over the checkout's working tree
  (two HEADs and indexes over one tree, each side seeing the other's
  commits as uncommitted changes); one clone per instance (bundle seed,
  host git's isolated env, recorded-URL fetches, `rm`'s check) and a
  per-instance local remote, replacing worktrees (the guard and opt-in
  clones cover the host door; per-instance clones only add isolation
  between the user's own sandboxes, for N× disk and a fetch-back each).
- Code: `commands::run::clone::ensure`, `commands::run::clone::refresh`,
  `commands::run::clone::switch`, `commands::run::clone::apply`,
  `serve::fleet::code::repo::copy_checkout`, `serve::fleet::code::fetch::clone_back`,
  `git_guard::record_clone`, `run::git::Holds`, `git_guard::checks::Scope`

## Run creates, start restarts

`run` always creates a new instance and refuses an existing name; `start`
restarts a stopped one (warning on drift), `rebuild` recreates it.

- Why: names stay deterministic and a `run` never inherits a stopped,
  possibly drifted container's state.
- Rejected: `devcontainer up`'s reuse of a matching container (silently
  reattaches to whatever exists). "Up if needed" is `start` or a
  dispatcher's `ensure`.
- Code: `commands::run::claim_name`, `commands::run::warn_on_drift`

## Instance id

Each instance gets an `instance_id` at creation that never changes and no
other existing instance holds; containers, mounts, worktrees, services,
caches and history key on it, and the name is a display handle. A removed
instance's id is free again, so `rm` deletes what was made per instance.
Mechanism: [lifecycle](lifecycle.md#names-and-ids).

- Why: a rename moves nothing on disk or in the runtime.
- Rejected: the name as identity (a rename would move or orphan the
  container, mounts, worktree, history and Inbox threads); never reusing an
  id at all (needs a record of every removed id; cleanup on `rm` is enough).
- Code: `commands::run::unique_instance_id`, `commands::rename::rename_exact`,
  `commands::resolve_instance`

## Instance names

An instance name is `[A-Za-z0-9][A-Za-z0-9_.-]*`, at most 200 bytes, no
`..`, not ending in `.` or `.lock`, checked by `run` and `rename` alike
before anything is recorded. Mechanism: [lifecycle](lifecycle.md#names-and-ids).

- Why: the name becomes the instance id, which must be what a container
  name (`devsandbox-<id>`), a path segment (`.worktrees/<id>.folders`)
  and git's default branch (`sandbox/<id>`) take; a `/` would read as
  `<machine>/<instance>`. A name the runtime or git refused failed only
  after the provisional record, leaving a failed instance to `rm`.
- Why 200: room for `unique_instance_id`'s `-<i>` and the `.folders`
  suffix under a 255-byte file name.
- Rejected: sanitizing a bad name into a valid one (the user's name would
  silently differ from the instance's); each command its own rule (`run`
  and `rename` drifted: `run` checked nothing).
- Code: `commands::check_instance_name`, `commands::parse_instance_name`

## Record first, roll back on cancel

`run` records a provisional instance with a phase before any work. A
failure keeps it `failed` for `rebuild` or `rm`; only a fresh `run` that
was cancelled or stopped for an unapproved claim version rolls back, and a
`rebuild` never does. Mechanism: [lifecycle](lifecycle.md#phases-and-failure).

- Why: the instance can be watched and cancelled by name while it builds,
  and a kept failure keeps its build log and container to debug. An
  unapproved claim is an expected stop whose retry must find the name free.
- Rejected: recording at the end (invisible, uncancellable while it
  builds); cleaning up every failure (loses what you'd debug).
- Code: `commands::run::progress::on_failure`, `commands::run::progress::rollback`

## Approve before build

`run` and `rebuild` settle a feature claim's unapproved version before
`initializeCommand`, the services and the image build, not where the
claims are wired. Mechanism:
[images and features](images-and-features.md#credential-claims).

- Why: a refused or asked run otherwise waits through the whole build
  first, minutes for a real image, and a question asked after it finds
  the user gone. The check needs only the features' metadata, never the
  image.
- Rejected: moving the whole wiring before the build (its phantom files,
  listeners and env need the image's home and user); checking a placed
  instance early too (a round trip to the placer before every build; it
  stays at wiring); checking before `rebuild` removes the old container
  (a refused rebuild keeps its instance `failed`, as any other failure).
- Code: `commands::run::claims::approve_before_build`

## Drift by hash labels

Containers carry `config_hash` (the merged sandbox table minus host-side
keys applied without a recreate) and `build_hash` (dockerfile, local
feature contents and cached OCI feature digests) labels. `commands::drift_decision` is the one rule for
every site, and a missing label is never drift. Mechanism:
[rebuild and drift](rebuild-and-drift.md).

- Why: the label is the record, so no config history is kept, and old
  containers don't flap.
- Rejected: storing each container's config to diff (a second record to
  keep in sync); hashing paths (misses a dockerfile edit); a missing label
  as drift (every older container flaps). The build context isn't hashed:
  `rebuild --force`.
- Code: `commands::drift_decision`, `config::sandbox_hash`,
  `config::build_hash`, `config::sandbox_build_inputs`

## Registry features refresh on fetch, drift from the cache

Every OCI feature fetch checks the tag's layer digest against the cached
one and re-pulls when it moved, at most once per 5 minutes per tag (a
stamp beside the cache entry, shared across processes). The build hash
folds in the cached digests, read without network, so the first `run` or
`rebuild` that sees a new release makes every instance built from the old
one drift.

- Why: a mutable tag (`gh:1`) is how features ship fixes; a cache that
  never refreshed kept the first pull forever, and the drift check would
  have missed the move. The stamp keeps a burst of runs (`rebuild --all`,
  autostart) to one check; the drift read stays offline so the dashboard
  and `start` never wait on a registry.
- Rejected: checking only behind a flag (users don't know the cache is
  stale); a registry lookup in the drift check (network per dashboard
  refresh); refusing to run offline (a cached entry is still usable, so
  it warns).
- Code: `features::refresh`, `features::oci_features_fingerprint`,
  `features::refresh_oci`, `config::sandbox_build_inputs`

## Service scope

A service is `isolated` by default, one per instance on a per-instance
network; `scope = "global"` shares one per config root
([per runtime](#a-global-service-is-one-per-runtime)). Who references a
service is derived from `state.toml` and runtime labels each time, never
stored. Mechanism: [services](services.md).

- Why: isolation is the safe default and sharing an explicit choice; a
  derived reference can't go stale.
- Rejected: shared by default (agents corrupt each other's data); a stored
  refcount (drifts the moment a command crashes). The cost is a runtime
  listing per `gc`/`stop`/`rm`.
- Code: `config::ServiceScope`, `commands::services::service_refs`,
  `commands::services::gc`

## A global service is one per runtime

Instances on two runtimes that list the same `global` service get a
container each, on their own runtime's network, with separate data. `run`
prints a note when it makes a second one. Mechanism:
[services](services.md#on-several-runtimes).

- Why: no network joins containers of two engines, and an instance must
  reach its services by name wherever it runs. The note is there because
  the data isn't shared though the config says one per root.
- Why `gc` deletes nothing on a runtime it couldn't list, and takes an
  instance it can't ask about as running: a service's data lives in its
  container, so a wrong guess loses it, while a leftover waits for the next
  `gc`.
- Why `service rebuild` finishes one runtime before the next: a failure
  then leaves the other runtimes' instances with their service.
- Why a fixed host port taken by the other copy is an error: the config
  promises that port, and picking another would break it silently.
  `service rebuild` checks it before it removes a copy it couldn't remake.
- Rejected: refusing the instance (it can't run at all over a cache);
  reaching the other engine's copy through published host ports (needs a
  port per service and a route to the host from every container).
- Code: `commands::services::ensure_service`,
  `commands::services::second_copy_note`, `commands::services::Sweep`

## Service rebuild in place

`devsandbox service rebuild <name>` recreates a service and rewires running
sandboxes without restarting them, on every runtime; `run` and `start` only
warn about a drifted service. Mechanism:
[rebuild and drift](rebuild-and-drift.md#service-rebuild).

- Why: a service change shouldn't cost its sandboxes their processes and
  unpersisted state; only open connections drop.
- Rejected: recreating the sandboxes (that loss); `run`/`start` recreating
  a drifted service (no command silently replaces a service).
- Code: `commands::services::rebuild`, `runtime::Backend::wire_service_dns`

## Service names on podman

On podman a service's address is written into the sandbox's `/etc/hosts`,
ahead of the DNS that also knows its name.

- Why: aardvark-dns can stop answering when a container comes or goes on the
  network, and a sandbox then loses a database that is up.
- Rejected: waiting between containers, which doesn't prevent it; signalling
  aardvark-dns to reload, a process devsandbox doesn't own and can't reach
  on a remote engine; failing `run` when the file can't be written, since
  the DNS usually answers.
- Code: `runtime::names::hosts_script_of_reachable`,
  `Dockerlike::wire_service_dns`

## Native features

Features are fetched with `curl` + `tar` (OCI refs or local folders),
cached, and installed in a generated image laid out as the official CLI's;
their entrypoints are chained at build time, ending with the image's own
`ENTRYPOINT`. Mechanism: [images and features](images-and-features.md).

- Why: one static binary, no Node or registry dependency, and feature
  scripts still see what they expect.
- Rejected: the `devcontainer` CLI or an OCI client crate (heavy
  dependencies); run-time chaining as the CLI does (drops the image's
  `ENTRYPOINT`). The cost: no `dependsOn`, cached tags never refresh.
- Code: `features::download_and_extract`, `commands::run::image::entrypoint_wrapper`

## Feature lifecycle commands

Per hook, each feature's lifecycle command runs before the sandbox's own,
features in install order, each its own step stopping the chain on
failure; `start` and the boot hook run `postStartCommand`s the same way.
`start` takes them from the config's features as they resolve then, from
the feature cache only; one that doesn't resolve is warned and skipped,
the rest and the sandbox's own still run. Mechanism:
[lifecycle](lifecycle.md#materialize).

- Why: the devcontainer spec's order, so a feature's setup is there when
  the sandbox's command runs. Resolving on `start` matches how it reads the
  sandbox's own command from the config; cache-only keeps `start` off the
  network, and a feature that can't be read must not cost the sandbox its
  own `postStartCommand` nor fail a container already started.
- Rejected: recording the features' commands on the instance at `run` (a
  second source of truth beside the config, a state format to carry);
  fetching on `start` (network on every restart of a cleared cache);
  failing `start` on an unresolved feature; running the sandbox's first
  (a feature's setup missing when it runs).
- Code: `commands::run::lifecycle::hook_steps`, `commands::run::enabled_features`,
  `features::resolve_cached`, `commands::start::post_start_features`

## Host user identity

`identity = "host"` (the default) runs you inside with the host's uid/gid
as the adopted account (`remoteUser`, else `containerUser`, else the
image's `USER`), its name and home kept. A pure table turns the probed
runtime mode into a plan, applied at create in the container layer by
`devsbd identity apply`; `"image"` takes users literally. Mechanism:
[identity](identity.md).

- Why: the devcontainer user fields mean opposite things per runtime mode,
  so bind-written files came out root- or subuid-owned depending on the
  host; a create-time remap keeps one image good on every host.
- Rejected: literal users by default (kept as `"image"`); a build-time
  `usermod` layer (bakes the host uid in, breaks the cache); idmapped mounts
  (best effort instead: the image's `/etc/passwd`, else 1000:1000); adding
  `common-utils` implicitly (the config owns the image: root plus a warning);
  chowning a per-instance bind dir to the image user under `"image"` on a
  rootless runtime (a subuid-owned host dir the host user's `rm` can't
  delete: a warning instead).
- Code: `runtime::identity::plan`, `commands::run::identity::plan_for`,
  `commands::run::identity::probe`, `commands::run::facts::image_facts`

## Browser sandbox

The browser sandbox is kept where it can work: on docker, moby's default
seccomp profile, pinned, plus rules allowing `CLONE_NEWUSER` and
`CLONE_NEWPID` (`userns = false` opts out), AppArmor kept; the verdict is
checked in the real container and the sandbox-off knobs set only when it
fails; a root plan's browser runs at a non-root euid in a single-uid user
namespace. Mechanism: [identity](identity.md#tool-environment).

- Why: it keeps a renderer exploit away from the workspace and the agent
  and docker sockets, which agents browsing untrusted pages need most.
- Rejected: `--no-sandbox` everywhere (drops that barrier); AppArmor off
  (Ubuntu then strips the new userns' capabilities); Playwright's looser
  profile; checking in the canary (not the real profile and user); a
  separate browser uid (unwritable profile dirs, foreign-owned files).
- Code: `runtime::seccomp::profile`, `commands::run::tool_env::tool_env`,
  `devsbd::BROWSER_WRAPPER`

## Profile choice

Only the user chooses an instance's profile (`run --profile`, else
`last_profile`, else the first allowed; or a switch), never a control
request. A placed run's is chosen by that rule on the placer, where the
user typed, and sent to the worker as `--profile`; the worker never
chooses one. Only its name crosses machines, mapped by the opening host's own
`profiles.toml`; a member takes an open only for an instance it attached to
within `open::OPEN_ATTACH_WINDOW`, and a failed delivery is dropped.
Mechanism: [profiles](profiles.md).

- Why: a profile is a grant and a container's URL untrusted input; no
  container or member may run a command on another host, change a profile,
  or open pages on a desktop whose user never reached that instance. The
  placer keeps a placed instance's credentials and answers for it by its
  profile, so its choice must be the user's on the host they typed at,
  not a worker's `last_profile`.
- Rejected: a container choosing its profile; a worker choosing a placed
  run's (its `last_profile` isn't the user's); a command or config sent with
  the open (remote command execution); opens for any instance the sender
  names; falling back to the instance's host (the user isn't there).
- Code: `commands::run::profile::choose_profile`, `profile::choose_at`, `open::profile_to_send`,
  `open::open_argv`, `serve::attaches::Attaches::attached_out`,
  `serve::opens::route`

## GPU requirements

A GPU is asked for with the spec's `hostRequirements.gpu` only (on
services too, as an extension), and the backend's GPU support supplies the
flags. A required GPU that can't be had refuses the run before anything is
built; `"optional"` warns and runs without. A worker lends one only under
`[allow] gpus = true`. Mechanism: [lifecycle](lifecycle.md#gpus).

- Why: devcontainer.json configs keep working, and a sandbox missing its
  GPU fails later, further from the cause.
- Rejected: a `gpus` key or device selection (off the spec); `runArgs`
  pass-through (bypasses backend capabilities and lets arbitrary `--device`
  past `check_run`); the devcontainers CLI's warn-and-run when required.
- Code: `config::HostRequirements`, `commands::run::gpu::gpu_decision`,
  `runtime::Backend::gpu_support`, `worker_policy::Policy::check_run`

## Feature updates

A feature's update runs in a throwaway container from the newest features
image whose `devsandbox.updates` label lists it, under the sandbox's
identity plan and argv guards, with only the update's dir writable (every
sandbox mounts it read-only). The label written at build is the only
source. Mechanism: [images and features](images-and-features.md#running-an-update).

- Why: tools stay current without a rebuild, the update is trusted as much
  as the feature's `install.sh`, and each image runs its own updater.
  `from_label` checks the label like a declaration: it is the runtime's
  word and picks the dir the update writes. Update names share one
  namespace across an image's features, as the config and the CLI name an
  update alone.
- Rejected: sandboxes writing the shared binary (one changes what all run);
  running updates on the host (gives feature code the host); the feature's
  current metadata (an updater that moves breaks older images, and the
  build hash can't tell).
- Code: `commands::update::update`, `updates::to_label`, `updates::from_label`,
  `serve::updates::pass`

## Per-instance caches

A `caches` entry is per instance by default
(`shared-volumes/caches/<instance_id>/<dir>`, deleted by `rm`);
`scope = "global"` is the only way to share one, and `run` warns about each
global cache every time. Mechanism:
[mounts and state](mounts-and-state.md#what-run-mounts).

- Why: package managers trust their cache (cargo's `.crate`s, pnpm's mtime
  check, a `CARGO_HOME` `rustc-wrapper`), so a shared one lets one sandbox
  run code in all the others.
- Rejected: shared by default; sharing cargo's data subdirs only (both
  caches poisonable); a per-sandbox scope (its instances share `.git`
  anyway); seeding from an instance's cache (warm starts come from the
  daemon's [package store](../daemon/package-cache.md)).
- Code: `commands::run::mounts::resolve_caches`,
  `commands::run::mounts::global_cache_warning`

## Per-instance bind dirs

A per-instance bind source is the instance's (recorded in
`Instance.bind_dirs`, open to phantom files, deleted by `rm`) only when
this instance's `run` created it; one that already existed is left alone,
with a warning on every `run` and `rebuild`. A per-instance cache, by
contrast, is recorded whether or not its dir existed. Mechanism:
[mounts and state](mounts-and-state.md#what-run-mounts).

- Why: a cache holds only re-downloadable data, so adopting and later
  deleting a leftover one loses nothing; a bind dir may hold the user's
  own files, which `rm` would then delete.
- Why every run: build notes are replaced per run, so a warning given once
  drops out of sight while the dir still isn't the instance's.
- Rejected: adopting an existing bind dir; warning on the first run only
  (misses a failed first run, a mount added later, and a dir a failed run
  left behind).
- Code: `commands::run::mounts::bind_fate`,
  `commands::run::mounts::instance_bind_warnings`,
  `commands::run::mounts::resolve_caches`

An instance that leaves `state.toml` without `rm` deleting its dirs (a
lost or reset `state.toml`, a failed delete) is covered by a host-side
record beside `state.toml` (`bind-dirs.toml`):
`run` adds each dir it records, `rm` and the rollback drop one only once
it is gone, and `gc` reaps a recorded dir no instance could still mount:
none has its path in `bind_dirs`, its state key or its `instance_id`,
checked again against a fresh `state.toml` right before the delete. The
delete passes `rm`'s checks and never goes through a symlink. A missing
dir's entry goes only while its root still resolves: a moved or unmounted
root's dirs stay recorded and aren't reaped. An entry whose path became a
symlink or stopped resolving to itself is dropped after its warning.

- Why keep a missing dir under a gone root: an unmounted root comes back
  with its dirs, and dropping the entry would lose them for good.
- Why drop a symlinked or re-resolving entry: nothing behind it is safe
  to delete, so it would only warn on every `gc`.

- Why a host record: the container can't write it, so it can't point
  `gc` at a dir of its choosing, and it knows which dirs `run` made
  without trusting templates to find them.
- Why the key and id count: an instance re-created under the same id
  mounts the leftover dir as preexisting, unrecorded, and may hold its
  files.
- Rejected: deriving the dirs from the mount templates (a changed
  template loses track, and a `claude/${instance}` template makes every
  `claude/*` entry look per-instance, user data included); a marker file in
  the dir (the container can write it).
- Code: `bind_dirs::Record`, `bind_dirs::orphaned`,
  `commands::services::gc_bind_dirs`, `commands::rm::remove_bind_dirs`

## Bind source kind

A missing bind source is a file or a dir by its source as written, every
`${…}` read as a dot-free name, unless the mount's `sourceKind` says.
Mechanism: [mounts and state](mounts-and-state.md#what-run-mounts).

- Why: a substituted name isn't the config's to choose: an instance named
  `web.2` turned `${sharedVolumes}/claude/${instance}` into a file mounted
  over a config dir. The override covers what a name can't say (a dotted
  dir, an extensionless file).
- Rejected: guessing from the substituted path (the `web.2` file); refusing
  dots in instance names (names come from `--name`, the folder and quoted
  sandbox keys, and a dotted variable value would still break it).
- Code: `config::Mount::resolve`, `commands::run::mounts::ensure_bind_source`

## Read-only feature mounts

A feature makes some of its own mounts read-only by listing their targets
in `customizations.devsandbox.readonlyMounts`; each must be one of its
mounts. Mechanism:
[images and features](images-and-features.md#what-features-ask-of-the-container).

- Why: the devcontainer feature schema forbids `readonly` on a feature's
  mounts and feature repos validate against it, yet a feature sharing a
  `${sharedVolumes}` dir its tool trusts (an agent's skills or settings)
  needs it read-only in every sandbox, so one sandbox can't plant
  something that steers the tool in the others.
- Rejected: every shared bind read-only automatically (breaks features
  that share a writable cache or state dir); relaxing the schema
  (`readonly` on feature mounts fails the feature repos' CI).
- Code: `features::readonly_mounts`, `commands::run::image::feature_container_opts`

## Build log tee

`run`, `rebuild` and `start` tee fds 1 and 2 into the instance's build log
only when the CLI asked (`build_log::enable`), and on a terminal through a
pty the process owns. Mechanism:
[images and features](images-and-features.md#drift-and-logs).

- Why: the tee is process-wide fd surgery, so the daemon's in-process
  autostart pass, whose fds belong to `serve.log`, must not do it. The pty
  is the verb process's own so a daemon exit can't hang it up under a
  running verb. A stdout terminal with stderr redirected keeps pipes, since
  one pty would send the errors to stdout. Dropping the tee restores fds
  first so the copiers drain to EOF; a stop flag ends the wait when a child
  that outlives the command still holds the last write end or slave ref.
- Rejected: a "stdout goes to stderr" flag through every spawn site (misses
  the next one added).
- Code: `build_log::open`, `build_log::pty_size`, `build_log::copy`
