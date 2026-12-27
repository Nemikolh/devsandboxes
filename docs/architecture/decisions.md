# Cross-cutting decisions

The rules that shape the whole tool — state, security, config merging,
runtimes, machine-readable and coloured output, comments and these docs — each with why and what was rejected.

## Files are the truth

The container runtime is the source of liveness; host-side state lives in
files next to `state.toml` in the data dir (`state.toml`, `inbox.json`,
`forwards.toml`, `machines.toml`, `dashboard.toml`). The daemon holds only
what can't be a file (connections, running forwards, subscribers, in-flight
verbs); stopping it loses nothing, and its successor rebuilds from the files
and the runtime. Every command works without it: verbs fall back to running
in-process, `inbox` reads and mutates the store directly, and the daemon
starts lazily. Everything is named `devsandbox-…`, so it shows up in plain
`docker ps`. Mechanism: [overview](overview.md).

- Why: a daemon that owned state would make every crash, upgrade handoff or
  `kill` a data-loss event, and the CLI useless whenever it isn't running.
- Rejected: a daemon-owned database or in-memory registry as the single
  source of truth (that loss). The cost: two writers (daemon and CLI
  fallback) touch each file, so every store needs locked read-modify-write
  and atomic rename.
- Code: `serve::verbs_client::in_process`, `serve::client::connect`,
  `inbox::wire`

## Config is the security boundary

Host mount sources come only from the config file the user wrote (`caches`,
shell history, declared `mounts`), expanded from a fixed set of `${…}`
variables. No CLI flag, API parameter or control op adds a mount: `run`'s
per-invocation extras (`RunExtras`) are env and dispatcher ownership only,
the dispatcher's `--env` names are filtered, and control requests are
re-authorized against the config as it is now.

- Why: agents drive devsandbox from the host CLI and from inside containers;
  if any path could name a host path to mount, an agent could mount `~/.ssh`
  or `/` into a sandbox and the sandbox would protect nothing.
