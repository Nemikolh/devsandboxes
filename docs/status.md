# Status

The only place for project state: what's in progress, planned or parked,
and what doesn't work today. Living docs link here instead of keeping
their own limitations. Finishing a plan, parking an idea or fixing a
limitation means editing this file in the same commit.

- A **limitation** is a fact about today's code (verified, with a symbol
  to check). Its fix idea, if any, rides on the same line.
- A **parked** item is a feature nobody is building. **Planned** has a plan
  in `plans/active/`; a parked one may have an idea in `plans/explore/`.

## In progress

- **runtimes**: a sandbox's boundary and engine. Built: `isolation =
  "gvisor"` on a sandbox or template (on docker and rootless podman, set up by
  `devsandbox install gvisor`, refused where the host can't); `runtime` pins one to docker, podman or Apple `container`,
  `rebuild` moves its instances there, and placement picks a host that has
  it. `tests/two_runtimes.rs` runs docker and podman side by side. Next:
  `isolation = "vm"`, a VM per sandbox.
  → [plan](plans/active/isolation.md)
- **instances** (agents): background agents in their instance, driven
  from zidane's GUI through instance endpoints. Built: local endpoints
  (feature-declared, `endpoint.open`, `devsandbox endpoint`, wake on
  open; `caller: none` endpoints; command endpoints; `endpoint
  --listen`) and endpoints over the fleet (`devsandbox endpoint
  <machine>/<instance>`, `endpoint.open {machine}`, woken there too).
  Next: agent-to-agent reads (phase 3).
  → [plan](plans/active/background-agents.md)
- **instances** (caches): the package cache for `go` (proxy.golang.org)
  and `pip` (files.pythonhosted.org), so those caches start warm too.
  → [plan](plans/active/package-cache-go-pip.md)
- **credentials**: hosted MCP servers on a list devsandbox ships
  (Linear, Notion, Sentry, Cloudflare, Intercom, PayPal, Stripe,
  Atlassian), their tokens on the host and spent by the broker for every
  agent, with no agent config. Built:
  the claim contract (`bare` routes, replaced tokens, `authRoutes`,
  `insufficient_scope` refusals) and the host login (`mcp:` names,
  `resource`, a client registered per login, the pinned endpoints
  checked), native claims wired by `run` with no feature, with their
  skip conditions and `access.<kind>.enabled`, and the `mcp:linear` and
  `mcp:notion` claims, native in every sandbox, and the broker's record
  of replaced tokens with `run`'s, `rebuild`'s and `start`'s warning
  naming where to revoke them (not yet for a placed instance, whose
  calls are injected on the member that placed it), shown end to end
  by a docker test, and a login started in the sandbox captured by the
  host (step 5), on for both claims: the broker answers an agent's
  registration with a phantom client, the authorize URL the agent opens
  gets devsandbox's own client, registered from the host, and the
  agent's code exchange goes out with that client, is confirmed on the
  home and stored as `devsandbox login` would (a new credential granted
  to the instance's profile), the agent getting phantoms and its
  refreshes answered by the broker, and an agent's logout (a revocation
  on `/token`) refused whatever the grant, naming where to revoke the
  host's login, Codex's client metadata document client id accepted as
  the agent's, all checked live with zidane, Claude Code, `mcp-remote`
  and Codex. Step 6, the rest of the dynamic-registration servers, built:
  `mcp:sentry`, `mcp:cloudflare` (with a pasted Cloudflare API token
  too), `mcp:intercom` and `mcp:intercom-eu` (one per region, with a
  pasted Intercom access token too), `mcp:paypal` (a browser login
  only) and `mcp:stripe` (with a pasted Stripe agent API key too, its
  OAuth server another host, `access.stripe.com`, auth routes there),
  native and captured as the other two, and `mcp:atlassian`, native
  with a host login only (its OAuth server, `auth.atlassian.com`,
  serves every Atlassian app, so it isn't intercepted); each one's
  pinned endpoints checked against its live metadata, none yet
  checked live with an agent.
  → [plan](plans/active/mcp-servers.md)
- **credentials** (per profile, transition bridges, removed a few
  releases on): `devsandbox login --profile` still works, with a warning
  naming `N@P` (on an existing credential one `--profile P` is read as
  `N@P`), and a bare `devsandbox login N` off a terminal with several
  known profiles writes N's shared secret with a warning instead of
  being refused; `access ls --json` keeps each credential's `token`,
  `broken` and `expires` (its shared secret's) and `instances` and
  `answers` (all its secrets') beside the per-secret `secrets`; `run`
  and `rebuild` note once per credential whose shared secret serves
  several known profiles (or one and profile-less instances) that a
  sandbox's login on a profile now adds a profile secret where the
  shared one serves others (recorded in `state.toml`'s
  `profile_secrets_upgrade_noted`).
  `commands::login::legacy_profile`,
  `commands::login::unpicked_shared`, `commands::access::ls_json_legacy`,
  `commands::run::claims::profile_secrets_upgrade_note`
  → [plan](plans/active/per-profile-bridges.md)

## Planned

Order: the orchestrator interface (to plan), helper-rpc
steps 4-5 reporting to it, then the Inbox's removal with fleet step 13
rewritten for the orchestrator
([helper-rpc](plans/active/helper-rpc.md#order-across-plans)). The Inbox
is frozen: no new work on it.

- **machines**: the authority no longer a single point of failure: a
  recovery key made at genesis, a scoped, expiring delegation to the
  control plane (`members`, `configs`); then machine → node.
  → [plan](plans/active/control-plane.md)
- **machines**: fleet-wide `global` services: one container per signed
  root's service, reached from any member over the links.
  → [plan](plans/active/mesh-services.md)
- **machines**: peer links over mutual TLS instead of ssh (ssh kept for
  `machine add`'s install and first contact); routed streams on inner
  TLS. → [plan](plans/active/mtls-links.md)
- **web**: hand checks of the embedded Tailscale node on a real tailnet
  (macOS beside the App Store app; WSL2 with NAT, then mirrored
  networking; each paired from a phone, IPv6 included).
  → [plan](plans/active/web-tsnet.md)
- **credentials**: npm's registry with no feature. Wired in every
  sandbox with JS tooling, created by this release or later, unless the
  sandbox sets a proxy, CA, npm config or token that the wiring would
  override, or the host can't reach the registry the way the broker
  dials it. Wiring adds the broker's proxy env and member CA, and the
  registry is dialed from the host. `devsandbox login npm`, at any time
  with no rebuild, turns on private installs and fenced, asked
  publishes. Tarballs fetched without the credential (unscoped ones,
  scopes outside the read fence) are still cached. → [plan](plans/active/npm-registry.md)

- **helper**: daemon-owned runs (registry, run-state events, a `queued`
  state) with a restart policy (helper-rpc steps 4-5; run events go to
  the orchestrator interface, not the Inbox, so they wait on it), in the
  order of
  [helper-rpc](plans/active/helper-rpc.md#order-across-plans).
  → [plan](plans/active/helper-rpc.md)
- **machines**: the rest of the fleet, from fleet step 13: orchestrator
  children on any machine (re-scoped from dispatcher children, waiting on
  the orchestrator interface, see the order above), checkpoints and
  re-placement, nameless commands across the fleet, a sync layer for
  what git doesn't carry, control-plane handoff and a fallback control
  plane. What's built: [fleet](architecture/daemon/fleet.md),
  [machines](architecture/daemon/machines.md),
  [daemon decisions](architecture/daemon/decisions.md).
  → [plan](plans/active/fleet.md)
- **daemon**: Windows as a remote-only client of a machine.
  → [plan](plans/active/windows-support.md)
- **helper**: drop the host-side `lsof` fallback for a forward's listening
  process (`port::listening_procs`, `ForwardSpec.probe`) once the helper
  can answer for a service reached via an instance and pre-`PORT_INFO`
  helpers are gone; the helper's `PortQuery` is then the only lookup.
  → [forwards](architecture/daemon/forwards.md#routes)
- **helper**: run the ssh-agent relay once on Apple `container` on a Mac
  (built, never tested there).

## Parked

- **daemon** (handoff): a managed daemon's lame duck (`serve install`:
  the successor as the unit's new main process while the lame duck leaves
  its cgroup, `systemd-run --user --scope`, or a handoff without a
  restart); fleet links kept for their open routed streams at a drain
  (endpoints over the fleet, `CRED`), as bridges are.
  → [daemon role](architecture/daemon/role.md#drain); `serve::install::manager_start`

- **instances** (caches): pnpm hardlinks. The store and `node_modules` sit
  on different mounts, so pnpm copies every package into `node_modules`.
  Linking needs both on one mount. → `config::known_cache`
- **credentials**: GitHub App installation tokens (`as = "app"`,
  `login github --app`, delegated to workers): most users
  work in orgs where they can't install an app, so a narrow fine-grained
  PAT stays the way to keep gh's reach small. `as = "app"` and
  `github-app-manifest` logins parse and are refused.
  → [Broad tokens](architecture/credentials/decisions.md#broad-tokens); `credentials::tokens`
- **credentials**: GitHub Enterprise, self-hosted Sentry and non-GitHub
  git hosts (a home-side `upstreams` override, a claim per host), with
  config-supplied upstreams ([npm-registry](plans/active/npm-registry.md)
  step 11).
  → [Claims in feature metadata](architecture/credentials/decisions.md#claims-in-feature-metadata)
- **credentials** (MCP): a pasted Atlassian token for
  `mcp:atlassian`: Atlassian's MCP server takes a personal API token
  only as Basic auth (`email:token`), and the claim's one slot sends
  every login's token as a bearer, the browser login's included; a
  service account API key is a bearer and would fit, but needs an org
  admin to enable API-token auth; waits on demand.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- **credentials** (MCP): PayPal's sandbox-environment MCP server
  (`mcp.sandbox.paypal.com`): it runs its own OAuth server, so it is
  its own kind; waits on demand.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- **credentials** (MCP): Cloudflare's per-product MCP servers
  (`*.mcp.cloudflare.com`: observability, bindings, …): each
  authenticated one runs its own OAuth server, so each is one login
  and its own kind; waits on demand or on servers off the list
  ([mcp-servers](plans/active/mcp-servers.md) step 8).
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- **credentials**: devsandbox as an OIDC issuer, Anthropic's workload
  identity federation, an agent identity per process: no static secret
  at home, but nothing needs them yet.
  → [Built-in provider claims](architecture/credentials/decisions.md#built-in-provider-claims)
- **credentials** (github): `GET /gists/{gist_id}` reads a secret gist by
  its id under any credential that can, a broad one's included: a gist is
  in no repository, so the repo fence doesn't reach it.
  → [broker](architecture/credentials/broker.md#rest-lists); `broker::github::lists::NO_REPO_DATA`
- **credentials** (github): a fork-only commit read by SHA through an
  in-fence parent (REST `commits/{sha}`, `git/blobs/{sha}`, `tarball/{sha}`,
  `git fetch <sha>`) reaches a private fork outside the fence: a fork
  network shares one object store, and no GitHub API says whether a SHA
  is reachable from a repository's refs, so fencing it needs a ref walk
  per SHA. → [Fenced GitHub reads](architecture/credentials/decisions.md#fenced-github-reads); `broker::policy`
- **runtimes**: GPU CI: a job on a self-hosted GPU runner running a
  sandbox and a service with `hostRequirements.gpu` on docker, rootless
  docker and podman, behind a test gate of its own (the `CI` rule would
  fail every other job). → [GPU requirements](architecture/instances/decisions.md#gpu-requirements)
- **runtimes**: GPU device selection (some GPUs, not every one), other
  vendors, and GPUs under gVisor (never tried,
  [gVisor](architecture/runtimes.md#gvisor)).
- **machines**: `machine add` asking what this host lends too when it
  joins the target's fleet or starts one with it (today it only prints a
  `devsandbox machine allow` hint); `machine add`'s `--allow` flags name
  the target's allowances. → [GPU placement](architecture/daemon/decisions.md#gpu-placement);
  `commands::machine::own_allow_hint`
- **machines**: compacting superseded `Op::Build` entries out of the
  membership log; keeping the previous binary and rolling back when a
  pinned build can't link within some minutes; pinning a build made on
  another platform (`devsandbox machine build sign <path>`), for a
  mixed-platform dev fleet.
  → [Pinned fleet build](architecture/daemon/decisions.md#pinned-fleet-build)
- **helper**: opening files (`xdg-open report.pdf`): to the VS Code window
  attached to the instance, or the host's opener for a path in a
  bind-mounted workspace. Refused today (exit 3).
  → [in-container](architecture/helper/in-container.md); `devsbd` `open.rs`
- **dashboard**: an OSC 8 link clicked in the embedded terminal opening
  like a container's URL (the row's profile, `profiles.toml`); it never
  reaches the container. → [terminal](architecture/dashboard/terminal.md)
- **helper**: schemes beyond `http(s)` (`mailto:`, `vscode:`) behind a
  confirmation routed to the user (a permission request, as the broker's
  asks are).
  → [bridges](architecture/helper/bridges.md#opening-urls-kind-open); `open::decide`
- **daemon**: opening on every member attached right now instead of the
  last attach only. → [fleet](architecture/daemon/fleet.md#last-attach); `serve::opens::route`
- **helper**: more for `exec` sessions: a detach key (kubectl's
  `--detach-keys`, `ctrl-p,ctrl-q`, as the model), a read-only watcher
  attach (output only, no takeover), a bounded replay of what a session
  printed while detached, an opt-in idle timeout, and printing the
  `exec --attach` line when a client is displaced.
  → [Exec sessions](architecture/helper/decisions.md#exec-sessions); `src/devsbd/pty_session.rs`
- **helper**: interactive runs and untracked processes over `RPC`
  (`run.attach`, `proc.spawn`, `fs.write`), worktree stand-ins against a
  container's `git worktree prune`, container → host `RPC`.
  → [explore](plans/explore/helper-rpc-methods.md)

- **instances**: `checkout = "clone"` as the default, `"bind"` the
  opt-out. What must hold first: `devsandbox fetch` as quick as a commit
  landing in your checkout, and the disk a full copy per folder takes.
  → [A clone per checkout](architecture/instances/decisions.md#a-clone-per-checkout)
- **instances**: repeat-instance worktrees in a container volume instead
  of a host bind (ownership stops mattering, faster I/O on VM-backed
  runtimes; the host reaches them through `host_git` and the helper).
- **instances**: auto-mount a shared `.agents/skills` folder read-only into
  every instance. → [plan](plans/explore/agents-skills.md)
- **daemon**: `rename`, `profile`, `done`/`undone`, a local `gc`, `service ls` as daemon verbs
  (they run in the CLI process; the API has `instances.rename`/`instances.setProfile`/`instances.done`,
  and `gc` is a verb for `--machine m gc`).
- **npm**: typed verb helpers (`api.run(…)`); `ApiInstances` has only `list`.
- **config**: `runArgs` pass-through, `envFile`, secrets; `devsandbox init`
  scaffolding.
- **runtimes**: an E2B-compatible API served by devsandbox, and
  E2B-compatible clusters (sandbawks) as a backend or fleet member.
  → [explore](plans/explore/e2b-api.md)
- **machines**: VS Code on a remote row (`code` / the dashboard's `o`):
  Remote-SSH to the machine plus attach through its docker context, or
  Remote-SSH into the container through the helper; nothing depends on
  it. → `machines::cli::route`, `not_yet_code`
- **agents**: a Claude Code plugin under which every shell command and
  file edit Claude Code makes happens in an instance, with tools that set
  sandboxes up. → [explore](plans/explore/claude-code-plugin.md)
- **build**: splitting the `devsandbox` crate into layers so a change
  rebuilds less. → [explore](plans/explore/crate-split.md)
- **machines**: k3s-style join tokens as an alternative to ssh first
  contact. → [explore](plans/explore/join-tokens.md)
- **packages**: packuments kept by the daemon and revalidated upstream,
  so a new instance's cold install refetches no metadata bodies.
  → [explore](plans/explore/metadata-cache.md)
- **machines**: how resilient fleet state should be (single writer,
  opt-in Raft among always-on members, gossip for observed state).
  → [explore](plans/explore/mesh-state.md)
- **instances**: ideas from sandbawks: process checkpoints, idle pause,
  warm pools, clone, egress policy, not-ready signals for agents.
  → [explore](plans/explore/sandbawks-ideas.md)
- **instances** (host): for `isolation = "none"`: `logs`, extra `folders`,
  `autostart`, logins for lifecycle commands, a cut network.
  → [explore](plans/explore/host-sandboxes.md)
- **instances**: `.worktreeinclude.local`, `**`/`[...]` in `worktree-link`,
  read-only store mounts, an unlink/restore command, shared files served by
  `devsbd` from tmpfs.
- **forwards**: auto-detect listening ports (`/proc/net/tcp`); UDP;
  `portsAttributes`/`otherPortsAttributes`/`appPort`.
- **automations**: `devsbd boot` exec'ing into the daemon (it spawns it as a
  child today); a detached lifecycle form for long-running
  `postStartCommand` loops; `npx devsandboxes init dispatcher` scaffold;
  declarative `[automation.*]`; webhook sources; a "was held" branch mark.
- **helper**: `devsandbox agent <instance>` foreground relay; `O_NOFOLLOW`
  hardening of the outbox/runs shared dirs.
- **dashboard**: double-click/triple-click and keyboard selection; a
  clipboard fallback over ssh without OSC 52; copying a selection's markdown source; `--all`
  for `:stop`/`:start`/`:rebuild`; `:logs`/`:inspect`; progress for
  `services.rebuild`.
- **json**: raw-number cpu/mem (schema v2).
- **machines**: OS keychain backends for the member key behind `KeyStore`.
  → [Fleet authority](architecture/daemon/decisions.md#fleet-authority)
- **machines**: an agent grant counted as exposure (a granted member can
  ssh as the granter wherever its agent reaches; reports carry grants
  since step 10c, `fleet::graph::exposure` doesn't read them).
  → [fleet](architecture/daemon/fleet.md#exposure)
- **machines**: code transfer extras: a
  first send fetched from a reachable `origin` instead of the link; the
  ignored files a worktree wants (`.worktreeinclude`, `worktree-include`)
  carried with the snapshot; a config root that's a repo moved as one,
  so a `folder` inside it can be placed; fetch-back of `folders`
  entries; fetch-back from the dashboard.
  → [fleet](architecture/daemon/fleet.md#moving-code)
- **machines**: the dispatcher's code (`dispatcher/`,
  `dispatcher.config.mts`) is reached only through `postStartCommand`,
  so a signed config neither hashes nor ships it: an explicit include
  key, or left to box setup?
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `fleet::mesh::collect`
- **machines**: `start` of an instance whose config drifted only warns,
  on a signed config's copy too: refuse it there?
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `run::warn_on_drift` (from `start::start_instance`)
- **machines**: cutting config versions' bloat: fleet.md's long *Config
  versions* down to rules; `mesh.rs`'s two temp-then-rename writers
  (`mesh::store`, `write_in`) and two "TOML file or empty" loaders
  (`load_roots`, `load_installed`); `Installed.removed`, read by tests
  only. → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `fleet::mesh`
- **machines**: signing on a verb aimed at another machine (the local
  root bound to the remote root's name) stays for now; drop it?
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `daemon::sign_remote_config`
- **machines**: a self-defined canonical encoding for the config bundle's
  hash: it serializes the table with the `toml` crate, so a build with
  another `toml` version may stop matching a signed head.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `mesh::hash_parts`
- **machines**: a signed root's name is its path's last component as
  typed, not canonicalized, so two symlinks to one root are two names
  (each bound to the same path).
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `changes::sign_config`
- **web** (embedded Tailscale), to settle before v1: shipping Tailscale
  fixes once the dashboard runs its own tsnet node, frozen at the version
  devsandbox was built with. Whether a Tailscale bulletin touching tsnet
  commits us to a patch release (a rule in the `release` skill), whether
  devsandbox tells users they're behind (it has no update check today),
  and whether it refuses to start a node below a minimum version.
  → [web-tsnet](plans/active/web-tsnet.md#security)

## Known limitations

- A prompt's plain fallback (`TERM=dumb`, stderr not a terminal) fails
  the command on an answer that is neither a number, a hotkey nor empty,
  rather than asking again (`ask::parse_plain`).
  → [cli prompts](architecture/cli-prompts.md)
- A command on a machine with several roots and no default (no signed
  copy, no `~/.devsandboxes`) is refused: the CLI has no way to name a
  root on a machine, and the dashboard's remote rows still take the
  first listed root (`tui::remote::machine_root`; the snapshot's machine
  entries don't carry the default).
  → [machines](architecture/daemon/machines.md); `machines::default_root`, `machines::no_default_root`

### instances

- A terminal's reply to a query a program sends just before it exits (or
  one the terminal answers slowly) can arrive after `exec` has restored
  the host tty's echo, and is echoed as `^[[…` text; nothing flushes
  pending input when `exec` returns (`tcflush(0, TCIFLUSH)`), nor between
  a reconnecting remote exec's dials. → `commands::exec::exec_status`,
  `pty_client::dial`
- The host-overlap check on a new service network reads routes only on
  Linux (macOS: nameservers only), is skipped on Apple `container`, and
  never re-checks a network that already exists, e.g. one created before
  the check. → [services](architecture/instances/services.md#networks);
  `services::ensure_network`, `subnet::host_nets`
- `gc` counts only running (or in-flight) instances as live, so it reaps a
  stopped instance's isolated services; the next `start` recreates them
  empty. → [services](architecture/instances/services.md); `services::gc`
- `gc` looks at the default runtime, those the config root's instances are
  recorded on and those its sandboxes pin. What is left on another once its
  last instance is gone or moved (a global service, its network) stays until
  `gc` runs with `DEVSANDBOX_RUNTIME` naming it. `services::config_runtimes`
- An instance using a global service with a fixed host port can't be moved to
  another runtime while the old one's copy runs: the `rebuild` is refused,
  and that service's instances must be stopped and `gc` run first, which
  also removes the isolated services of every stopped instance.
  `run::pin::rehome`
- An instance's isolated services can't be moved with their data, only
  dropped, and only from a terminal on its machine: a dashboard or
  `rebuild` with `--detach` is refused. `run::pin::consent`
- A `rebuild` that moves an instance leaves its images on the old runtime,
  and any named volume several instances share.
  → [moving](architecture/instances/rebuild-and-drift.md#moving-to-another-runtime);
  `run::pin::rehome`
- A host whose default runtime isn't installed counts as one without a
  runtime for the dashboard's and CLI's hints and the daemon's lent roots,
  though a sandbox pinned to an installed one runs there. A bare `run` of
  one that a machine defines too goes to that machine; `@/<sandbox>` keeps it
  here. `runtime::installed::installed`, `verbs_client::choose_sandbox`
- With a global service on two runtimes, `logs`, `inspect` and the
  dashboard's Services tab show one container (a running one, the default
  runtime's first), and a `forwardPorts` entry on it forwards one per config
  root. On a machine, the dashboard's terminal opens the one its first user
  is on. A forward with no named instance may move to the other runtime's
  container when the instances running there change.
  `commands::container_backend`, `port::global_runtime`
- `rm`, `gc` and scheduled updates wait for a runtime that hangs instead of
  failing: only a runtime that answers with an error counts as down.
  `rm::preflight`, `services::Sweep`
- A drifted service is only warned about on `run`/`start`, and the warning
  suggests `gc` + re-run instead of `devsandbox service rebuild`.
  → [drift](architecture/instances/rebuild-and-drift.md); `services::ensure_service`
- Drift misses the build context; it needs `rebuild --force`.
  → [drift](architecture/instances/rebuild-and-drift.md);
  `config::build_hash`, `sandbox_build_inputs`
- Features: `installsAfter` only (no `dependsOn`,
  `overrideFeatureInstallOrder`); metadata `capAdd`/`init` ignored;
  `_REMOTE_USER` falls back to `root` without reading the image user; no
  BuildKit build contexts. → [images](architecture/instances/images-and-features.md);
  `features::install_order`
- A command endpoint that closes stdout and fails more than 500 ms later
  (`EXIT_WAIT`) isn't reported, and its stdout EOF reaches the host up to
  500 ms late. → [in-container](architecture/helper/in-container.md); `endpoint_server::run_command`
- `gc` reaps only per-instance bind dirs in the host's bind-dir record:
  dirs created before the record existed, and dirs under a config root
  that was moved or no longer resolves, aren't reaped.
  → [services](architecture/instances/services.md); `bind_dirs::orphaned`
- Feature entrypoints race lifecycle commands (nothing waits for e.g.
  dockerd after `run_container`). → [images](architecture/instances/images-and-features.md); `materialize`
- `start` reads features' `postStartCommand`s from the feature cache only:
  a feature gone from it (or a moved local folder, a broken metadata file)
  is warned and its command skipped until a `rebuild` fetches it again.
  → [lifecycle](architecture/instances/lifecycle.md); `start::post_start_features`
- The package cache serves npm (`npm`, `pnpm`, `yarn`) and crates.io only:
  `go` and `pip` caches download direct, per instance, as do private
  registries. → [package cache](architecture/daemon/package-cache.md);
  `config::cache_hosts`
- No package cache without the helper (`cargo install` builds) or off
  unix, nor while no daemon is reachable: downloads go direct, uncached.
  → [package cache](architecture/daemon/package-cache.md); `claims::wire`,
  `devsbd::proxy::handle`
- Past 128 open broker connections on one bridge, a new one waits up to
  5 s for a slot, then a package cache host's goes direct, uncached, and
  any other gets a `503`.
  → [in-container](architecture/helper/in-container.md#proxy-ports);
  `devsbd::broker::open`, `bridge::MAX_BROKER_HANDLERS`
- A package cache hit answers a whole `200`, ignoring `Range` and
  conditional headers. A blob filled from a peer is served as
  `application/octet-stream`.
  → [package cache](architecture/daemon/package-cache.md); `broker::packages::PEER_CONTENT_TYPE`
- A worker fills package cache misses only from the member that placed
  the instance, not from other peers.
  → [package cache](architecture/daemon/package-cache.md); `serve::fleet::packages::placer`
- The `cargo` cache replaces the image's `CARGO_HOME`: its `config.toml`
  is not read and `cargo install` binaries land off `PATH` (in the
  instance's cache `bin/`, the shared one for a global cache).
  → [mounts](architecture/instances/mounts-and-state.md);
  `config::known_cache`
- `worktree-include`/`worktree-link` apply to the primary repo only, not to
  `folders` worktrees; a `folders` entry that is a repo subdirectory is
  always bind-mounted; extra `folders` worktrees don't show in `--json` or
  the dashboard. → [worktrees](architecture/instances/worktrees.md);
  `materialize`, `folders::needs_worktree`, `RunRecord`
- Clones (`checkout = "clone"`) are unix only. A clone instance's
  `devsandbox fetch` is the CLI's only (the dashboard has none) and `rm`
  doesn't fetch it first; its refs are keyed by the instance's name, so
  after a `rename` they land under the new one. Ignored files (`.env`)
  aren't copied into a clone, and `.worktreeinclude` doesn't apply to it.
  → [worktrees](architecture/instances/worktrees.md#clones);
  `run::clone::seed`, `commands::fetch`
- Worktrees devsandbox didn't create stay unlocked (only
  `gc.worktreePruneExpire=never` covers them), and the lock file is
  writable from the container. → [worktrees](architecture/instances/worktrees.md);
  `lock_worktree`, `gc_keeps_worktrees_env`
- Host git checks a repo's git dirs and config, then runs: a container
  running at the same time can swap a file (a symlink, `gitdir:`,
  `commondir`, config) in between. Clones replacing worktrees would fix
  it; not planned ([A clone per checkout](architecture/instances/decisions.md#a-clone-per-checkout)).
  → [mounts](architecture/instances/mounts-and-state.md#host-git); `run::git::check_repo`
- Repeat instances and `folders` worktrees bind-mount the base repo's
  `.git` read-write, so one sandbox can rewrite another's branches and
  shared config, or plant code (`core.fsmonitor`, a `build.rs`) that runs
  in another sandbox on the same checkout (and in your own git on the
  host, below). Clones per instance would fix it; not planned
  ([A clone per checkout](architecture/instances/decisions.md#a-clone-per-checkout)).
  → [worktrees](architecture/instances/worktrees.md); `run::worktree::git_companion_mount`
- A sandbox's first instance binds your checkout read-write, `.git`
  included, so code in it can plant what your own git or editor on the
  host then runs as you (`core.fsmonitor`, hooks, `filter.*`, `.envrc`,
  project extensions), or point your git at another repo. The git guard
  is best effort: it sets aside what `host_git` refuses, hooks, worktree,
  submodule and gitlink pointers, URLs and remotes outside the fence's
  fork networks, changed included files, nested git
  dirs and an index git can't read moments after a sandbox writes them
  while the daemon runs (a planted path stays live for your git for the
  watch's debounce, `DEBOUNCE`, 200 ms, and the pass; a harmless write
  to a config file in that window is set aside with it), and with the
  daemon down, off unix (no daemon), for an instance past its watch cap
  (`MAX_INOTIFY_WATCHES`, 1024; on macOS `MAX_KQUEUE_WATCHES`, 256) or
  once the system's watches run out, and for one whose watch pass
  panicked (told once, until it next starts), only at `run`, `start`,
  `stop` and `rm`; a sandbox planting again and again is acted on by the
  watch `MAX_WATCH_ACTS` (20) times per 10 minutes, then only by those
  commands for the rest of the window; on macOS kqueue names no entry,
  so any change in a bound root runs a pass; nested git
  dirs in tracked dirs (check 8) and under a bound folder inside a repo
  (check 9's enclosing part) only at those commands and when an index
  changes; the watch doesn't watch `refs/`, `logs/` or `objects/`, so a
  symlink planted there waits for any other write the watch sees or the
  next command; turning `git-guard = false` back on takes effect at the
  next write under a watched root or the next command; an instance
  binding no `.git` (a folder inside a repo) is watched only once one
  appears there, at the host poll's next pass; a `.git` dir swapped for
  another dir (`mv .git .git-x && git init`) is only seen by the watch,
  and only while the dir it held open at its arm still exists (swapped
  while the daemon was down, the swapped-in dir is the one it holds); a
  checkout bound before the guard existed is recorded, whatever a sandbox wrote there,
  at its next `run` or `rebuild`, and
  left alone until then, and so is one whose first record failed (a
  warning at that `run`); a bound folder with no `.git` at its first
  `run` is recorded as such, and a `.git` made there later (a sandbox's
  `git init`, or your own) is set aside, and once `guard keep` puts it
  back it is held by path, never checked as a checkout. A `.git` or bare
  git dir under no tracked path (`node_modules/x/.git`) isn't found, nor
  one behind a tracked dir swapped for a symlink; one there at the first
  `run` is kept whatever it later holds; an index whose read times out,
  passes its size limit, finds no git to run or is refused is told, not
  checked, until a later pass reads it, and one held back by a finding
  in its git dir waits until that is set aside; an item too big to copy
  to the data dir's filesystem is left in place, told at each pass. A
  swapped root `.git` is set aside, and the git dir the watch holds open
  moved back only while it is under the same bound folder; moved
  elsewhere, or with no watch (the commands), you move it back by hand.
  The macOS kqueue layer is untested. A URL GitHub doesn't answer about
  (offline, rate-limited, past the checkout's hourly lookup cap, a
  private repo the instance's credential can't see) is set aside until
  `guard keep`; off unix no URL is looked up, so
  only fenced and recorded ones pass. Left open: a rewritten
  `branch.*.merge` (your `git push` then pushes another branch of the same
  repo, or one of the fork network check 6 passes, public when the network
  is); `.lfsconfig`, tracked so never set aside, whose `lfs.pushurl` or
  `remote.*.lfspushurl` makes your `git lfs push` upload to the endpoint
  it names; `.gitmodules`, whose URL `git submodule update --init`
  fetches before the guard sees it in your config; and data a sandbox writes
  in `.git` (`info/exclude`, refs, `shallow`, `FETCH_HEAD`, the index
  but for its gitlinks and paths) and the sequencer's todo, whose `exec`
  lines run on your `git rebase --continue` or `cherry-pick --continue`.
  What you add on the host after the first `run` (a key `host_git`
  refuses, a hook, a remote outside the fork networks, a submodule
  upstream adds) is set aside as a sandbox's would be, until you keep it.
  An item is asked about when a command covering its checkout ends on a
  terminal, and in the dashboard's Inbox; with no dashboard, one the
  watch set aside, or one from a `-d` or `--json` verb, waits for the
  next such command, or `guard keep` / `guard dismiss`. A newly found path is one
  more check. Hooks the sandbox sets
  stay in it (a manager's
  `.git/hooks` shims in the instance's own hooks dir bound over
  `.git/hooks`, husky's `core.hooksPath` moved into the instance's own git
  config), so your host git doesn't run them, but a git in the sandbox
  that doesn't read `/etc/gitconfig` (nix, conda, `GIT_CONFIG_NOSYSTEM`)
  or an image whose `/etc` isn't writable runs no moved `core.hooksPath`;
  on Apple `container` the hooks dir is bound at
  `/run/devsandbox/git-hooks.d/<n>` behind a `core.hooksPath` (so
  `pre-commit install` refuses there), which is unverified; under a
  worker policy there is no hooks dir, so hooks the sandbox sets are set
  aside as before, and so are those of a git dir whose path a mount spec
  can't carry and of the git dirs past the first 64; a recorded `hooks`
  symlink into a bound path (`.git/hooks -> ../.githooks`) gets no bind,
  so the sandbox writes the hooks there as it writes the work tree; a
  hook in a submodule git dir
  made after create is copied into the instance's dir only once the
  container exists, so one written before a `rebuild`'s create is only
  set aside. A checkout first given LFS in the sandbox pushes no LFS
  objects from the host until `git lfs install` there and `guard keep`,
  and a hook manager's hooks on the host are yours to install there.
  Hooks you had before the first `run` stay, and what they run from the
  work tree, drivers your own config defines (picked by a sandbox-written
  `.gitattributes`), `.envrc`, editor settings and build scripts stay
  code the sandbox can write and you run. Only a clone (`checkout =
  "clone"`, opt-in, the intended default:
  [worktrees](architecture/instances/worktrees.md#clones)) keeps your
  `.git` out of the sandbox.
  → [mounts](architecture/instances/mounts-and-state.md#git-guard)
- A checkout with no `.git` at its first `run` (recorded absent) never has
  origin fetched by the host, even after you run `git init` there.
  → [mounts](architecture/instances/mounts-and-state.md#trusted-origin);
  `git_guard::origin_trusted`
- Host checkouts run no filter driver, so LFS files in a worktree (or a
  fleet checkout) the host made are pointers until `git lfs pull` in the
  sandbox. A filter defined only under a global `includeIf` whose
  condition holds for some repo isn't found (the names are read outside
  any repo) and still runs there.
  → [mounts](architecture/instances/mounts-and-state.md#host-git);
  `run::git::neutral_filter_args`

### config

- Many devcontainer properties parse but are ignored with a warning at
  `run` (`runArgs`, `appPort`, `portsAttributes`, `workspaceMount`,
  `capAdd`, `securityOpt`, `overrideCommand`, `shutdownAction`,
  `hostRequirements` but `gpu`, `waitFor`, `secrets`, `userEnvProbe`,
  `overrideFeatureInstallOrder`, `name`,
  `customizations.vscode.settings`). → [config](architecture/config.md);
  `SandboxProperties::ignored`
- `extends` can't remove an inherited array entry; a diamond duplicates
  entries. → [config](architecture/config.md); `config::deep_merge`
- A sandbox's `access`: `branches` parses but nothing reads it (branch
  rules aren't planned), and `run` doesn't warn
  about `scopes` or `ask` a claim doesn't have.
  → [Pushes read to their command list](architecture/credentials/decisions.md#pushes-read-to-their-command-list); `config::Access`

### credentials

- `devsbd access wait` reports a request denied from its popup
  (`deny-once`) as `deny`, so an agent can't tell it from a kept deny
  (`asks::serve_wait`).
  → [broker](architecture/credentials/broker.md)
- Only the popups escape invisible formatting characters (bidi controls,
  zero-width characters: `exchange::visible`); `open::printable`, used
  by `access pending`, Inbox threads, refusals and `api::AccessRequest`,
  escapes control characters and whitespace only, so a bidi override in
  a repo, target or account can reorder what those show.
  → [broker](architecture/credentials/broker.md); `open::printable`
- Sentry's `sentry` CLI shows its own "permission denied" for a call the
  broker refuses, not the broker's reason; only `access.log` has it. The
  sentry claim takes any token prefix (its device-flow tokens have none),
  so an org token is stored unchecked.
  → [broker](architecture/credentials/broker.md)
- The org fence's ids are learned per call and cached in the daemon's
  memory, never pinned: an org renamed upstream stops matching until its
  new slug is edited into `credentials.toml` by hand.
  → [broker](architecture/credentials/broker.md#the-org-fence); `broker::orgs::Cache`
- An upgrade that changes a built-in claim (`anthropic`, `chatgpt`) reaches an
  instance only at its rebuild, with no prompt or warning: until then the
  broker serves the version it was pinned to at `run`, from the copy
  `credentials.toml` recorded then.
  → [providers](architecture/credentials/providers.md#how-a-feature-wires-a-built-in); `broker::policy::steps`
- A phantom file filled from the home's login (Codex's `auth.json`) is
  rendered at `run` and `rebuild` only: a `devsandbox login chatgpt`
  after `run` reaches it at the next rebuild (until then Codex logs in
  itself, the brokered login replacing the stored one), and `start`
  writes the recorded copy again, its JWT phantoms' `exp` from `run`
  (Codex refreshes once that passes, and the broker answers). After a
  brokered login in the sandbox, the record drops it: Codex keeps its
  own until the next rebuild renders it from the new login. After
  `devsandbox profile` switches an instance to a profile holding its
  own secret, such a file keeps the old secret's account (its id
  claims) until a rebuild, while the instance's calls use the new
  secret at once.
  → [images and features](architecture/instances/images-and-features.md#credential-claims); `credentials::instance::render_files`
- A profile renamed or dropped from the config leaves its
  `<credential>@<profile>` secrets in the store and `credentials.toml`,
  unused, until `devsandbox access revoke <credential>@<profile>`.
  → [profiles](architecture/instances/profiles.md#credentials); `credentials::home::resolve`
- Two claims of different kinds (a built-in's wiring and another feature's
  claim, or two feature claims) setting the same env var or phantom file
  aren't refused: both are applied and the last one wins. Only wirings of
  one built-in are checked against each other.
  → [images and features](architecture/instances/images-and-features.md#credential-claims); `commands::run::claims::wire`
- Recorded login flows are memory only (`broker::logins::Logins`): a
  daemon restart or upgrade between the open (or a device login's user
  code) and the exchange loses the flow, and that login's poll or
  exchange is refused; log in again.
  → [broker](architecture/credentials/broker.md#brokered-login)
- A sandbox can still phish a login: a URL it opens through a redirector
  or a look-alike host, or prints, reaches the provider's authorize page
  with its own challenge, and a code the user completes there is the
  sandbox's to redeem; only `devsandbox login <kind>` keeps the front
  channel off the sandbox.
  → [broker](architecture/credentials/broker.md#brokered-login); `broker::logins::rewrite`
- A brokered WebSocket's frames are neither masked nor scoped: an
  upstream echoing the injected token in a frame would reach the
  sandbox, and a session is one call however many turns it carries
  (per-message scope would need metering, which isn't planned). Its policy is the
  handshake's: a revoked scope, a new ask or a removed credential
  applies at the next handshake, at most `MAX_SESSION` (1 h) later, when
  the broker closes the session.
  → [broker](architecture/credentials/broker.md#websockets); `broker::websocket::pump`
- A brokered WebSocket still open at a daemon's drain runs in the lame
  duck and is cut when `LAME_DUCK_MAX` (10 min) passes, with no close
  frame: Codex sees its socket close mid-turn (a stream error it
  retries) or connects again at its next turn.
  → [daemon role](architecture/daemon/role.md#drain); `serve::daemon::lame_duck`
- An account whose `wham/accounts/check` names a
  `workspace_backend_origin` (`gov.chatgpt.com`, say) has Codex send its
  model calls to that host (`apply_workspace_routing`, its
  `model-provider/src/workspace_routing.rs`), which the `chatgpt` claim
  doesn't intercept: they leave uninjected and fail.
  → [providers](architecture/credentials/providers.md#chatgpt)
- Codex on a business, edu or enterprise ChatGPT plan fetches its
  workspace config bundle (`/backend-api/wham/config/bundle`) at start;
  `chatgpt` denies it, Codex retries it 5 times and then fails to load
  its managed requirements (its `cloud-config/src/service.rs`,
  `config/src/loader/managed_requirements.rs`).
  → [providers](architecture/credentials/providers.md#chatgpt)
- Codex's image tool (feature `image_generation`, on by default for paid
  plans) calls `/backend-api/codex/images/generations` and `/edits`,
  which `chatgpt` denies: the model can't generate images.
  → [providers](architecture/credentials/providers.md#chatgpt)
- Codex's best-effort calls are denied by `chatgpt`, each failing
  quietly: the apps MCP server (`/backend-api/ps/mcp`, so no connector
  tools), the installed plugins sync, the analytics events, a plugin's
  entitlement check (`/backend-api/accounts/verified_access`) and the
  security setup notice.
  → [providers](architecture/credentials/providers.md#chatgpt)
- MCP servers off devsandbox's list (any but the hosted Linear,
  Notion, Sentry, Cloudflare API, Intercom, PayPal, Stripe and
  Atlassian servers)
  keep an agent's own login
  in the sandbox, and so do those on the list with no host login.
  → [plan](plans/active/mcp-servers.md)
- On `mcp.linear.app`, `mcp.notion.com`, `mcp.sentry.dev`,
  `mcp.cloudflare.com`, `mcp.intercom.com`, `mcp.eu.intercom.com`,
  `mcp.paypal.com`, `mcp.stripe.com` and `mcp.atlassian.com`, a path
  off the claim's resource routes (Linear's
  `/mcp` and `/mcp/readonly`, Notion's, Intercom's and PayPal's `/mcp`,
  `GET /sse` and
  `POST /sse/message`, Sentry's `/mcp`, `/mcp/{org}` and
  `/mcp/{org}/{project}`, Cloudflare's `/mcp`, Stripe's `POST /` and
  `GET /`, Atlassian's `/v2/mcp`) goes uninjected: the
  server's `401` reaches the agent, and while a host login exists the agent
  can't log in itself there, the auth routes refused (but on
  Atlassian's, whose claim holds no auth routes).
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- No `mcp:atlassian` login started in a sandbox is captured: an
  agent's own login there goes to `auth.atlassian.com` as it came and
  keeps its token in the sandbox, used until a host login is granted,
  then replaced on `/v2/mcp`. Atlassian's `/v1/mcp` and `/v1/sse`
  (retired on 2027-03-01) aren't injected: an agent configured with
  them gets Atlassian's `401` and logs in itself at the legacy OAuth
  server on `mcp.atlassian.com/v1/`, even while a host login is
  granted.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Sentry serves each of its MCP paths as its own protected resource,
  while `devsandbox login mcp:sentry` and a captured login both ask for
  `/mcp`, whichever path the agent called: whether Sentry accepts a
  `/mcp` token on `/mcp/{org}` and `/mcp/{org}/{project}` is to be
  checked live.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Intercom serves its legacy `/sse` as its own protected resource
  (`https://<host>/sse`), while both Intercom logins ask for `/mcp`:
  whether Intercom accepts a `/mcp` token on `/sse` is to be checked
  live.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Intercom's MCP server answers any bearer at the transport level
  (`initialize`, the SSE stream) and checks the token only on a tool
  call, so a revoked or wrong host credential (a US login on an EU
  workspace) never gets the `401` that renews it or refuses it naming
  `devsandbox login`: the agent sees tool errors instead.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- PayPal serves its legacy `/sse` as its own protected resource
  (`https://mcp.paypal.com/sse`), while `devsandbox login mcp:paypal`
  and a captured login both ask for `/mcp`: whether PayPal accepts a
  `/mcp` token on `/sse` is to be checked live.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- PayPal's MCP server answers any bearer at the transport level
  (`initialize`, `tools/list`, the SSE stream), so a revoked or wrong host credential
  never gets the `401` that renews it or refuses it naming `devsandbox
  login`; where it checks the token instead (a tool call, likely) is
  unconfirmed.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- `mcp:stripe`'s resource routes, `POST /` and `GET /`, hold on
  `access.stripe.com` too, as a claim's routes hold on each of its
  upstreams: a call there with no token (a `404`) gets the host's
  Stripe token, sent only to Stripe's own authorization server, and
  one carrying another bearer has it replaced by the host's and
  recorded as a replaced token, so `run` may warn about a sandbox
  login to Stripe the sandbox doesn't hold.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Stripe ends an MCP OAuth session 14 days after it was authorized,
  refreshes included, so the host's `mcp:stripe` browser login stops
  renewing then: `devsandbox login mcp:stripe` again, or paste an
  agent API key instead.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- A Stripe agent API key set in an agent's own MCP config is replaced
  by the host's `mcp:stripe` credential while one is granted, and
  `run`'s warning about it names OAuth sessions, not the API keys page
  where a key is rolled or expired.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- PayPal's MCP docs name no page where an MCP grant is revoked: the
  `revoke` text names PayPal's *Permissions you've given*, where apps
  a PayPal account is connected to are removed; whether the MCP
  server's grant is listed there is unconfirmed.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Intercom's MCP server doesn't serve AU-hosted workspaces yet, so
  devsandbox ships no AU kind.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Intercom's MCP docs name no page where an MCP grant is revoked: the
  `revoke` text names Intercom's App Store, where a workspace's apps are
  uninstalled; whether the MCP server's grant is listed there, and
  whether uninstalling it ends the host's Intercom login too, is
  unconfirmed.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Sentry's MCP server reaches Sentry through one OAuth app for every
  client, so revoking that app in Sentry's Authorized Applications, as
  `run`'s warning about a sandbox's earlier login says, likely ends the
  host's `mcp:sentry` login too (unconfirmed): log in again after.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- Cloudflare's API MCP server reaches Cloudflare through one OAuth app
  for every client, so revoking it in Cloudflare's Connected
  Applications, as `run`'s warning about a sandbox's earlier login
  says, likely ends the host's `mcp:cloudflare` OAuth login too
  (unconfirmed): log in again after.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- A Cloudflare API token set in an agent's own MCP config is replaced
  by the host's `mcp:cloudflare` credential while one is granted, and
  `run`'s warning about it names Connected Applications, where OAuth
  grants are revoked, not the API Tokens page; with a pasted token as
  the host credential, a `403` for a token lacking access is reported
  as a missing OAuth scope.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- An Intercom access token set in an agent's own MCP config is
  replaced by the host's `mcp:intercom` or `mcp:intercom-eu` credential
  while one is granted, and `run`'s warning about it names the App
  Store, not the Developer Hub where an access token is regenerated.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- `devsandbox login mcp:cloudflare` after an `insufficient_scope`
  refusal asks for the same baseline scopes; whether Cloudflare's
  consent page then offers broader permissions while the earlier grant
  stands is unconfirmed (revoking it first may be needed).
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- A personal Atlassian API token (Basic auth) or service account key
  set in an agent's own MCP config is replaced by the host's
  `mcp:atlassian` OAuth credential while one is granted, so a tool
  Atlassian serves only to API-token auth, if any, stops working
  there, and `run`'s warning about it names Connected apps, not the
  API tokens page where a token is revoked.
  → [providers](architecture/credentials/providers.md#the-mcp-claims)
- `codex mcp list` shows Linear and Notion `Not logged in` in a sandbox
  whose host login Codex uses: Codex reads the status from its own
  store and the server's metadata, whatever its `GET /mcp` answers.
  → [providers](architecture/credentials/providers.md#codex)
- An MCP listening stream (`GET /mcp`, Notion's, Intercom's and
  PayPal's `GET /sse`, Stripe's `GET /`, Atlassian's `GET /v2/mcp`)
  silent for
  5 minutes is cut by the broker (`broker::upstream::IDLE`), in every
  sandbox wired for the MCP claims, logged in or not; whether each
  client reconnects is to be checked per client.
  → [plan](plans/active/mcp-servers.md)
- An auth route (`authRoutes`) matches the path as
  written: a spelling it doesn't match (`/token/`, `%74oken`) goes
  uninjected while a credential is granted, so a sandbox can still run
  its own login there; nothing of the host's credential reaches it.
  → `broker::policy::auth_route`
- A Console login brokered from Claude Code isn't usable: its API key
  comes from `create_api_key`, a `never` route of the `anthropic` claim;
  only a claude.ai login is.
  → [providers](architecture/credentials/providers.md#anthropic)
- `login --org` names the orgs of a new credential only: an existing
  one's `orgs` is edited by hand in `credentials.toml`.
  → [credentials CLI](reference/credentials-cli.md#credentialstoml); `commands::login::login_at`
- The broker speaks HTTP/1.1 only: intercept mode's ALPN offers only
  `http/1.1` (a client offering only `h2`, as gRPC does, fails the
  handshake), an `Upgrade` is refused (`h2c`, and a WebSocket but one to a
  route its claim's `websocket` lists in intercept mode), and upstreams
  are called over HTTP/1.1.
  → [broker](architecture/credentials/broker.md); `broker::intercept::ALPN`, `broker::head::HttpError::Upgrade`
- At a helper takeover, a client the old helper accepted in its last
  moment, or one held in `route_held` waiting for a bridge, sees only the
  old helper's bridges, which it sheds within `LAME_DUCK_TICK` (100 ms)
  unless a drained host's stream keeps them: such a client may get a
  `503` (or no agent). A third helper started in the instant between the
  lame duck releasing the pidfile lock and the adopter taking it binds
  afresh while the adopter holds the broker ports, and runs without them.
  → [in-container](architecture/helper/in-container.md#takeover); `devsbd::daemon::Bridges::shed`
- An outbox record in flight at a helper takeover may be sent by both
  helpers: thread records are idempotent on the host, but a plain
  notify record shows twice and an `open` opens twice.
  → [in-container](architecture/helper/in-container.md#takeover); `inbox::Inbox::push`
- A helper takeover restarts the gap's hold: the new helper never saw
  the drained host's bridge, so its agent and broker clients wait `HOLD`
  (1 s), not `GAP_HOLD`, for the successor host's bridge, and get a
  `503` (or no agent) if it attaches later.
  → [in-container](architecture/helper/in-container.md#takeover); `devsbd::daemon::Bridges::route_held`
- A daemon run by the service manager (`serve install`) gets no lame duck:
  a handoff restarts the unit (`systemctl --user restart`, launchd
  `bootout`), which kills the draining daemon with its kept streams.
  → [daemon role](architecture/daemon/role.md#drain); `serve::install::manager_start`
- A state-writing control op (`ensure`, `stop`, `rm`, `done`) still
  running `SETTLE_TIMEOUT` (4 s) after a drain's connections drained (an
  `ensure` building an image or making a worktree) makes that drain exit at
  once with no lame duck: every open stream is cut as before handoffs kept
  them. A container can cause the same on purpose: a `CONTROL` stream
  counts as writing from its accept until its request is parsed, and the
  request read waits up to `CONTROL_READ_TIMEOUT` (30 s), longer than the
  settle. Fix idea: refuse a write op parsed on a quiesced bridge instead
  of counting unparsed streams.
  → [daemon role](architecture/daemon/role.md#drain); `devsbd::bridge::Bridges::settle_writes`
- After a `shutdown` or an idle exit that leaves a lame duck there is no
  successor, so for up to `LAME_DUCK_MAX` (10 min) the container's agent
  and broker clients wait `GAP_HOLD` (5 s) for a bridge before failing,
  not `HOLD` (1 s).
  → [in-container](architecture/helper/in-container.md#broker-listeners); `devsbd::daemon::Bridges::route_held`
- During a handoff an agent or broker client finding no capable bridge
  waits up to `GAP_HOLD` (5 s) for the successor's; a drain that takes
  its whole `DRAIN_TIMEOUT` (5 s, serve.sock connections that hold) plus
  the successor's start and first poll outlasts it, and those clients get
  a `503` (or no agent).
  → [in-container](architecture/helper/in-container.md#broker-listeners); `devsbd::daemon::Bridges::route_held`
- `github-app-manifest` logins are refused (GitHub App tokens are
  parked). `credentials.toml`'s `members`,
  `approvers` and `delegate` parse and `access ls` lists them, but
  nothing acts on them (not planned); a claim's `mint` parses and
  nothing reads it; of
  `as`'s kinds only `user` works, `app`
  (installation tokens) refusing the run.
  → [login](architecture/credentials/login.md); `commands::login::choose`
- A pasted token's expiry comes from `login`'s `check` response, else
  only once a brokered call's response reports it (a claim with no
  `check`, or a check that failed), so `access ls` shows none before; the expiry notice's once-a-day limit lives in the daemon's
  memory (a restart may repeat it); a refreshed OAuth token isn't checked
  against the claim's `tokens.accept` (only `login`'s).
  → [credentials CLI](reference/credentials-cli.md#credentialstoml);
  `credentials::tokens`
- The read fence leaves metadata: `totalCount`, contribution counts,
  `pageInfo` cursors and rate-limit costs count what it pruned (search
  counts only ever count the fence's and public repos: any other search
  goes without the credential; a REST search's page is still shorter than its
  `total_count` when an entry's pin didn't resolve), and a private repo
  outside the fence shows as `null` where
  GitHub would say it doesn't exist; a pruned object is `null` even in a
  non-null field.
  → [broker](architecture/credentials/broker.md#graphql); `broker::github::prune`, `broker::github::lists`
- Under a fenced github claim a REST search scoped to the fence (`repo:`
  qualifiers naming only its repos, nothing widening them) goes with the
  credential; another issue, repository or commit search goes with it
  public-only (` is:public` appended), and a code search only when its
  other `repo:`s are public. The rest goes anonymous: a `q` naming a
  visibility, holding `OR`/`AND`/`NOT`, parentheses or a negated
  qualifier (`-label:x` too), anything GitHub might tokenize differently
  (other whitespace, `\`, stray quotes, `Repo:`), and a code search
  without `repo:` or with `org:`/`user:`: public results only, GitHub's
  10-a-minute anonymous search limit, code search refused (GitHub
  requires auth for it). A public-only search with a `repo:` naming
  a private repo outside the fence likely still answers whether the
  credential sees it (GitHub's `422` for a repo it can't; unverified).
  A GraphQL `search` must be
  scoped, else it's refused. A
  `query:` filter on one object's connection (`ProjectV2.items`,
  `Team.repositories`) isn't a search and its `totalCount` still counts
  what was pruned.
  → [broker](architecture/credentials/broker.md#rest-lists); `broker::github::search`
- A pull request's head `X:branch` passes when X owns a fence entry,
  even one outside the base repo's network, so X's fork in this network
  (outside the fence) can still become an in-fence pull request.
  → [broker](architecture/credentials/broker.md#the-repo-fence); `broker::policy::check_head`
- The read fence nulls objects, not the names next to them: a pull
  request's `headRefName`, `headRepositoryOwner` and REST `head.label` of
  a pruned private fork, a cross-reference's `url`, a REST object linked
  to another repository only by `url`/`html_url` or by a partial
  repository (`{id, name}`) stay; `*HTML` fields and hovercard messages
  can name a private subject; rulesets list conditions naming other
  repositories.
  → [broker](architecture/credentials/broker.md#graphql); `broker::github::prune`, `broker::github::scrub`
- A public repository outside the fence keeps its non-public parts
  (vulnerability alerts, collaborators, branch protection) in GraphQL and
  REST answers: the fence places objects by visibility, not by
  permission.
  → [gh](architecture/credentials/gh.md#the-type-graph); `broker::github::schema::class_of`
- The REST scrub never reads raw content: a `2xx` typed as one of
  GitHub's raw media types (a file, a diff, a patch, rendered HTML, an
  archive, an image) passes as sent, whatever it holds.
  → [broker](architecture/credentials/broker.md#rest-answers); `broker::serve::RAW_TYPES`
- The read fence leaves signals that aren't content: account-wide
  connection filters (`viewer.issues(labels:)`,
  `pullRequests(headRefName:)`, `filterBy`, `Organization.auditLog(query:)`)
  count pruned objects, a scrubbed answer keeps GitHub's `ETag` and
  `Last-Modified` (a poller sees hidden content change), and a
  `RepositoryTopic` fetched alone by node id is kept (topic names of
  private repos, the repo unnamed).
  → [broker](architecture/credentials/broker.md#graphql); `broker::github::schema`, `broker::serve`
- A folder's remotes are recorded at its first `run`, so a folder another
  sandbox can write (a shared mount) may be recorded from a `.git/config`
  that sandbox changed, widening the fence (unverified).
  → [fence](architecture/credentials/fence.md#recording); `commands::run::remotes`
- The repo fence isn't an egress fence: a push to an in-fence repo runs
  its CI workflows, with that repo's secrets and internet access, so code
  the sandbox wrote can leave through them.
  → [fence](architecture/credentials/fence.md#enforcement); `broker::policy`
- GitHub keeps a limited number of OAuth tokens per user, app and scope
  set and revokes the oldest, so `gh auth login` elsewhere and
  devsandbox's broad login can log each other out.
  → [gh](architecture/credentials/gh.md#the-claim)
- git under a git-host claim: no ssh host alias (`git@github-work:`)
  is rewritten to `https://` (the folder's record keeps the URL, not what
  the alias resolved to), so such a remote's push fails under key
  filtering (the boot check doesn't see it either); the system
  gitconfig copy is written only at create, under `/etc` (gits reading
  another sysconfdir, nix's or conda's, see only the env); when
  `remoteEnv` or `--env` sets git's `GIT_CONFIG_*`, every exec drops
  `gc.worktreePruneExpire`, and an `ensure` replacing the saved `--env`
  leaves `Instance::git_env` as `run` computed it. git clients that skip
  git's URL-scoped proxy (JGit, go-git, dulwich) send the phantom
  straight to GitHub, which refuses it. LFS is tested against
  the broker only, not end to end from a container.
  → [git](architecture/credentials/git.md); `credentials::git::entries`
- The CA variables point at
  the Debian bundle path when the image probe can't run (Apple
  `container`), where the install writes the Mozilla set plus the CA if
  that file is missing. A CA reissued by the broker itself (a host it
  covers on demand, `member-ca.toml` removed since the run) reaches a
  running container only at its next `start`. On an instance placed by
  another member, claims are wired and checked by the member that placed
  it over `CRED` (each `granted` or `none`), and its brokered logins
  (exchanges, refreshes, device logins, authorize opens) and its calls
  carrying a `granted` claim's phantom (its WebSocket sessions and LFS
  batches included), its LFS transfers and its `devsbd access wait`s
  are served there. A call or LFS transfer relayed there closes its
  connection to the worker's broker after its answer. A relayed LFS
  transfer's body gets 2 h of reading time in all
  (`placed::LFS_BODY_DEADLINE`): an object that takes longer to upload
  over the link is cut with a `408`. Its kept *this instance* answers on the placer are forgotten
  only with its placement entry (a failed run, an `rm` typed on the
  placer): an instance removed on the worker, or left pending, keeps
  its entry and its answers there. A wiring sent again from the worker's daemon that the placer refuses
  (an unapproved version) leaves every claim `none` until a `rebuild`,
  even once approved there. The placer is asked about approval only once
  the image is built, so a version it refuses stops the run after the
  build. Its base-URL claims, and
  every claim of one whose run carries no placement id, are skipped with
  a warning (`NOT_SUPPORTED_YET`; no shipped claim is base-URL).
  → [images and features](architecture/instances/images-and-features.md#credential-claims),
  [ca](architecture/credentials/ca.md#trust-in-containers);
  `credentials::instance::plan`, `commands::run::claims::wire`
- A placed instance gets no native claim: `run` skips devsandbox's own
  wiring there with a note, `access.<kind>.enabled = true` included
  (a feature wiring the kind still sends its claim to the placer).
  → [images and features](architecture/instances/images-and-features.md#credential-claims);
  `commands::run::native::skip`
- Permission requests: on a claim with `presence` ref forms (gh's), a
  signed push (`git push --signed`, a `push-cert`) is refused, so is a
  push of more than 10,000 refs or a command list over 4 MiB (a large
  `git push --mirror` or `--tags`), and a push refused once its command
  list is read whose pack runs past 128 MiB gets the refusal as git's
  text with its own status (`403`, `400` for a command list that
  doesn't parse), not a per-ref reason. A push held for its asks keeps
  its command list (git's is about 100 bytes a ref, at most 4 MiB) in
  memory while it waits; an instance holds at most as many calls as its
  bridge's 128 broker handler slots. A placed instance's worker waits on
  its placer's answer with no timeout of its own until the answer
  starts (a push asking for several refs is held for each in turn):
  only the placer's holds and the link's end bound it. An answer is
  kept for `devsbd access wait` in the daemon's memory only, so a wait
  started on the successor after the request was answered says
  `unknown` (the retried call still gets its grant). A held call keeps one of its bridge's 128
  broker handler slots and an `access wait` one of its 8 notify/control
  handler slots for as long as it waits. The GitHub
  repo fence is enforced on a fenced claim's `{repo}` and
  `/repositories/{id}` routes
  ([fence](architecture/credentials/fence.md#enforcement)) and on
  GraphQL mutations' `fence` inputs
  ([broker](architecture/credentials/broker.md#graphql)); of REST body-named
  inputs only a pull request's `head`/`head_repo` and a fork's
  `organization` are read (a fork into an organization is refused). A GraphQL input
  naming a renamed repo by its old `owner/name` is refused, not
  redirected (the body goes as sent). A fence entry's pin ([ids](architecture/credentials/fence.md#ids))
  is never dropped, not even by `access forget`: a repo deleted and
  re-created under its name stays outside its entry. A pinned repo
  renamed again is called by its previous name until the cached answer
  expires (1 h). Pushes in the fence get no branch
  or tag rules (not planned: GitHub's branch protection binds every
  client), and a push refused for its scope or fence at `info/refs`
  is a `403` with the reason as text; only on a claim with `presence`
  ref forms is one refused at its `git-receive-pack` request a per-ref
  `report-status`.
  LFS transfer handles live in the
  daemon's memory (a placed instance's in its placer's): a daemon restart
  between a batch and its transfers answers them 404, and git-lfs must
  be run again; an injected batch
  response that isn't JSON or is over the rewrite bound passes with its
  actions' headers (only the injected token masked); transfer adapters
  other than `basic` (tus, ssh) aren't rewritten. No token and registration
  endpoints a claim could mark (no claim field). A credential marked
  broken notifies no approver (approvers aren't planned). Policy reads no
  request body beyond an LFS batch's `operation`, a GraphQL request's
  document, a presence route's target or `draft`, a push's command list,
  and a pull request's or fork's creation body, and token-shaped response headers aren't stripped: only the injected value is masked. One
  upstream connection per call, no pooling. `access.log` shows nowhere
  (no dashboard view, nor in `access ls`).
  → [broker](architecture/credentials/broker.md); `broker::policy::decide`,
  `broker::serve::Service`
- `features/gh`: a route variable takes one segment, so a contents path
  deeper than four segments or a branch name with two `/` is `other`;
  `node(id:)` resolves no discussion comment, so replying to, editing or
  deleting one is refused, as are Projects (`gh pr create --project`)
  and repo settings (no scope maps `administration`). The test fixture
  mirrors the features repo's metadata and claim by hand.
  → [gh](architecture/credentials/gh.md)
- The agent relay's key filter under a git-host claim signs a named
  key's login with no confirmation (confirm-on-sign isn't planned). A
  destination key's forwarding hops
  aren't checked, only the login's own bind; an agent certificate isn't
  matched by its underlying key; ecdsa nistp521, `ssh-rsa` (SHA-1),
  certificate and security-key host keys can't bind.
  → [ssh-agent](architecture/helper/ssh-agent.md#key-filtering);
  `devsbd::agent_filter::Filter`
- VS Code on an instance with a claim: the `code` env overrides miss a
  window already open on the same folder (reused with its old env),
  windows VS Code restores or reopens itself, and the Docker credential
  helper, gpg and a copied gitconfig. A VS Code that wasn't running
  starts with the overrides, so its later local windows have no agent or
  git credential helper until it restarts. The running-windows check is
  Linux only: elsewhere such an instance always needs
  `--allow-credential-leak` (or a yes in the dashboard).
  → [ssh-agent](architecture/helper/ssh-agent.md#key-filtering);
  `commands::vscode::leak_overrides`, `commands::vscode::leak_refusal`
- `access.pending`, `access.decide`, `access.claimDecide`, `access.ls`
  and `access.revoke` take local clients only, and `login` and `access
  revoke` of a credential, a secret or a claim version (past a pending
  claim version's drop) are local commands with no API method, so no
  approver answers from another host (approvers aren't planned).
  → [placer as home](architecture/credentials/decisions.md#the-placer-is-a-placed-instances-home)
- `access revoke` of an OAuth credential leaves its token valid at the
  provider until it expires (no claim field names a revocation
  endpoint), and `access ls` shows no approval time (`credentials.toml`
  records none). → [credentials CLI](reference/credentials-cli.md#access-revoke);
  `commands::access::revoke_at`
- A credential's secret lives only in the file store: `source =
  "keyring"` and external stores (`op://…`) are refused (not planned).
  → [credentials CLI](reference/credentials-cli.md#the-file-store);
  `credentials::home::Source`
- `run`'s host-class warning fires only on a host that brokers a
  credential, and `access ls` marks neither it nor a shared writable
  bind; the `runArgs` refusals (another instance's namespaces or
  volumes, `--network=host` under a claim) wait for `runArgs` to reach
  the runtime. In a build
  without the helper, an ssh-agent fallback mount whose agent lives in
  `$XDG_RUNTIME_DIR` reads as a session socket.
  → [mounts](architecture/instances/mounts-and-state.md#what-no-bind-may-reach);
  `commands::run::binds`

### runtimes

- Apple `container`: no `--cache-from` (dropped with a warning), no
  `--privileged`, no restart policy (`autostart = "runtime"` acts as
  `true`), no file binds (feature file mounts skipped, no ssh-agent mount
  fallback), CPU shows `-`. → [runtimes](architecture/runtimes.md);
  `AppleContainer::supports_*`
- Apple `container`: `devsandbox update` doesn't look at its images (no
  dates to pick the newest by), and is refused when it is the only runtime
  in use. `commands::update::supported`
- GPUs: NVIDIA only, and every GPU (`--gpus all`, `--device
  nvidia.com/gpu=all`): no device selection, and `hostRequirements.gpu`'s
  `cores` / `memory` aren't enforced (warned). `GpuSupport::run_args`
- GPUs on rootless docker: the NVIDIA toolkit needs `no-cgroups = true` in
  the host's nvidia-container-runtime config, which `gpu_support` can't
  see, so without it the create fails at the runtime.
  `runtime::gpu::docker`
- GPUs on podman: CDI specs are looked for in `/etc/cdi` and
  `/var/run/cdi` only; containers.conf's `cdi_spec_dirs` isn't read.
  `runtime::gpu::PODMAN_CDI_DIRS`
- GPUs are checked end to end only by hand, on docker through CDI (a
  required GPU given, refused and an optional one warned without the
  spec); docker's `--gpus` path, podman and placement on a GPU worker
  have never run on a GPU host (no GPU CI). `run::gpu::gpu_decision`
- gVisor on podman: memory and CPU limits aren't enforced, since a rootless
  `runsc` runs with `--ignore-cgroups`.
  → [decisions](architecture/decisions.md#gvisor-is-installed-pinned);
  `commands::install::podman`
- gVisor on podman: connections to a port published with `-p` (`runArgs`) are
  reset. `forwardPorts` and `devsandbox port` go through the helper and work.
- `devsandbox install gvisor`: rootful podman, a remote engine and rootless
  docker are refused. aarch64 and podman versions other than 4.9 are
  untested. `commands::install`
- `devsandbox install deps`: bubblewrap by apt, dnf or pacman only, and its
  AppArmor profile on apt systems only. dnf and pacman are untested.
  `commands::install::bubblewrap`
- `devsandbox install deps`: one that a verb started by `autostart` or a
  wake lacks is only named in the log or the refusal, never offered.
  → [missing-deps](architecture/instances/missing-deps.md#not-offered)
- gVisor covers the sandbox's container only: image builds, feature
  installs and its services run on the engine's ordinary runtime.
  → [runtimes](architecture/runtimes.md#gvisor)
- `isolation = "none"` with `os-sandbox = false`: a process that detached
  itself (`setsid`, a daemon, a tmux server) isn't counted, and `stop` and
  `rm` leave it running. `on_host::found_in`
- `isolation = "none"`: what a lifecycle command or an `exec` without a
  terminal prints isn't kept, so there is no `logs`. `on_host::Kept::record`
- `isolation = "none"` on macOS: what is found there rests on a call Apple
  doesn't document (`sandbox_check`). `on_host::process::in_sandbox_of`
- `port-env`: when something else takes an instance's port later, only the
  dev server says so. `run::ports`
- `isolation = "none"` with `services`: a service or a `port-env` entry added
  to the config is for new instances. When the instance has other services,
  `start` makes the added one too, but with no port of its own. `services::given_ports`
- The same: the ports are published where the runtime runs, so an engine on
  another host (`DOCKER_HOST`) isn't reached on 127.0.0.1.
  `services::with_given`
- `isolation = "none"` on Windows: refused at `run`.
  `run::host::check_asked_here`
- Terminals on the host from a machine or a browser
  ([allowed by name](architecture/instances/lifecycle.md#terminals-from-elsewhere)):
  - On macOS, one started by the installed service has the service's
    permissions under Privacy & Security, not your terminal app's: a folder
    in Documents or Desktop may be refused there and open here (not tried).
  - On Linux, when `systemd-run --user --scope` doesn't work, a session ends
    with the service. `serve.log` says so. `run::host_session::scope_works`
  - It has the daemon's env, not your shell's: what your shell's startup
    files don't set is missing.
  - On macOS, after a machine's permission is withdrawn, what its `exec`
    without a terminal left in the background goes on, until `stop`.
  - The dashboard gives no permission and shows none: `machine ls` and
    `web devices` do.
- [The OS's sandbox](architecture/instances/os-sandbox.md) around
  `isolation = "none"`, on both systems:
  - The network is open, the host's own loopback ports included: what can be
    read can be sent. So an instance reaches another's services too, as every
    program here does.
  - Most of the home is readable, `~/.claude`'s history included, and so is
    the caller's env: a `GITHUB_TOKEN` exported in your shell is there.
  - Your own programs still act on what is in the folder: build scripts, an
    editor's workspace settings, a repository inside it with a `.git` of its
    own, and the state of a rebase or merge you go on with outside.
  - What is made after an `exec` started isn't covered in it: a new worktree
    or submodule, another config dir, on Linux also a login file or socket.
  - git can't write its config inside: `git push -u`, `git remote add`,
    `git submodule add` and `git config` fail, and deleting a branch prints a
    warning. A `git checkout` that changes a `devsandboxes.toml` in use fails.
  - A folder whose `.git` is a symlink, or a submodule's, is refused: what to
    protect isn't known. `places::Git::of`
  - rustup can't add a toolchain or component, such as one a
    `rust-toolchain.toml` names, nor uv a Python: install it outside first.
  - Global installs land in the instance's dir, off `PATH`, and go with it
    (`cargo install`, `go install`), or fail (`npm install -g`, `uv tool
    install`, `go install` with `GOBIN` set).
  - `~/.cargo/config.toml` isn't read when the folder is outside the home,
    nor is the config of a `CARGO_HOME` elsewhere.
    → [os-sandbox](architecture/instances/os-sandbox.md#cargo_home)
  - Caches devsandbox sets no variable for are read-only: Gradle's, Maven's,
    NuGet's, CocoaPods', and on macOS all in `~/Library/Caches` but Go's,
    pip's and Deno's. `os-sandbox-write` opens them. `caches::CACHES`
  - Each instance downloads its own packages, without the shared package
    cache. On Linux, tools that hard link from their cache copy instead.
  - npm warns of an unknown `store-dir` at each command: the variable is
    pnpm 10's. A later npm is to refuse such names.
  - What starts a sandbox of its own fails or needs it turned off: Claude
    Code's, SwiftPM's (`--disable-sandbox`), macro plugins in Xcode, on
    Ubuntu a browser's.
- The same, on macOS:
  - What runs in the iOS simulator is outside the sandbox. `run` says so
    where Xcode is installed. `os_sandbox::simulator_note`
  - `/private/tmp` and the user's Darwin temp and cache dirs are shared with
    every other program, less known sockets. `seatbelt::OTHERS_IN_TEMP`
  - Your other terminals' `/dev/ttys*` can be written to, not typed into.
  - What you allowed your terminal app under Privacy & Security goes for what
    runs inside: with Screen Recording it can take screenshots, and with
    Accessibility it could press keys in other apps (not tried).
  - `ps`, signing with a real identity and other uses of the keychain don't
    work; `DYLD_*` variables don't reach the program; one `exec` can't signal
    what another started.
- The same, on Linux:
  - Abstract unix sockets are reachable, an X server's among them: without
    its `XAUTHORITY`, but one that lets any local user in is a way out.
  - A `commondir` written to the git dir points your own git at another
    repository's config until the process that wrote it, or the next one,
    ends. `places::set_aside_commondir`
  - A file replaced outside, as `git config` does, is unprotected in the
    `exec`s already open: the new one isn't mounted over.
  - Only x86_64 and aarch64. A git dir whose `config` or `hooks` is a symlink
    is refused.
  - An interactive `sh` (dash) that isn't in a session, as in `exec app -- sh |
    tee log`, ends with exit code 2: its terminal is led from outside.
- Logins with `isolation = "none"`: git, `gh`, Claude Code and Codex only, and
  only in `exec`: lifecycle commands don't get them.
  → [host](architecture/credentials/host.md)
- Logins with `isolation = "none"`: a program that trusts only the keychain,
  or certificates of its own, fails TLS on the hosts of the logins wired in
  that shell (Anthropic's, OpenAI's login host and `chatgpt.com`, GitHub's
  API). Go programs built before Go 1.27 are among them on macOS.
  `access.<kind>.enabled = false` turns a login off.
- Logins with `isolation = "none"`: a user's `SSL_CERT_FILE` or `SSL_CERT_DIR`
  stands for the host's roots in every CA file made, so
  `REQUESTS_CA_BUNDLE` and `DENO_CERT` then hold no more than it does.
  `credentials::trust::host_roots`
- Logins with `isolation = "none"`: `gh` writes only to the instance's repos.
  Built with Go before 1.27 on macOS, or started through a script or a shim
  there, it isn't logged in at all. `run::go_build`
- Logins with `isolation = "none"`: Codex has a config dir of its own, so your
  `config.toml` and prompts aren't there. In the OS's sandbox the same goes
  for `gh`'s settings and aliases.
- Logins with `isolation = "none"`: a `codex login` made inside with no
  devsandbox login stays in the instance's dir until `rm`, readable to what
  runs there, and isn't brokered. `run::codex_home`
- `isolation = "none"` on macOS: Codex's own sandbox isn't expected to start
  inside ours, as one Seatbelt sandbox can't start another. Not tried.
- Logins with `isolation = "none"`: a GitHub remote written without `.git`
  keeps the user's ssh keys, which the OS's sandbox hides, when it is an ssh
  URL, or when a dotfile rewrites https to ssh; so does one naming a `Host` alias of `~/.ssh/config`.
  `credentials::host_logins::repo_entries`
- Logins with `isolation = "none"`: an `http.https://github.com/.sslCAInfo`
  of the user's own ranks the same as ours for git-lfs, which may then take
  either: with theirs, LFS in the fenced repos fails TLS. A plain
  `http.sslCAInfo` is fine. `credentials::host_logins::LFS_CA_KEY`
- Logins with `isolation = "none"`: when the daemon can't take its port
  back, shells already open lose https until a new `exec`.
  `serve::host_logins::HostLogins::bind`
- gVisor with services, on docker: a container docker restarts by itself (`autostart =
  "runtime"`, a reboot, a daemon restart) resolves neither service nor
  outside names until `devsandbox start`, since docker writes `/etc/hosts`
  and `/etc/resolv.conf` afresh; so does one started while its config
  doesn't resolve. A service that comes back at another address outside
  `start` and `service rebuild` stays unreachable by name until then too.
  → [services](architecture/instances/services.md#under-gvisor);
  `Dockerlike::wire_service_dns`
- gVisor with services in both scopes puts the sandbox on two networks at
  create, which docker takes from version 25 on; an older one fails the
  create. `run::isolation::network_args`
- gVisor: GPUs under it were never run (`hostRequirements.gpu` passes its
  flags all the same), nor were a bound host socket or a container runtime
  inside the sandbox. `run::isolation::isolation_on`
- gVisor: `runsc`'s registration on docker is checked at `run`, `rebuild` and
  `update`, not at `start`. One changed later to keep the root overlay
  drops the files outside mounts at the next stop.
  `runtime::gvisor::docker`
- gVisor: adding `isolation` to the config of a running sandbox leaves it
  running as it is until `rebuild` (`start` refuses it once stopped), and
  a `start` whose config doesn't resolve can't tell that it was asked for.
  `run::isolation::check_start`
- gVisor: Ctrl-D on an empty line doesn't wake a program that waits with
  `poll` before it reads a terminal in line mode (busybox `sh`'s `read`):
  gVisor's `poll` never reports it. A shell's own prompt, `exit` and
  programs that just read are fine.
- gVisor: `run --place` doesn't look at whether a machine has it; the run
  is refused there. `run::isolation::isolation_on`
- GPU count in the capacity report: unknown (`gpu.count` `null`) on any
  engine that isn't native Linux (a VM's or a remote engine's devices
  aren't seen here). `capacity::HostFacts::read`
- Exec umask: execs devsandbox doesn't start (VS Code's own `docker exec`
  and its servers, a plain `docker exec`) and service-container execs keep
  the runtime's umask, 0 under rootless docker, so files they create are
  world-writable. → [decisions](architecture/decisions.md#exec-umask);
  `runtime::EXEC_UMASK`
- Podman: a sandbox on its services' network can stop resolving outside
  names after a container starts or stops on that network, until the next
  one does. aardvark-dns 1.4.0 (podman 4.9, Ubuntu 24.04) sometimes stops
  answering when it reloads; seen with podman alone, where a pause between
  the two didn't help. No other version was tried. Service names are in
  `/etc/hosts` and keep working, except after podman restarts the sandbox
  by itself, when they are left to that DNS until `devsandbox start`.
  → [services](architecture/instances/services.md#on-podman)
- Podman: a stopped global service that another instance's `run` or `start`
  brings back at another address stays unreachable by name from the
  sandboxes already running, until their `devsandbox start` or a
  `service rebuild`: their `/etc/hosts` still names the old one.
  `Dockerlike::wire_service_dns`
- Podman: `autostart = "runtime"` restarts at boot only with
  `podman-restart.service`, which devsandbox never installs.
  → [runtimes](architecture/runtimes.md); `autostart::restart_decision`
- Identity: only rootful docker (CI's `test` job), rootless podman (CI's
  `test-podman` job) and VM-backed runtimes are exercised; rootless docker,
  rootful podman, SELinux relabeling and `--socket-gid` have never run.
  → [identity](architecture/instances/identity.md)
- Identity: a `workspaceFolder` or `folders` target under `/root` isn't
  rewritten by the migration (`config_identity::Kind::RootPath`, no edit);
  under `identity = "host"` it stays unreachable for the adopted account
  until fixed by hand. → [identity](architecture/instances/identity.md)
- Identity modals (dashboard): the listing doesn't scroll, so one longer
  than the screen is cut (`ui.rs` `draw_confirm_modal`); the offer reads a
  machine's root only when its rows carry un-acked notes, so a machine's
  unused templates show up only in that machine's own dashboard
  (`identity::offer_routes`).
- Identity prompt (CLI): with no daemon, `run` without a sandbox name
  doesn't prompt (the in-process pick comes after it; `run`'s warning
  still shows), and off unix nothing prompts (no verb client).
  → [verbs](architecture/daemon/verbs.md)
- Identity under SELinux on docker: `--mount` binds aren't relabeled (only
  podman has `relabel=shared`), just warned about. `identity::create_args`
- Identity probe: a failed probe isn't cached, so a remote `DOCKER_HOST`
  (always ambiguous, the canary can't see its files) re-runs the canary and
  falls back to `identity = "image"` on every `run`. `run::identity::probe`
- Identity: rootless podman assumes the adopted account is 1000:1000
  (`--userns keep-id:uid=1000,gid=1000`) when the image's `/etc/passwd`
  can't be read (no `sh` in the image) or lacks the account; another uid
  then only gets a warning from `devsbd identity apply --expect`.
  `identity::ASSUMED`
- Apple `container` never reads the image's `/etc/passwd` (no throwaway
  container), so `${containerEnv:HOME}` falls back to `/home/<user>` (or
  `/root`) whatever home the image gives the account.
  `AppleContainer::image_passwd`
- `${containerEnv:…}` in `workspaceFolder` and `folders` stays verbatim:
  they resolve before the image is built. `run::materialize`
- Identity on rootless docker: VS Code attaches as root without the plan's
  `HOME` (`Instance::home` reaches execs only). `vscode::launch`
- Tool env: `PLAYWRIGHT_MCP_SANDBOX=false` and `CHROMIUM_FLAGS=--no-sandbox`
  are unverified knobs (no Playwright MCP or Debian `chromium` wrapper
  was tested). `run::tool_env::tool_env`
- Tool env: the Playwright library keeps its sandbox off (it adds
  `--no-sandbox`) and skips the root plan's browser wrapper unless a script
  launches with `chromiumSandbox: true` and `executablePath:
  $DEVSANDBOX_CHROME`; no env var does it. `run::tool_env::tool_env`
- Browser wrapper: never run under rootless podman (one more userns level);
  its test runs a fake browser under docker. `devsbd/src/browser.rs` `run`
- `rebuild --reprobe` without config drift does nothing unless `--force`
  is given too. `rebuild::rebuild`

### daemon

- Popups carry buttons (Approve once, Deny, a click opening the Inbox)
  only on Linux with a session bus and a notification server that
  advertises actions; macOS and the `notify-send` fallback show them
  plain (`notifier::Notifier` is Linux-only).
  → [notifications](architecture/daemon/notifications.md)
- A request reloaded from `asks.json` at daemon start gets no popup:
  only the call that opens a request raises one (`Service::raise` on
  `Ticket::opened`). Its Inbox thread still answers it.
  → [notifications](architecture/daemon/notifications.md)
- Open Inbox needs one of the terminals `notifier::terminal::argv`
  lists; with none, popups offer no click. GNOME and mako dismiss a
  popup once it's clicked, so its buttons are gone after Open Inbox.
  → [notifications](architecture/daemon/notifications.md#open-inbox)
- The real-bus notifier test runs only by hand (`#[ignore]`,
  `a_popup_round_trips_through_a_real_session_bus`, needs
  `dbus-daemon`); CI runs the fake-bus tests only.
  → [notifications](architecture/daemon/notifications.md)
- Unix-only: the daemon and everything that needs it (dashboard, `api`,
  `machine`, `port`, `-d`, `--machine`, the ssh-agent relay). Off unix,
  verbs run in the CLI process. → [platform support](architecture/daemon/platform-support.md)
- An `endpoint.open` that wakes a stopped instance, local or on a
  machine (there the member's daemon starts it for the fleet stream),
  runs its `start` with that daemon's env, not the client's (an endpoint
  client sends none), and never signs a changed config on the authority; the client sees no
  progress while it waits, and a running instance whose helper never
  comes up answers `not-running` only after `endpoint_open::BRIDGE_WAIT`.
  → [client-server](architecture/daemon/client-server.md); `OpenWake::ensure_started`
- A machine endpoint's stream rides a fleet link, so it ends when a
  drain on either host stops that link (each daemon drops the links it
  dials at a drain; one the other end dials outlives it), unlike a local
  one, which its bridge's hold keeps through the lame duck. Parked with
  the fleet links kept at a drain, above.
  → [client-server](architecture/daemon/client-server.md#endpoint-streams); `machines::service::Machines`
- An `ENDPOINT` stream closed before any answer byte is `failed` with a
  hedged message: a member too old to advertise `caps::ENDPOINT` and a
  link or daemon gone mid-open look the same to the origin.
  → `fleet::endpoint::unanswered`
- An endpoint stream ends when both directions do: a client that closes
  while the endpoint server ignores EOF and stays silent leaves the
  splice waiting until the server writes or closes.
  → `endpoint_open::splice`
- Every live forward is an idle holder, so a running instance with
  `forwardPorts` or a saved ad-hoc forward keeps the daemon up forever.
  → [role](architecture/daemon/role.md); `Shared::holders`
- Each forward spawns its own bridge `exec` instead of sharing the
  instance's. → [forwards](architecture/daemon/forwards.md)
- Foreground `devsandbox port` forwards are invisible to the daemon, the
  Ports tab and the API, and vice versa. TCP only.
  → [forwards](architecture/daemon/forwards.md); `commands::port::port`
- The service injection route needs `/bin/sh`, root `exec` and a writable
  `/run` in the service image. → [forwards](architecture/daemon/forwards.md); `Planned::Inject`
- An adopted verb is tracked by pid only: a reused pid holds the daemon
  until that process exits. → [verbs](architecture/daemon/verbs.md); `InFlight::adopt`
- A CLI that loses its daemon mid-verb follows the build log from the
  start, re-showing streamed lines. → [verbs](architecture/daemon/verbs.md); `verbs_client`
- The startup autostart pass runs in the daemon process (no build log) and
  only walks roots with a recorded instance, so a root with `autostart`
  sandboxes but no instance never autostarts, dashboard open or not.
  → [host poll](architecture/daemon/host-poll.md); `Host::start`, `config_roots`
- The daemon doesn't enforce `hello`. → [api](reference/api.md); `serve::daemon::handle`
- With the event stream live and nothing watched, a host agent appearing
  without a `bridges.ensure` is noticed only within `QUIET_POLL` (60 s).
  → [host poll](architecture/daemon/host-poll.md#the-poll); `host::tick`
- Apple `container` has no event stream, so its daemon lists containers
  every `POLL` (5 s) even when idle.
  → [host poll](architecture/daemon/host-poll.md#the-poll); `Backend::events_argv`

### machines

- A program run by a reconnecting `exec m/x` (or a remote dashboard tab)
  that exits 255 reports 254: 255 is kept for ssh's own failure.
  → [machines](architecture/daemon/machines.md#the-cli-clirs); `commands::exec::reported_code`
- A local daemon exit (handoff, idle, shutdown) cancels a held non-`detach`
  remote verb (every CLI verb): there is no spool to adopt it by.
  → [machines](architecture/daemon/machines.md); `machines::forward::verb`
- Daemon-side ssh (each machine's link, `machine add`'s probe) is
  `BatchMode=yes`: passphrase-prompting keys fail; links over mTLS are
  [planned](plans/active/mtls-links.md).
  → [machines](architecture/daemon/machines.md#ssh); `fleet::transport::Transport::ssh`, `ssh::probe_argv`
- A CLI re-run reports its terminal's agent once (`machines.get
  {agent}`): a daemon that hands over while the ssh session runs leaves
  the machine's `AGENT` streams to the successor's own agent (or the next
  client's report). → [machines](architecture/daemon/machines.md#agent); `machines::cli::info_params`
- Every agent check on a machine a granting host serves `AGENT` to
  (`host_agent`'s liveness connect on `agent-link-<host>.sock` or
  `agent-route-<host>.sock`: each `Bridges::reconcile` of its daemon's
  poll) opens and closes a stream to that host's agent, a routed one's
  opening included. → [machines](architecture/daemon/machines.md#agent);
  `bridge::agent_live`
- Several hosts granting one machine agent each get an
  `agent-link-<host>.sock` or `agent-route-<host>.sock` there; processes
  there use the newest live socket (mtime), not their caller's.
  → [machines](architecture/daemon/machines.md#agent); `endpoint::agent_sockets`
- An introduction's proposal that fails at `machine add` (no path to
  the authority then; the add's answer says why) has no CLI verb to
  retry it: the member stays capped until `membership.propose {name}` is
  called on its introducer.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes);
  `machines::api::add`, `machines::changes::propose_introduction`
- A member only introduced (capped, not in the log) can't be removed with
  `machine rm`: the log has no key of it to revoke; it goes once its
  introducer is revoked. → [fleet](architecture/daemon/fleet.md); `machines::changes::revoke`
- Link reports (fleet step 10b.2) are versioned by their signer's wall
  clock in ms: which end of a link the graph believes is decided across
  two members' clocks, and a member whose clock went back after a daemon
  restart has its reports refused as older until the clock passes its
  last one (a peer's copy of its own last report moves it past only once
  received). The daemon's route sockets, and so every routed stream,
  follow it.
  → [fleet](architecture/daemon/fleet.md#link-graph); `fleet::graph::next_version`, `fleet::reports`
- [Exposure](architecture/daemon/fleet.md#exposure) takes either end's
  report of a link, so a link gone stays counted until both ends have
  reported since; a Machines tab row's `exposed via` follows a graph
  change at the next push (the next poll pass or machine change).
  → [fleet](architecture/daemon/fleet.md#exposure); `fleet::graph::exposed_workers`
- A routed stream doesn't fail over once open: a hop going down ends it,
  and its client opens it again.
  → [fleet](architecture/daemon/fleet.md#routed-streams); `fleet::routes::first_open`
- A member more than four hops away is unreachable (a routed stream's
  TTL). → [fleet](architecture/daemon/fleet.md#link-graph); `fleet::graph::MAX_HOPS`
- A capped (introduced) member can't rotate its key: the log has no key
  of it to rotate until the authority adds it.
  → [fleet](architecture/daemon/fleet.md#member-identity); `machines::changes::can_rotate`
- Fleets made before member identity (fleet step 10a) have no
  membership log: their links are refused until the fleet is made again
  with `machine add`.
  → [fleet](architecture/daemon/fleet.md#key-proof); `fleet::proof::Identity::load`
- `machine add` has no `--command`: it sets `command` only when it finds or
  installs devsandbox in `~/.local/bin` off the login `PATH`; a remote devsandbox
  anywhere else off `PATH` is set by hand in `machines.toml`.
  → [machines](architecture/daemon/machines.md#registry-machinestoml)
- `machine add`'s install copies this binary, so only to a machine of the
  same OS and arch (`install::platform_matches`); updating a devsandbox
  that's a symlink replaces the link with a file (`install::INSTALL`'s
  `mv -f`). → [machines](architecture/daemon/machines.md#install)
- Routed machines (no link of their own here) have no rows but the
  control plane's federated view's, one hop only (the machines the control plane itself links
  to), and a member watches its control plane federated only while one of its own
  watchers wants machines; a graph member the view doesn't list is a
  `machine ls` row with no roots, so the federated `sandboxes.list`
  doesn't ask it, and isn't on the dashboard's Machines tab, whose routed
  rows are the view's, `via` the control plane. A routed machine's forward is
  dropped by a sync once it's no routed machine (no path in the graph,
  not in the control plane's view).
  → [machines](architecture/daemon/machines.md#routed-machines); `snapshots::routed`, `snapshots::fleet_view`, `snapshots::merge`
- `machine control-plane` moves the role only ([control-plane swap](architecture/daemon/decisions.md#control-plane-swap)): the new
  control plane's federated view is the machines it links to, and a member watches
  its control plane federated only over a direct link, so a control plane off the routing
  centre (A in `A → K ← B`) shows fewer rows than K would, and B none
  of the fleet's; watches over routes are parked. A member whose only
  links go to a control plane that is down learns of a move only once one of them
  is back. Right after a move a link can drop twice (both ends cycle
  it: the authority after its push, the other end after its answer), so
  a call made then may fail once. Only the authority signs a move, so a
  control plane that is down can be replaced only while the authority is up; a
  fleet made without `--control-plane` has them on one machine, and with it down
  the role can't move (fleet plan step 18); a delegation is
  [planned](plans/active/control-plane.md).
  → [fleet](architecture/daemon/fleet.md#control-plane-mode); `machines::changes::follow`, `leave::After::ControlPlane`
- A grant for an inbound or routed machine takes effect there once this
  host's link report reaches it (pushed by the control plane or flooded by the
  links), then within a probe; while the report lists it, that machine
  probes this host every 2 s, a routed probe being a full routed
  opening, even while this host has no agent to serve.
  → [fleet](architecture/daemon/fleet.md#agent); `fleet::agent_routes`, `fleet::agent::PROBE`
- A verb this host forwards to a machine that reaches its agent through
  `agent-route-<host>.sock` (an inbound or routed machine) doesn't run
  with that socket as `SSH_AUTH_SOCK` (`Peer::agent` is only a dialed
  end's `agent-link-<peer>.sock`), so host git there doesn't use this
  host's agent; the machine's instances do (`bridge::host_agent`).
  → [fleet](architecture/daemon/fleet.md#the-trust-table); `daemon::Shared::fleet_peer`
- Remote rows live in memory except on a control plane (which reloads them from
  `remotes.json`): a fresh non-control-plane daemon shows a machine without rows
  until its link connects (machines seen via the control plane too, until it
  connects). → [machines](architecture/daemon/machines.md), [fleet](architecture/daemon/fleet.md#control-plane-mode); `snapshots::Remotes`, `machines::saved`
- `vscode` and `inbox` are refused for a machine's instances on the CLI;
  the dashboard's `o` on a remote row answers "not supported yet" (its
  `p` and the CLI's `port` work); nameless commands are local only; no
  default machine. → [machines](architecture/daemon/machines.md); `machines::cli::route`, `not_yet_code`
- A forward to a machine's service reached via an instance shows no
  listening process (the header's `helper: false` gives
  `ProcessLookup::None`; locally the `lsof` probe covers it).
  → [forwards](architecture/daemon/forwards.md#remote-bridges); `tunnel::remote_opener`
- A remote forward needs the machine's embedded helper to speak this
  devsandbox's frame protocol; a mismatch is the bridge's version-mismatch
  error ("update devsandbox on <machine>").
  → [forwards](architecture/daemon/forwards.md#remote-bridges); `bridge::mismatch_message`
- A remote forward to a machine whose link is down re-dials its tunnel
  socket after every `RETRY` gap (2 s), with no backoff, until it's
  removed.
  → [forwards](architecture/daemon/forwards.md#the-engine-forward); `forward::retry_gap`
- The npm client's `forwards.list(dir)` can't pass `machines` (the typed
  `call('forwards.list', {machines: true})` can).
  → [api](reference/api.md#forwards); `npm/devsandboxes/index.js`
- `logs --build --follow` on a machine's instance reads the machine's
  `build.log` by path, page by page: a new build rotating it mid-follow
  isn't followed into `build.1.log` as a local follow (which keeps the
  file open) would. → [api](reference/api.md#instancesbuildlog); `build_log::page_in`
- `inspect` on a machine's instance prints no browser sandbox line on
  stderr (it comes from the instance's record, which no API call
  carries).
  → [machines](architecture/daemon/machines.md#the-cli-clirs); `machines::cli::calls::named`
- A piped `exec --session <id>` on a machine's instance without a helper
  fails (its argv is the helper's session client) where a local one runs
  as a plain exec.
  → [machines](architecture/daemon/machines.md#the-cli-clirs); `machines::cli::pipe_mode`
- `--machine <m> ls` lists of a fleet root on `m` only the config roots
  its instances name (placed configs without an instance left don't
  show).
  → [machines](architecture/daemon/machines.md#the-cli-clirs); `machines::cli::calls::config_roots`
- Terminals on a machine's instances without a helper, and service
  terminals there, are a plain `exec -it` under a host pty on the
  machine: not resumable, a dropped link ends them (it kills the
  runtime's exec client; the in-container process may run on, as before
  resumable exec). → [fleet](architecture/daemon/fleet.md#pty); `fleet::pty::decide`, `fleet::pty::run_tty`
- The dashboard opens no terminal in a machine's global service that no
  instance there uses ("no instance on `m` uses service `s`"): a `PTY`
  service dial names the instance whose service it opens, and `exec
  --service` takes an instance name.
  → [terminal](architecture/dashboard/terminal.md#what-a-tab-runs); `tui::remote::service_argv`, `fleet::pty::service_container`
- The capacity report's soft caps (`member.toml` `[caps]`) are edited by
  hand (no `member.set` param), and measured against the whole host's memory and
  disk use, not what placed work takes; `cpus` caps nothing measured. The
  report rides the snapshots only while a root is watched (`capacity.get`
  builds it any time), and an Apple `container` host reports no cpus or
  memory.
  → [fleet](architecture/daemon/fleet.md#capacity); `capacity::over_caps`
- Under the worker policy a placed instance's plain `devsbd notify`
  messages (not threads, which need `inbox`) still reach the worker's
  Inbox and desktop.
  → [fleet](architecture/daemon/fleet.md#worker-policy); `inbox::decide`
- No command sets this host's member name (what the machines it dials
  know it by, `fleet-link --peer <name>`): it's `member.toml`'s `name`,
  set only through `member.set {name}` (API) or by hand, else the
  hostname's first label; a rename counts from each link's next dial.
  And a machine can't stop taking placed work while staying reachable
  (lending's `drain` went with it).
  → [fleet](architecture/daemon/fleet.md); `fleet::member::default_name`, `fleet::dialer::member_name`
- A verb from a linked host (on either end of the link) runs with the
  machine daemon's own process env (a systemd unit's or LaunchAgent's,
  not a login shell's), so `PATH` additions from shell profiles are
  missing (the dialer's verbs on the dialed end get the dialer's agent as
  `SSH_AUTH_SOCK` while its `agent-link-<host>.sock` answers; the dialed
  end's on the dialer get the daemon's own); fix: capture a login env
  once at the daemon's start.
  → [fleet](architecture/daemon/fleet.md#the-trust-table); `fleet::lent::admit`
- A member verifies against the release key its binary embeds: a new key
  reaches members only with a new binary, so after a rotation members on
  an older one refuse every newer release until updated by hand. A member
  with no release asset for its platform (an Intel Mac, a source build
  elsewhere) stays behind a published pin. A dev pin (from source,
  `cargo install` included) is taken only with `dev-builds = true` in
  `member.toml` (or trust `full`) and the pin's OS/arch, else the member
  stays behind; a mixed-platform dev fleet is built per platform by hand.
  A member taking dev builds waits for a link to a peer that has the pin:
  with none (the authority unreachable, no member on it yet) it stays on
  its build.
  → [fleet](architecture/daemon/fleet.md#versions); `build.rs` `stamp_build`, `fleet::update::decide`, `fleet::update::update`
- The authority pins every new binary its daemon starts on (each
  `cargo build` run once), so members taking dev builds hand off with
  each, and each pin adds a log entry (synced within `proof::SYNC_LIMIT`);
  a pinned build whose update path is broken strands them until fixed by
  hand. When the authority's kept copy of a dev pin is gone, its push
  fails and a member waiting on it redials every `PUSH_WAIT`; so does a
  host that can't hash its own binary (its `Hello` says `-`), which is
  never on a dev pin.
  → [fleet](architecture/daemon/fleet.md#versions); `machines::changes::sign_build`, `fleet::update::pushes`, `fleet::update::keep_build`
- A member whose update to the pin fails drops the link at each dial: a
  peer that dialed it sees the reason as its row's error (ssh's stderr
  tail), a peer it dialed only sees the inbound machine come and go (the
  reason is in the member's `machine ls` and `serve.log`).
  → [fleet](architecture/daemon/fleet.md#versions); `fleet::dialer`, `commands::fleet_link::run_peer`
- An inbound machine lasts while its link is up: when it goes (a
  laptop asleep, its network down) its rows and its forwards on this
  host go with it, not kept as `unreachable`, and come back (forwards
  not) when it dials again.
  → [machines](architecture/daemon/machines.md#inbound-neighbors); `forwards::Known`
- A member removed while unreachable (`leave` `unreachable`) keeps its
  `control_plane` and its registry entries; its links are refused once the peer
  holds the revoke, and it never takes a log that revokes it except from
  a push (`fleet.sync`). `machine rm` it again on the authority once it's
  reachable, or run `machine rm <its name>` on it.
  → [fleet](architecture/daemon/fleet.md); `machines::leave::rm`
- Members the control plane reaches by no path (no link up, no path in its link
  graph) keep their registry entry for a removed member: `fleet.forget`
  goes once, to the control plane's machines and its routed members. The revoke
  reaches them (a push, or their next link's head comparison), so that
  entry's link is refused.
  → [fleet](architecture/daemon/fleet.md); `machines::leave::remove`
- A member that leaves (`machine rm <itself>`) is forgotten by the other
  members only once the authority approves its proposed revoke; until
  then only the control plane drops its entry.
  → [fleet](architecture/daemon/fleet.md); `machines::leave::rm`
- Placement's `has_image` reads only watched roots' snapshots (this
  host's while watched, a machine's last pushed; a routed machine has
  none, so never has the image), and `has_repo` is never
  filled (no repo locality yet).
  → [fleet](architecture/daemon/fleet.md#in-the-run-verb); `fleet::placed::candidates`
- Only `run --place` is placed, and only by the daemon's `run` verb: a
  `run --place` with no daemon to reach and `--in-process` runs stay
  here, with a note; the dispatcher's children aren't placed yet (fleet step 13). A
  control plane (`control_plane = "self"` in `member.toml`) places its own; a member's is
  placed by the control plane (`fleet.place`, up to 2 s for the dial and 6 s for
  the answer) among the machines both the member and the control plane reach (a
  link or a route), and runs on the member with a note when the control plane
  can't be reached. On a control plane every connected machine is a candidate (ssh
  and inbound), and every routed one a path reaches, each asked a
  `capacity.get` (2 s at most) first.
  The placing host's `state.toml` doesn't record a placed instance (it's the
  machine's, seen as `<machine>/<name>` in federated views; fleet step 13).
  Moving the
  code runs before the forward and isn't cancelled by a hang-up or Ctrl-C
  meanwhile (the run, once forwarded, is). A new `--branch` starts at the
  source checkout's branch tip, not `origin/HEAD` as run in place; a
  `--base` or `worktree-base` naming an `origin/…` ref fails on the
  worker (its checkout has no remote).
  → [fleet](architecture/daemon/fleet.md#in-the-run-verb); `fleet::placed::start_point`
- A placed `run` moves each folder's committed and uncommitted work
  from its checkout on the placing host, no remote needed: the branch
  and a snapshot of the working tree (untracked files included, ignored
  ones not, nor the `.worktreeinclude` ones a worktree wants), or a
  requested branch that isn't checked out as committed. A detached
  `HEAD`, a `folder` inside the config root (the root travels as a tar
  without `.git`), a `folders` entry with a `${…}` variable or outside
  the root but not a checkout doesn't move. `folders` entries inside the
  root travel in its tar without their `.git`. The root's tar skips
  `.git`, `.worktrees`, `shared-volumes` and `shared-files` but not
  git-ignored files, and a symlink pointing out of the root refuses it.
  On the worker, a checkout no instance mounts is recut to what was
  sent, its snapshot applied; one an instance mounts keeps its working
  tree and its branch unless it can fast-forward cleanly, so a new
  worktree there may start from the older tip; two placements of one
  root at once can both see it unmounted (the instance is recorded only
  once it runs), so the second may recut it under the first. A repeat send
  carries only what the worker lacks (`code.haves`: a root it has isn't
  sent again, a bundle goes `--not` its cache's tips), but a first send
  goes whole over the link. A repo with no commit yet gets
  `refs/devsandbox/root` once and keeps it. The worker's cache per repo
  under its fleet root is never pruned, and `roots/<hash>/` trees are
  never removed.
  → [fleet](architecture/daemon/fleet.md#moving-code); `fleet::code::offer`, `fleet::code::send`, `fleet::code::repo::land_from`
- The control plane keeps a copy of each repo a member places on another machine,
  sent after the worker's (so a placement from a laptop uploads twice),
  never pruned and not yet read by anything (re-placement is fleet step
  14). → [fleet](architecture/daemon/fleet.md#moving-code); `fleet::code::mirror`
- Fetch-back (`devsandbox fetch <machine>/<instance>`, and before an
  `rm` or `done` of a placed instance typed on the host that placed it)
  brings back only the `folder` repo's branch and WIP (not `folders`
  entries'); the dashboard has no fetch of its own (its `rm` / done do
  fetch back), and its done blocks its daemon connection, snapshots
  included, while the fetch-back runs. A `placements.json` entry is
  dropped only when its run's answer names no instance or the forward
  never reached the worker, or by an `rm` typed on the placing host: one
  for an instance removed elsewhere (on the worker, or from another
  host), or for a detached run that fails there later, stays. An entry
  whose forward ended without an answer (a lost link, a client that
  left) or whose placing daemon stopped before the answer stays pending
  for good: nothing names it later (the worker's rows don't carry the
  placement id), so it is never fetched back, and nothing drops it,
  `rm` included. A `placements.json` of another version (an older
  devsandbox's) refuses every placed run until it is deleted, losing the
  fetch-backs it records; `rm` and `done` read it as empty. Entries
  are keyed by the instance's name there: after a rename, an `rm` or
  `done` of the new name (or of its id) doesn't fetch back. A bundle the worker made under `out/` for a host that never
  pulled it is swept only when the next one is made (after 1 h). A
  worker's instance whose history gained another root (an unrelated
  merge) no longer matches the placed repo and is refused.
  → [fleet](architecture/daemon/fleet.md#moving-code); `fleet::code::fetch`
- What ties a sandbox to its host (a bind outside the config root and its
  moved folders, `${localEnv:…}`, `privileged`, …) keeps it
  home whatever a worker's trust or `member.toml` allowances: nothing
  checks whether another host could satisfy it until named host
  resources ([plan](plans/active/fleet.md#decisions)). GPUs are the exception: placement
  filters them, so a required GPU is not a tie. X11 has no check of its own beyond
  its bind. A pin names only home (`placement = "home"`): a list of the
  members a sandbox may run on isn't built. Nothing in `shared-volumes/`
  follows a placed instance (logins kept there): on the worker its
  `${sharedVolumes}` dirs, caches and shell history are its fleet root's
  (empty the first time; shared volumes as mesh state, in the
  [plan](plans/active/fleet.md#decisions), aren't built). `worktree-link` and `worktree-include` are skipped there with a
  warning, so `.env`-style files don't follow either.
  → [fleet](architecture/daemon/fleet.md#moving-code); `fleet::code::ties`
- A push of a signed config blocks the authority's verb until each
  machine has installed it, one machine after another (up to
  `SYNC_WAIT`, 10 min, each). That's a new version's push, and a verb on
  an unchanged root re-sending to the machines the last push missed: one
  of those whose link is half-open blocks each such verb the full wait
  and stalls that link's other calls, and one whose link is down is
  named on every such verb until it's reached.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `changes::push_config`, `changes::SYNC_WAIT`
- The dashboard drops a verb's config signing notes (all its output), and
  under `-d` the CLI shows only its `note:` lines.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `tui::spawn_verb`, `verbs_client::held_notes`
- Autostart records the boot before acting, so a signed config's copy
  that is edited in place at boot refuses that pass's starts until the
  next boot.
  → [autostart](architecture/automations/autostart.md); `commands::autostart::autostart`
- A machine offline when a config was signed, which installs it after
  linking to a host that already has the log, sends that host no sync,
  so the host lists the new copy among its roots only at the next sync
  with it or link-up.
  → [machines](architecture/daemon/machines.md#held-links-machines); `daemon::follow_configs`, `Handle::relist`
- A signed config doesn't bundle a `build.context` of `.` (the root) or
  the files a Dockerfile copies from the root, and a `${configDir}` dir
  bind mount's directory isn't walked for files added to the copy (only
  build contexts and local features are).
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `mesh::collect`, `Bundle::dirs`
- Relative folders and signed copies share `mesh/tree/`: a `folder =
  "../x"` and a signed root named `x` land in the same directory.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `mesh::tree_path`
- A signed copy's folders the authority's `run` lands on a member: not
  `${…}` folders, folders inside the copy (`folder = "."`), nested
  folders, absolute ones, or a checkout with a detached `HEAD`; a
  `landed` checkout's WIP isn't applied again, its checked-out branch
  only fast-forwarded on a clean tree; a run's `--branch` goes to the
  first folder `mesh.folders` answers, which is a `folders` value when
  the sandbox has no `folder`. Parked: a clone from `origin` when the
  authority has no checkout, and fetch-back for these runs.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `code::folders::classify`, `code::folders::receivers`
- Temp files a crash leaves in `mesh/bundles/` and `mesh/` (a store's,
  an install's unpacking dir, a pull's) are never cleaned up.
  → [fleet](architecture/daemon/fleet.md#approvals-and-pushes); `mesh::store`, `mesh::install`, `mesh::pull_bundle`
- After a worker's downgrade, a dashboard or other long-lived client still
  running the replaced, newer binary hands the new daemon off again at its
  next hello (its version is newer), restarting the older binary each
  time until that client is restarted.
  → [role](architecture/daemon/role.md#version-handoff); `daemon::hello`
- If an older client's daemon wins the `serve.lock` race during a handoff,
  the newer client gives up after `START_TIMEOUT`; its next call hands off
  again. → [role](architecture/daemon/role.md#version-handoff); `client::connect_with`

### helper

- Builds without an embedded helper (`cargo install` from crates.io) have
  no notifications, control requests, runs, port forwards or boot hook;
  ssh-agent falls back to the bind mount. → [helper](architecture/helper/overview.md); `devsbd::embedded`
- Images without `/bin/sh` can't get the helper, which in relay-first
  builds means no ssh-agent at all. → [ssh-agent](architecture/helper/ssh-agent.md); `devsbd::INSTALL_SCRIPT`
- No ssh-agent forwarding on native Windows hosts. Mount mode (no-helper
  builds) forwards nothing on macOS + podman / Colima-style docker or on
  Apple `container`. Instances created in mount mode keep it until
  recreated. → [ssh-agent](architecture/helper/ssh-agent.md); `relay_mode`
- On `start` of a `"runtime"`-restart instance the boot hook fires before
  the host rewrites the boot file, so that start runs the previously
  recorded `postStartCommand`/env. → [in-container](architecture/helper/in-container.md); `devsbd::sync_boot`
- Images with a tmpfs `/run` lose the helper and boot file on a runtime
  restart: `postStartCommand` doesn't rerun until a host `start`.
  → [in-container](architecture/helper/in-container.md)
- Two CLI builds used on the same containers take each other's
  in-container daemon over on every install, with no host handoff
  first: the old daemon keeps only drained hosts' bridges (`Caps(0)`), so
  a serving host's bridge is ended with its live agent, broker and
  forward streams. A broker file changed on a running instance takes the
  daemon over the same way at the next `ensure_recorded`.
  → [in-container](architecture/helper/in-container.md#takeover); `devsbd::daemon::kept_by_lame_duck`
- An older CLI exec'ing a newer helper sends no `Caps`, so that bridge
  never carries agent streams. → [protocol](architecture/helper/protocol.md); `known_host_caps`
- A record the host can't decode (helper newer than the daemon) stalls the
  outbox at that record. → [bridges](architecture/helper/bridges.md); `handle_notify`
- `devsbd boot`'s commands run without the user's supplementary groups
  (`cmd.uid/gid` clears them), unlike `docker exec -u`; fix: switch in
  `pre_exec` with `supplementary_groups`, as `rpc_runs::switch_user` does.
  → [in-container](architecture/helper/in-container.md); `boot::run_spec`
- On a rootless engine whose runc predates 1.4.1, exec'd processes land
  outside the container's cgroup once its root cgroup has controllers
  enabled (docker-in-docker), so a nested dockerd restarted from a shell
  or hook can't start containers. devsandbox only warns (`run`, `start`,
  `inspect`); the fix is the host's runc. The check needs the helper.
  → [lifecycle](architecture/instances/lifecycle.md#the-exec-cgroup-check);
  `run::cgroup::warn_if_outside`
- A session's program exiting 250, 251 or 252 reads as the session's own
  end (`NO_SESSION_EXIT`, `DETACHED_EXIT`, `VERSION_EXIT`): over a machine
  the reconnect loop stops and says the session is gone, was attached
  elsewhere, or is another devsbd's.
  → [in-container](architecture/helper/in-container.md); `serve::machines::cli::Reconnect`
- A session whose client's terminal went keeps listing as `attached`
  (the in-container client docker leaves behind stays connected and
  can't tell) until the next attach displaces it.
  → [in-container](architecture/helper/in-container.md); `commands::exec::choose_session`
- The helper's arch is found by a blind second try, no probe.
  → [helper](architecture/helper/overview.md); `devsbd::candidates`
- A container's URL chooses which free loopback ports the opening host
  binds for it (its own port, an OAuth callback's): a sandbox can hold a
  free well-known port a host tool then connects to, for as long as the
  forward lives. → [forwards](architecture/daemon/forwards.md#open-forwards); `forwards::bind_open`
- Loopback hosts in shorthand (`127.1`), with a zone id or
  percent-encoded aren't recognized: such a URL opens unforwarded, on the
  host's own loopback. → [bridges](architecture/helper/bridges.md#opening-urls-kind-open); `open::loopback_ports`
- Attach records live in the daemon's memory: after a restart or handoff
  on either side, a remote instance's URLs open on its own host (or are
  refused) until the user attaches again. Renaming the instance between
  the attach and an open makes the opening member refuse it.
  → [fleet](architecture/daemon/fleet.md#last-attach); `serve::attaches`
- An open forward into another machine's instance doesn't stop when that
  instance stops, only when idle for 10 min or when the machine goes.
  → [forwards](architecture/daemon/forwards.md#open-forwards); `forwards::Daemon::expire_open`

### inbox

- `devsandbox inbox done|reopen|act` and the API's `inbox.thread.*` change
  the thread only; the child instance's `done` flag flips only from the
  dashboard (`d`/`u` or a `done: true` button). → [model](architecture/inbox/model.md);
  `wire::decide_done`, `mark_thread_child`
- `devsandbox inbox` has no draft-save, notify dismiss or mark-read
  (API-only). → [inbox cli](reference/inbox-cli.md); `InboxCommand`
- The Inbox is per host: each host has its own store; the dashboard shows
  only this host's. → [model](architecture/inbox/model.md)
- An `inbox.json` from a newer schema version is unreadable by an older
  build. → [model](architecture/inbox/model.md#store); `Inbox::from_json`
- `thread ls` fails ("too large to list") past ~512 KiB of JSON.
  → [threads](architecture/inbox/threads-and-feed.md); `EVENTS_BODY_CAP`
- A guard thread whose set-aside item was deleted by hand stays pending
  (needs-you, never pruned) until the next guard pass that sets something
  aside for its instance, or an answer to any of its items, which marks it
  gone. → [model](architecture/inbox/model.md#threads); `Inbox::guard_sync`
- Each guard thread sync reads every set-aside manifest on the host,
  answered and dismissed ones included, under the git guard's record
  lock, so its cost grows with the history of set-aside items until
  they are deleted. → [mounts and state](architecture/instances/mounts-and-state.md#git-guard);
  `git_guard::asks::sync`
  → [model](architecture/inbox/model.md#threads); `Thread::awaits_answer`

### automations

- Autostart never runs off Linux/macOS (no boot id). → [autostart](architecture/automations/autostart.md);
  `read_boot_id`
- After a runtime restart, bridges, forwards, notify delivery and control
  resume only once the daemon runs (`serve install` or the next command).
  → [autostart](architecture/automations/autostart.md)
- `ensure --env` on an existing child changes only the saved env applied
  to `devsandbox exec` (the container's own env changes on rebuild);
  `ensure --branch` is ignored for existing children.
  → [dispatchers](architecture/automations/dispatchers.md); `ensure_action`
- Dispatcher lifecycle ops are serialized host-wide: one long `ensure` (up
  to 30 min) blocks every other dispatcher's `ensure`/`stop`/`rm`/`done`.
  → [dispatchers](architecture/automations/dispatchers.md); `dispatch_control` `LOCK`
- A dispatcher's `run logs --follow` and `run wait` still poll the host with
  short control requests (`devsbd/src/ctl.rs` `wait_once`, `follow`), though
  the host → child leg is one held `run.wait`/`run.logs` stream; fix: a
  streaming control op (like `events-follow`) relaying `run.logs follow`.
  → [dispatchers](architecture/automations/dispatchers.md); `wait_once`

### dashboard

- A thread action waiting on a detached start (`after_start`) never fires
  if the start fails after it was registered.
  → [inbox tab](architecture/dashboard/inbox-tab.md); `start_answered`
- Service terminal tabs run `<runtime> exec -i -t` directly, not
  `devsandbox exec` (two terminal paths). `TERM=xterm-256color` reaches
  only the host-side child. → [terminal](architecture/dashboard/terminal.md); `term_argv`
- The Instances tree doesn't show a group's config root: two roots
  defining one sandbox name are two groups that look alike.
  → [tabs](architecture/dashboard/tabs-and-actions.md); `tui::data::GroupKey`
- Kitty keyboard emulation implements only "disambiguate".
  → [terminal](architecture/dashboard/terminal.md); `kitty::DISAMBIGUATE`
- Copies are cut at 1 MiB, and terminal app copies over the base64 bound
  are dropped silently.
  → [selection](architecture/dashboard/selection.md); `clipboard::MAX_COPY`
- The web dashboard's QR code isn't square when the terminal doesn't
  report its pixel size: it falls back to one module per cell half.
  → [tabs](architecture/dashboard/tabs-and-actions.md); `qr::scale`

### web

- A tailnet node waiting for device approval, or in any state other
  than running or needing a login, shows as `connecting to the
  tailnet`, never saying why. → [server](architecture/web/server.md#the-tailnet-node); `StatusLine`
- On a tailnet that gives its nodes no IPv4 address the `tailscale`
  reach's node never reports `ready`, so it shows `connecting` and no
  tailnet address. → [server](architecture/web/server.md#the-tailnet-node); `nodeView.ready`
- Browsers send the device cookie to every port of the host name it was
  set on, so any other web server on this machine reached by the same
  name gets a paired device's token; and a device reaching the server by
  another address (its IP changed, or the reach switched) is unpaired
  there, its old entry listed until revoked.
  → [web](architecture/web/overview.md#the-door); `device_cookie`
- `network` listens on the one address `lan_address` picks, the first
  private IPv4 of a non-internal interface in `getifaddrs` order, so on
  a machine where a VM or container bridge (`bridge100`, `docker0`)
  comes first, phones on the real LAN can't reach it.
  → [server](architecture/web/server.md#the-subcommand); `lan_address`
- CI builds the page but doesn't run `web/`'s `pnpm check`/`pnpm test`.
  → [web](architecture/web/overview.md)
- It doesn't list or act on fleet machines' instances (no `machines` on
  its watches). → [server](architecture/web/server.md#state);
  `src/web_server/watcher.rs` `Watcher`
- Its terminal (xterm.js) has no kitty keyboard protocol: zidane's
  `ctrl+shift` chords collapse to `ctrl`, and `shift+↵` reads as `↵`. Fix
  idea: zidane's own `@tahul/ghostty-web`.
  → [web](architecture/web/overview.md#terminals); `live.ts`
- An exited terminal session stays in the instance's `exec --sessions`
  list until the container stops or `exec --end` removes it; "Start
  again" only gives its tab a new id.
  → [web](architecture/web/overview.md#terminals); `replaceSession`
- The zidane button shows on every running instance; one without zidane
  ends at once with `cannot run zidane` (exit 127).
  → [web](architecture/web/overview.md#terminals); `App.tsx`
- On a phone the terminal's text can't be selected to copy: a drag
  scrolls instead (`attachTouchScroll`), and xterm.js has no touch
  selection. The phone layout, keys and scrolling were checked in Chrome's
  mobile emulation, not on an iPhone.
  → [web](architecture/web/overview.md#on-a-phone); `attachTouchScroll`