- Rejected: a flag or API parameter that adds a host path (reviewing the
  config would no longer be reviewing the attack surface). An agent with CLI
  access gets start/exec/stop, not arbitrary host access; a new host path in
  a container must go through a config field, and an ad-hoc mount means
  editing the config (which drifts the instance, see
  [drift by hash labels](instances/decisions.md#drift-by-hash-labels)).
  A sandbox's edit to the live config confirmed on the host, signed on
  top: niche (a sandbox working on devsandbox itself); the config's
  files bind read-only, edits happen on the host.
- Code: `commands::run::RunExtras`, `devsbd::control::denied_env`

## Extends merge

`extends = "a"` or `["a", "b"]` merges left to right with cycles detected:
tables recurse, **arrays concatenate**, scalars override. Mounts then
collapse to one per target, last entry wins, so a downstream table overrides
an inherited mount by re-mounting its target. Unknown keys are hard errors
(`deny_unknown_fields`). Mechanism: [config](config.md#extends-and-deep_merge).

- Why: a sandbox extending a template usually wants to add to its lists
  (mounts, extensions, services), not restate them; this is how a shared
  `template.base`'s services reach every sandbox that extends it.
- Rejected: JSON-merge "arrays replace" (forces every sandbox to copy a
  template's mounts to add one). The cost: nothing removes an inherited
  array entry, and a diamond (one template reached twice) duplicates
  entries. The merged table is what gets hashed for
  [drift](instances/decisions.md#drift-by-hash-labels).
- Code: `config::deep_merge`, `config::resolve_extends`

## Backend capabilities

Runtime differences are capability methods on one `Backend` trait, never
`if runtime == …` checks: docker and podman share `Dockerlike`, Apple has
`AppleContainer`. Commands ask a `supports_*` capability or call a
per-backend operation (`wire_service_dns`, stats parsing) and degrade (skip,
warn, fall back). Mechanism: [runtimes](runtimes.md).

- Why: the runtimes differ in real ways (Apple has no restart policy, no
  `--privileged`, no file binds, no `--cache-from`); adding a runtime should
  be implementing `Backend`, not editing every command.
- Rejected: scattering runtime-name checks through the commands (each new
  runtime or upgrade becomes a hunt). A few name checks remain where the
  difference is outside the runtime's API (VS Code specifics for
  `"container"`, a podman warning in `autostart::restart_decision`); keep
  them rare.
- Code: `runtime::Backend`, `runtime::Backend::supports_file_binds`,
  `runtime::Dockerlike`, `runtime::AppleContainer`

## Isolation is a requirement

`isolation` on a sandbox states the boundary around its container, never
which engine makes it. The engine is chosen apart from it (the sandbox's
`runtime`, else `DEVSANDBOX_RUNTIME`, else the host's default). A host whose engine can't
give the boundary refuses the `run`, saying why and, where there is one,
the fix. Mechanism: [lifecycle](instances/lifecycle.md#isolation).

- Why two questions: gVisor is an OCI runtime inside an engine, so one key
  listing `docker`, `podman` and `gvisor` couldn't say which engine runs
  it, and naming an engine says nothing about safety.
- Why refuse: someone who asked for gVisor trusts the sandbox with code
  they'd not run otherwise; a warning scrolls by, and the code runs on the
  host's kernel.
- Why `privileged` is refused with it: it gives the container the host's
  devices. A feature asking for it is refused too, not skipped, since the
  feature wouldn't work.
- Rejected: falling back to the ordinary runtime with a warning; counting
  Apple `container`'s VM as gVisor (the config names a specific boundary);
  accepting any runtime registered with docker by name (an unknown one may
  isolate less, or lose files at a stop).
- Why a refusal on Apple `container` names `runtime = "docker"` instead of
  switching to it: the engine is the user's choice, and the instance's volumes and
  services live there.
- `"none"` states the absence of a container, and is as exact: only the key
  gives it, never a missing runtime
  ([why](instances/decisions.md#no-container)).
- Code: `config::Isolation`, `commands::run::isolation::isolation_on`,
  `runtime::Backend::gvisor_support`

## gVisor is installed pinned

`devsandbox install gvisor` installs one gVisor release, named in the
source with its hash, and registers it with docker or rootless podman.
Mechanism: [runtimes](runtimes.md#installing-gvisor).

- Why pinned: a sandbox's boundary is the version the tests ran against, and
  a hash in the source means a changed download is refused. Updating it is a
  devsandbox release.
- Why a wrapper on podman: podman passes `--tty` to the runtime's `exec`,
  which `runsc` doesn't know, so no terminal opens. The wrapper drops it. It
  also holds the flags, so podman's config has one path in it.
- Why `--ignore-cgroups` there: a rootless `runsc` can't make its cgroup,
  and nothing starts without the flag. The price is that memory and CPU
  limits aren't enforced on those sandboxes.
- Why rootless podman only: it is the one CI tests. A rootful one would need a root-owned install, as docker does.
- Why the copies are checked again as root on docker: the unpacked files
  belong to the user until then, and any program of theirs could change one
  between the check and the copy.
- Why the root script is shown whole: only such scripts
  (`install::root`) are run as root on the host by devsandbox.
- Rejected: `runsc` alone, without its `gvisor-bin/` (no sandbox starts);
  the distribution's package or the latest release (another version on each
  host); replacing a working `runsc` that isn't ours.
- Code: `commands::install`

## An instance keeps its runtime

An instance records the runtime its container was created on, and every
call that acts on it uses that one. The sandbox's `runtime`, else the default
(`DEVSANDBOX_RUNTIME`, else the host's) only picks a new instance's.
`rebuild` recreates on the recorded one, unless the config pins another:
then it moves the instance. Mechanism: [runtimes](runtimes.md#pinning),
[moving](instances/rebuild-and-drift.md#moving-to-another-runtime).

- Why: the container, its volumes and its services exist in one engine.
  With the default deciding on every call, changing `DEVSANDBOX_RUNTIME` or
  installing docker on a Mac made existing instances look gone, and `rm`
  dropped their records while their containers stayed.
- Why an entry without `runtime` follows the default and is never filled in
  by a rewrite of `state.toml`: only creating the container shows where it
  is. The whole file is rewritten on any change, so filling it in would pin
  every such instance, in every project, to whatever default the writing
  process had. `rebuild` records it.
- Why the backend is passed as a parameter: a call that forgets it doesn't
  compile, where a global would silently reach the wrong engine.
- Why a pin moves it and a changed default doesn't: the pin is in the
  config, asked for by name on that sandbox; the default changes with an
  environment variable or an install. Removing the pin asks for nothing,
  so the instance stays.
- Why a move is refused with named volumes, and no flag drops them: they
  can't follow, and an empty volume of the same name looks like lost data.
  `rm` already deletes them, on purpose.
- Why isolated services' data takes a yes in a terminal, and `--force` isn't
  one: `--force` means "rebuild without drift", and scripts and dashboards
  pass it without a thought for data.
- Why the old container goes first, and the record changes only once the old
  runtime lists nothing of the instance: a record names one runtime, so
  whatever stayed behind would be out of `rm`'s reach.
- Why the pin is hashed like any other key, so that pinning an instance to
  the runtime it is already on reads as drift: leaving it out of the hash
  only then would need the instance's runtime at every place that computes
  drift, to save one rebuild in place.
- Rejected: an override of `backend()` per process or thread (one daemon
  acts on instances of several runtimes at once); looking for the container
  on every installed engine (slow, and two may hold the same name); moving
  an instance to the new default on `rebuild` (its volumes would stay
  behind).
- Code: `state::Instance::runtime`, `state::Instance::container_ref`,
  `runtime::of`, `commands::run::pin`

## A silent runtime doesn't make its instances gone

A container is `missing` only when its runtime answered without it. While
a runtime is down, slow or not installed, its containers keep their last
known status, or are `unknown` when it was never listed, and an error
names it; the default one is no exception. Mechanism:
[host poll](daemon/host-poll.md#several-runtimes).

- Why: `missing` invites acting on it. The dashboard's `s` on a missing
  instance rebuilds it, which removes a container that only couldn't be
  seen.
- Why each runtime has its own wait: an engine that hangs (a VM
  suspended, a socket nobody serves) would otherwise freeze the rows and
  bridges of one that works.
- Rejected: treating the default one's outage as its instances being gone
  (true of none of them); asking every installed runtime (a spawn per
  pass for engines nobody uses, and a container found by name on another
  isn't the instance's).
- Code: `snapshot::RuntimeView`, `serve::runtimes::Runtimes`,
  `state::Running`

## Exec umask

Every exec devsandbox starts in an instance runs its command with umask
022, and `devsbd daemon` sets 022 at start. Mechanism:
[runtimes](runtimes.md#exec-umask).

- Why: dockerd sets its own umask to 0, and `runc exec` only sets one when
  the OCI spec carries it, which docker never does. When dockerd spawns
  containerd itself (rootless docker), every exec inherits 0 while the
  container's first process gets runc's 022, so files created in a shell,
  by a lifecycle command or by an agent came out `0666`/`0777`, even on
  the bind-mounted host side.
- Rejected: `umask` in shell rc files (misses non-shell commands and
  `sh -c` probes); host daemon configuration (out of devsandbox's reach);
  keeping the inherited umask when it isn't 0 (the exec never chose it).
  Service-container execs keep the runtime's umask, since a service image
  may have no `/bin/sh`.
- Code: `runtime::EXEC_UMASK`, `commands::exec::exec_argv_with`,
  `commands::run::lifecycle`

## JSON output

Every `--json` payload devsandbox defines is wrapped as
`{"schema": 1, "data": …}` (`commands::SCHEMA`), bumped only on breaking
changes; two print someone else's document verbatim (`inspect --json` the
runtime's, `machine ls --json` the daemon's). Payloads reuse the structs the
dashboard and API use, so parity holds by construction. For a verb that
spawns children (today `run --json`), the process's own stdout is redirected
to stderr up front (`JsonStdout::capture`) and the document written to a
saved handle, so every child and stray `println!` lands on stderr.

- Why: external UIs and scripts need a stable shape and a stdout holding
  nothing but the document, yet `run` spawns children (image builds,
  `docker run -d`, hooks, git) that write to stdout.
- Rejected: threading a "stdout to stderr" flag through every spawn site
  (misses the next one added). `capture` must run before any child is
  spawned.
- Code: `commands::Envelope`, `commands::SCHEMA`, `json_stdout::JsonStdout::capture`

## Colour output

The CLI has one colour scheme: text is painted by meaning (`style::Role`),
never by colour, and every report, table and prompt goes through it. Each
stream decides for itself, first match wins: `--color always|never`,
`DEVSANDBOX_NO_COLOR`, `DEVSANDBOX_FORCE_COLOR`, `NO_COLOR`, `FORCE_COLOR`,
then a TTY whose `TERM` isn't `dumb`. Renders take the decided `Style`, so
tests compare plain text. `--json` is never coloured. A verb the daemon
runs writes to spool files, so the client decides for it (colour only when
both its stdout and stderr take it) and sets `DEVSANDBOX_FORCE_COLOR` or
`DEVSANDBOX_NO_COLOR` in the env it sends.

- Why: per-command colour picks drifted (the same state green in one table,
  yellow in another); stdout may be piped while stderr is a terminal; the
  flag and the `DEVSANDBOX_` pair must beat a `NO_COLOR` or `FORCE_COLOR`
  exported for every tool.
- Rejected: a colour crate (`anstream`, `owo-colors`) for a dozen SGR codes;
  a cargo-style `DEVSANDBOX_COLOR=auto|always|never` (the pair mirrors the
  names users already know); a `color` field on each verb request (the
  request env already carries the caller's, and reaches a machine's verb
  too).
- Code: `style::Style`, `style::Role`, `render::table`

## Prompt keys

CLI prompts (`src/ask/`) move with the arrows only, keep hotkeys only on
lists of at most `select::HOTKEYS` (3) choices, and let a list of more
than `filter::LONG` (5) take typed characters as a filter.

- Why: letters must mean one thing per list. On a long list a stray
  letter picking an answer is too easy, and the filter needs every
  letter; `j`/`k` would be a third meaning, and dropping them on long
  lists only would make navigation differ between lists.
- Rejected: `j`/`k` outside filtered lists (inconsistent); skipping the
  filter on lists that have hotkeys (the long lists that need it would
  lose it to one keyed choice).
- Code: `ask::select::keyed`, `ask::filter::Filter`

## Missing names

A verb that acts on one instance (`rebuild`, `start`, `stop`, `rm`,
`rename`, `exec`, `port`) takes its name as optional in clap and asks for
it when omitted: on a TTY a list (filtered to what the verb can act on:
`start` the stopped, `stop` the running, `rebuild` changed config first),
labelled the way the CLI takes a machine's (`box/web`, `@/web`); off one
clap's own missing-argument error (`missing_argument`, exit 2), so a
script fails as before and every such error looks the same. The pick runs
in `main` before routing and fills the name in, so a picked name is
routed and resolved as a typed one; `--machine m` lists `m`'s instances
and folds into the qualified name. `run` with no sandbox asks the sandbox,
then where to run it when more than one place can: this host, each
machine defining it, and `auto` (`--place`) when the fleet has a control
plane.

- Why: `run` already asked and the instance verbs didn't; a usage error
  rendered by clap for some verbs and by `anyhow` for others (`port`).
  Labels teach the qualified name; one fill point keeps the daemon,
  machine and in-process paths unaware of it.
- Rejected: a picker per verb in `verbs_client` and the in-process verbs
  (two places, and `exec`/`port`/`rename` never reach the verb client);
  `run`'s single list mixing `web` and `box/web` (where to run is a second
  question, and the placer belongs among its answers); listing the
  instances off a TTY (a daemon round trip only to fail).
- Code: `commands::target::fill`, `missing_argument`,
  `serve::verbs_client::run_target`

## Root config migration

Configs written for root-in-container are migrated in place, asked per verb
— an exception to the pre-1.0 no-migrations rule, at the user's request.
`${containerEnv:NAME}` resolves at create time (sandbox `containerEnv`, image
env, and for `HOME` the adopted account's home) and is allowed in mounts and
substituted in `containerEnv`/`remoteEnv`, beyond the devcontainer spec.
Findings name the table that defines each `/root` entry or root user, so a
shared template is fixed once; the fix is a layout-preserving `toml_edit`
rewrite guarded by a file hash. The choice is asked before
`run`/`start`/`rebuild`; off a terminal, `run` prints one warning line.

- Why: under `identity = "host"`, `target=/root/...` mounts land in a 0700
  dir the dev user can't reach and `remoteUser = "root"` defeats the model.
- Rejected: an automatic rewrite without asking (the per-verb prompt is the
  preferred, visible surface); rewriting YAML configs (edits are printed
  instead); leaving configs as-is (pre-1.0 forbids migrations, but the user
  asked for this one). A rewrite changes `config_hash`, so affected
  instances show drift and are named with the `rebuild` that fixes them.
- Code: `config_identity::identity_findings`, `config_identity::ops::migrate`

## Optimized crypto in dev builds

The dev profile (and so `cargo test`) compiles `curve25519-dalek` and
`sha2` at `opt-level = 3`; every other crate stays unoptimized.

- Why: unoptimized, each ed25519 verify takes milliseconds, and every fleet
  call verifies the membership log entry by entry, so signature checks
  dominated the debug test suite's membership, proof and link tests.
  `fleet::update::own_sha256` hashes the running binary (hundreds of MB in
  a debug build) in every daemon and `fleet-link` process: unoptimized
  sha2 takes seconds over it, slowing every link's handshake.
- Rejected: shrinking what those tests verify (they would no longer prove
  the log is checked); optimizing the whole dev profile (slower builds and
  worse debugging for every crate).
- Code: `[profile.dev.package.curve25519-dalek]` and
  `[profile.dev.package.sha2]` in `Cargo.toml`

## Small crypto and lean features

TLS and certificates run on `ring`: `rustls` (the broker's upstream TLS,
against the host's native roots) and `rcgen` (the member CA) take it
instead of their default `aws-lc-rs`, and the agent relay checks ecdsa and
rsa host key signatures with `ring` directly. Random bytes come from
`getrandom`, not `rand`. An image's trust bundle comes from
`webpki-root-certs`, the Mozilla set as whole certificates. Crates come
without the default features we don't use (`pulldown-cmark` without its
CLI and HTML output).

- Why: `ring` is small, pure Rust plus assembly, and cross-builds for every
  shipped target without a C toolchain beyond `cc`; one backend serves
  rustls, rcgen and the relay. A PEM bundle needs whole certificates.
  Unused features cost build time and binary size.
- Rejected: `aws-lc-rs` (larger, needs cmake and on some targets clang to
  build); `rand` (more crates for what `getrandom` gives); `webpki-roots`
  (trust anchors only, not certificates a bundle can hold).
- Code: `[dependencies]` in `Cargo.toml`, `broker::upstream`,
  `credentials::ca`, `credentials::trust`, `devsbd::agent_filter`,
  `serve::fleet::identity`

## Comments only at boundaries

Code comments are doc comments on boundary items (the daemon API's wire
types and `npm/devsandboxes/index.d.ts`, the helper protocol files shared
with `devsbd/`, the config schema, `test-utils`' macros), module headers
of at most 20 lines holding the module's contract and why, and functional
ones (clap help text, tool directives). A why or a contract anywhere else
is a test, a name, the module header, the area's architecture doc (how it
works) or a `decisions.md` entry (why it is so). `tests/comments_policy.rs`
checks it in `cargo test`: a plain Rust comment fails outright, and every
other exception is counted per file in `tests/comments_baseline.txt`,
which only a reviewed edit raises.

- Why: an internal comment goes stale silently, often restates the code,
  and stands in for the test or the name that would hold the same fact
  and fail when it breaks; a reader outside a module needs the boundary
  docs, a reader inside has the code.
- Rejected: comments that say why or state a contract, anywhere: they
  piled up (about 32,000 lines) and drifted from the code; no comments at
  all: the wire docs render as the API reference, clap's `///` is the
  `--help` text, and a module still needs its contract stated once; the
  rule as a skill alone: within two weeks of the sweep, the why it moved
  out piled into module headers (a quarter more lines, one over 100) and
  manifest and workflow comments, so the check counts them; a hard cap
  on every file at once: the existing excess shrinks through the baseline
  instead of one rewrite.
- Code: `tests/comments_policy.rs`, `.agents/skills/simplify-comments/SKILL.md`,
  `AGENTS.md`

## Decisions live with their area

The rules that shape an area live in its `decisions.md`, each entry the
rule as it holds today with why and what was rejected, edited in place: a
changed rule is rewritten, one that stops holding is deleted. History is
in git.

- Why: a reader needs the current rule in one place, next to the docs of
  the code it shapes, and the rejected alternatives so they aren't
  proposed again.
- Rejected: append-only ADRs: partial supersedes chained a rule across
  several records, none marked stale; one decisions file for the whole
  project: it grows with all history instead of with its area; a
  decisions section inside each area doc: it mixes why with how and
  grows the largest docs further.
- Code: `docs/README.md`, `tests/docs_links.rs`

## Shipped plans are deleted

A plan lives in `plans/explore/` or `plans/active/` while it is an idea
or work in progress. Once shipped, its content moves into the living docs
and its decisions into the area's `decisions.md`, and the plan file is
deleted.

- Why: a shipped plan goes stale as the code moves on, and every grep
  over `docs/` still finds it, so agents read outdated designs as
  current; git keeps it for whoever needs the history.
- Rejected: a `plans/archive/` folder skipped by convention: greps don't
  follow the convention, and it grew to about forty outdated plans.
- Code: `docs/README.md`, `AGENTS.md`
