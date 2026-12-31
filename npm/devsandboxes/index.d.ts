/// <reference types="node" />

// Mirrors the serde output of the Rust CLI's `--json` verbs (src/snapshot.rs,
// src/runtime/mod.rs) and, under *Daemon API*, the host daemon's JSON-lines API
// over `devsandbox api --stdio` (docs/reference/api.md): the serde structs in
// src/serve/{api,proto,forwards}.rs, which a Rust test (src/serve/dts.rs) checks
// against their interfaces here. Rust `Option<T>` serializes as `T | null`.

/** JSON envelope version this package understands. */
export declare const SCHEMA: 1;

// ---------------------------------------------------------------------------
// Payloads

/**
 * Container liveness; `text` is the runtime's raw status (e.g. "Up 3 minutes").
 * `unknown`: its runtime wasn't asked (`instances.list` with `depth: 'disk'`), or has never answered since it's
 * been asked ({@link RuntimeRow.error} says why); one that answered before keeps its last statuses.
 * `host`: made with `isolation = "none"`, straight on its host without a container; `missing` when its folder is gone.
 */
export type ContainerStatus =
  | { state: 'running'; text: string }
  | { state: 'exited'; text: string }
  | { state: 'missing' }
  | { state: 'host' }
  | { state: 'unknown' };

/**
 * Where an instance's creation stands while it isn't ready. `step` is
 * `preparing`, `building`, `creating` or a lifecycle step's name
 * (`postCreateCommand`, …); a failed one is kept until `rebuild` retries it
 * or `rm` removes it (`error` is `interrupted` when its process died).
 */
export type PhaseRow =
  | { state: 'in-flight'; step: string }
  | { state: 'failed'; step: string; error: string };

/** A container runtime, as `state.toml` names it (`apple`: Apple container). */
export type Runtime = 'docker' | 'podman' | 'apple';

/** One container runtime in use on a host: its default one, or one an instance is recorded on. */
export interface RuntimeRow {
  name: Runtime;
  /** Its binary is on `PATH`; nothing is asked of one that isn't. */
  installed: boolean;
  /** `null` when it wasn't asked, has never answered or its version probe failed. */
  version: string | null;
  /** Why it didn't answer: its containers' rows are then its last known ones, or `unknown`. */
  error: string | null;
}

/** Why a container no longer matches what its current config produces; `rebuild` recreates it. */
export interface Drift {
  /** `config`: the merged sandbox (or service) table changed; `build`: what the image is built from changed; `both`. */
  kind: 'config' | 'build' | 'both';
  /** The build inputs whose hash changed, sorted: `dockerfile` and feature references as written in the config. Empty when only the config changed or the container has no `devsandbox.build_parts` label. */
  parts: string[];
}

/** One instance (`ps().instances`). */
export interface InstanceRow {
  name: string;
  sandbox: string;
  /** `null` when it runs on the host, without one. */
  container: string | null;
  /** The runtime `container` is on, `null` without one. */
  runtime: Runtime | null;
  /** Without a container: whether what runs in it is in the OS's sandbox. Absent with one. */
  os_sandbox?: boolean;
  /** The ports it was given for its `port-env`, by variable; absent when none. */
  ports?: Record<string, number>;
  status: ContainerStatus;
  /** What runs in an instance with no container; absent when nothing does, and for one with a container. */
  activity?: HostActivity;
  uptime_secs: number;
  cpu: string | null;
  mem: string | null;
  folder: string;
  worktree: boolean;
  services: string[];
  workspace: string;
  remote_user: string | null;
  remote_env_len: number;
  base_folder: string;
  /** `null` when the container matches what its config produces, is missing, or its sandbox doesn't resolve. */
  drift: Drift | null;
  /** Marked done (`done()`); kept as is until removed. */
  done: boolean;
  /** Its profile (docs/architecture/instances/profiles.md); absent when it has none. */
  profile?: string;
  /** `profile` is one its sandbox no longer allows (the config changed since); `false` when the sandbox doesn't resolve. */
  profile_disallowed: boolean;
  /** Whether Chromium's sandbox works for its exec user: `on`, `on (through …)` or `off (<why>)`; `null` when unknown (no helper, or not checked yet). */
  browser_sandbox: string | null;
  /** The `owner/repo`s of its GitHub fence recorded from its folders' remotes (the config's `access.github.repos` aside). */
  github_repos: string[];
  /** What its last `run`, `rebuild` or `start` printed worth keeping (identity, browser sandbox, GitHub fence, `warning:`/`note:` lines), a failed one's included. */
  build_notes: string[];
  /** The names of the endpoints its features declare, sorted; absent when none. */
  endpoints?: string[];
  /** Still being created, or failed; absent once ready. Shown instead of `status` while set. */
  phase?: PhaseRow;
  /** The config root it was made from; `null` for instances older than that record. */
  root: string | null;
  /** The name the membership log signs `root` under (the authority's binding, or a member's exact copy), set by the row's own host; absent for an unsigned root. @experimental */
  mesh_root?: string;
  /** The machine it's on, in a federated snapshot (`instances.watch` with `machines`); absent for this host's. @experimental */
  machine?: string;
}

/** What devsandbox started in an instance with no container and still runs. */
export interface HostActivity {
  sessions: number;
  /** Commands without a terminal, lifecycle ones included, that run or left something running. */
  runs: number;
}

/** One `[sandbox.*]` from devsandboxes.toml (`ls()`, `ps().sandboxes`). */
export interface SandboxRow {
  name: string;
  /** `image X`, `dockerfile Y`, `this host, no container`, or `?` when the sandbox failed to resolve. */
  source: string;
  folder: string | null;
  services: string[];
  /** `extends` template chain. */
  extends: string[];
  config_hash: string;
  build_hash: string;
  /** Config-validation problems (folder / mount resolution). */
  issues: string[];
  /** What in its config uses `/root` and breaks under `identity = "host"` (`config.findings`, this sandbox's). */
  identity: IdentityNote[];
  /** Has a `dispatcher` table (docs/architecture/automations/dispatchers.md). */
  dispatcher: boolean;
  /** The resolved `worktree-branch`; `null` when unset or unresolved. */
  worktree_branch: string | null;
  /** The profiles its instances may be in, in preference order; absent when the config declares none or it failed to resolve. */
  profiles?: string[];
  /** The config root it was read from. */
  root: string | null;
  /** As {@link InstanceRow.mesh_root}. @experimental */
  mesh_root?: string;
  /** As {@link InstanceRow.machine}. @experimental */
  machine?: string;
}

/** One identity finding on a {@link SandboxRow}. */
export interface IdentityNote {
  /** The finding's id (as `config.findings`' `id`, what `config.ack` takes). */
  id: string;
  /** The update as one line, or the path to fix by hand. */
  text: string;
  /** Acked ("continue as is") for this config root. */
  acked: boolean;
}

/** One `[services.*]` from devsandboxes.toml (`service.ls()`, `ps().services`). */
export interface ServiceRow {
  name: string;
  scope: 'global' | 'isolated';
  source: string;
  ports: string[];
  /**
   * Backing containers as `[containerName, status, runtime]`. An isolated service has one per instance in
   * `used_by`; a global one, one per runtime those are on (the default's when none uses it), all of one name.
   */
  containers: Array<[string, ContainerStatus, Runtime]>;
  /** Instances whose sandbox references this service. */
  used_by: string[];
  env_len: number;
  command: string | null;
  config_hash: string;
  /** Every backing container's drift merged; `null` when none drifted. */
  drift: Drift | null;
  /** The config root it was read from. */
  root: string | null;
  /** As {@link InstanceRow.mesh_root}. @experimental */
  mesh_root?: string;
  /** As {@link InstanceRow.machine}. @experimental */
  machine?: string;
}

/** Full snapshot (`ps()`), the same data the TUI renders. */
export interface Snapshot {
  instances: InstanceRow[];
  sandboxes: SandboxRow[];
  services: ServiceRow[];
  sandbox_count: number;
  /**
   * The runtimes in use, the default one first. None `installed`: a host that only drives other machines;
   * nothing was asked of a runtime and no `error` says so.
   */
  runtimes: RuntimeRow[];
  /** Every collection problem in one line, `runtimes`' errors included; rows still come from local state. */
  error: string | null;
  /**
   * How far the runtimes were asked: `disk` (statuses `unknown`), `listing` (statuses, no cpu/mem), `full`
   * (cpu/mem too). A watched root's `listing` pass says `full` once the root has had stats: its cpu/mem are
   * carried over.
   */
  depth: SnapshotDepth;
}

/** How much of the runtime `instances.list` asks: `full` (the default) adds cpu/mem. */
export type SnapshotDepth = 'disk' | 'listing' | 'full';

/** `ps --json`'s data (`ps()`): the {@link Snapshot}, plus the machines when any is registered. */
export interface PsSnapshot extends Snapshot {
  /** As {@link InstancesSnapshot.machines}; absent with none. @experimental */
  machines?: SnapshotMachine[];
}

/** `instances.list`: the {@link Snapshot} plus the dispatchers' children. */
export interface InstancesList extends Snapshot {
  /** Dispatcher `instance_id` → thread key → child instance name. */
  thread_children: Record<string, Record<string, string>>;
}

/**
 * `instances.snapshot`: a watched root's {@link InstancesList}, pushed on every
 * poll (about every 2 s; cpu/mem refreshed at most every 7 s and carried over
 * in between), so its arrival says how fresh it is.
 */
export interface InstancesSnapshot extends InstancesList {
  /** The config root, as `instances.watch` named it. */
  dir: string;
  /** This host's capacity, the same in every root's snapshot; absent from a new watch's first (disk-only) push. @experimental */
  capacity?: Capacity;
  /**
   * With `instances.watch`'s `machines`: every registered machine, sorted by
   * name. The rows then include each machine's (tagged `machine`), last known
   * while it isn't `connected`.
   * @experimental
   */
  machines?: SnapshotMachine[];
}

/** Where a machine's link stands. `idle`: not attempted yet (every link is held). @experimental */
export type LinkState = 'idle' | 'connecting' | 'connected' | 'unreachable';

/**
 * How a machine is reached: `ssh` (this host sshes to its `target`), `inbound` (a machine whose link to
 * this host was dialed from its end, a machine here while that link is up; no `target`, never in the
 * registry) or `routed` (a fleet member with no link of its own here, reached through other members;
 * no `target`, never in the registry).
 * @experimental
 */
export type MachineKind = 'ssh' | 'inbound' | 'routed';

/** One machine of a federated {@link InstancesSnapshot}. @experimental */
export interface SnapshotMachine {
  name: string;
  kind: MachineKind;
  /** What ssh takes, or an `ssh://` URL; `null` for an `inbound` machine. */
  target: string | null;
  state: LinkState;
  /** Why it's `unreachable` (or a root it refused). */
  error: string | null;
  /** While `connected`: why it is behind the fleet's pinned build (it can't or won't take it; its link works); `null` otherwise. */
  behind: string | null;
  /** While `connected`: why this host is behind the fleet's pinned build, as its link to this machine decided; `null` otherwise and on a `routed` machine seen through the control plane. */
  behind_here: string | null;
  /** Its devsandbox semver, once reached. */
  version: string | null;
  /** The first installed of its `runtimes`, once a snapshot came; `null` for a host with none installed. */
  runtime: string | null;
  /** The shallowest {@link Snapshot.depth} of its roots' last snapshots, once every root it listed sent one (`full` for a machine with no roots); `null` before. */
  depth: SnapshotDepth | null;
  /** The remote devsandbox as shell text; `null` is `devsandbox` on its `PATH` (for an ssh argv). */
  command: string | null;
  /** This host grants its ssh-agent to this member, at its current key (`machines.set {agent}`, `member.toml`'s `[[agent]]`), whatever its kind. */
  agent: boolean;
  /** Its host's capacity, from its last snapshot (last known while not `connected`); `null` before one carried it. */
  capacity: Capacity | null;
  /**
   * The fleet control plane this machine is seen through (a member's view of the control plane's other machines, kind
   * `routed`: acted on over a route); `null` for a machine this host links to.
   */
  via: string | null;
  /**
   * While it's `worker` and exposed through another machine, as this host's link graph says: the chain
   * from the control plane (each member dials, or reaches a `full` one, the next), its last but one dialing it (a
   * shell there `worker` doesn't stop); `null` otherwise.
   */
  exposed_by: string[] | null;
}

/**
 * `code.haves`' answer: what a member has under its fleet root for the caller. `roots`: the config
 * root hashes unpacked there; `tips`: per repo identity asked about, its repo cache's tips (commit ids),
 * absent for a repo with no cache there.
 * @experimental
 */
export interface CodeHaves {
  roots: string[];
  tips: Record<string, string[]>;
}

/**
 * One `folder` / `folders` entry of a sandbox of a signed config's copy, in `mesh.folders`' answer.
 * `config`: the entry as written; `path`: where it resolves relative to `mesh/tree/`, normalized
 * (`null` when nowhere there); `state`: `missing`, `landed` (a checkout devsandbox landed, `repo` its
 * repo identity), `user` (something devsandbox didn't land: never touched) or `unsupported` (`why`).
 * @experimental
 */
export interface MeshFolder {
  config: string;
  path: string | null;
  state: 'missing' | 'landed' | 'user' | 'unsupported';
  repo?: string;
  why?: string;
}

/**
 * `mesh.folders`' answer: the sandbox's `folder` first, then its `folders` values in key order.
 * @experimental
 */
export interface MeshFolders {
  folders: MeshFolder[];
}

/**
 * `instances.fetch`' answer (a worker to the peer that placed the instance): `repo`, the repo identity;
 * `branch`, the instance's branch; `refs`, `refs/heads/<branch>` and `refs/devsandbox/wip/<instance_id>`
 * at their commits; `bundle`, the file under the peer's fleet root to pull on a `TRANSFER` stream, `null`
 * when the peer has every commit already.
 * @experimental
 */
export interface InstancesFetched {
  repo: string;
  branch: string;
  refs: Record<string, string>;
  bundle: string | null;
}

/**
 * `placements.fetch`' answer: the refs set in `folder`, this host's checkout the placement came from
 * (`refs/devsandbox/<machine>/<instance>/heads/<branch>` and `…/wip`, full name → commit); `fetched`, the
 * bundle's size in bytes (0: nothing new).
 * @experimental
 */
export interface PlacementsFetched {
  machine: string;
  instance: string;
  folder: string;
  refs: Record<string, string>;
  fetched: number;
}

/**
 * A host's capacity report (fleet). Sizes in bytes; `null` is unknown. Free memory and disk are
 * reported for a native Linux engine only (a VM-backed engine's are the VM's, not known here).
 * @experimental
 */
export interface Capacity {
  /** The container runtimes installed there, the default one first; empty: a driver, never placed on. */
  runtimes: HostRuntime[];
  /** The engine host's cpus (a VM's, for a VM-backed engine), of the default runtime. */
  cpus: number | null;
  mem_total: number | null;
  /** `MemAvailable` of `/proc/meminfo`. */
  mem_available: number | null;
  /** Free on the filesystem of the runtime's data root. */
  disk_free: number | null;
  /** That filesystem's size. */
  disk_total: number | null;
  /** Instances whose container runs. */
  running: number;
  /** `member.toml`'s soft caps; `null` when none is set. */
  caps: Caps | null;
  /** A GPU the runtime can give a container; `null`: none usable, or unknown. */
  gpu: GpuReport | null;
}

/** A container runtime installed on a host, in its {@link Capacity}. @experimental */
export interface HostRuntime {
  name: Runtime;
  /** Where a sandbox without a `runtime` goes; at most one is. */
  default: boolean;
}

/**
 * A host's usable NVIDIA GPU, in its {@link Capacity}. `count`: its `/dev/nvidia<N>` nodes, for a
 * native Linux engine only (`null` elsewhere). `lent`: placed work may use it there (`member.toml`'s
 * `[allow] gpus = true`, or `trust = "full"`).
 * @experimental
 */
export interface GpuReport {
  count: number | null;
  lent: boolean;
}

/** Soft caps from `member.toml`'s `[caps]` (sizes in bytes): never enforced; over one is a note. @experimental */
export interface Caps {
  cpus: number | null;
  mem: number | null;
  disk: number | null;
  instances: number | null;
}

/**
 * The instance `run()` just created (`run --json`). Fields match
 * {@link InstanceRow} where they overlap, except `worktree`, which is the path.
 */
export interface RunRecord {
  /** Instance name; what every `name` argument accepts. */
  name: string;
  /** Persistent id; differs from `name` after a rename. */
  instance_id: string;
  sandbox: string;
  /** `null` when it runs on the host, without one. */
  container: string | null;
  /** Workspace folder inside the container; the host folder without one. */
  workspace: string;
  /** Host folder mounted as the workspace (the worktree for a worktree instance). */
  folder: string;
  /** Host base repo folder the instance derives from. */
  base_folder: string;
  /** Host worktree path; `null` when the instance runs on `base_folder`. */
  worktree: string | null;
  /** Worktree branch; `null` without a worktree. */
  branch: string | null;
  /** The ports it was given for its `port-env`, by variable; absent when none. */
  ports?: Record<string, number>;
}

// ---------------------------------------------------------------------------
// Options & results

export interface CommonOptions {
  /** Config root containing devsandboxes.toml (the CLI's `-C`). Defaults to `cwd`. */
  dir?: string;
  cwd?: string;
  env?: NodeJS.ProcessEnv;
  signal?: AbortSignal;
  /** `inherit` streams the CLI's progress output to this process's stderr. Default `pipe`. */
  stderr?: 'pipe' | 'inherit';
}

export interface CliOptions extends CommonOptions {
  /** Written to the process's stdin; stdin is closed otherwise. */
  input?: string | Buffer;
  /** Reject with {@link DevsandboxError} on a non-zero exit. Default `true`. */
  reject?: boolean;
}

export interface CliResult {
  exitCode: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  /** Empty when `stderr: 'inherit'`. */
  stderr: string;
}

/** An instance name (or sandbox / folder name), or every instance. */
export type Target = string | { all: true };

/** Rejection for a failed CLI invocation. */
export declare class DevsandboxError extends Error {
  readonly name: 'DevsandboxError';
  readonly args: string[];
  readonly exitCode: number | null;
  readonly signal: NodeJS.Signals | null;
  readonly stdout: string;
  readonly stderr: string;
}

// ---------------------------------------------------------------------------
// API

/** Absolute path of the native binary for this platform (`DEVSANDBOX_BINARY` overrides). */
export declare function binaryPath(): string;

/** Run the CLI with raw arguments. */
export declare function cli(args: readonly string[], opts?: CliOptions): Promise<CliResult>;

/** Sandbox configs in devsandboxes.toml. */
export declare function ls(opts?: CommonOptions): Promise<SandboxRow[]>;
/**
 * Sandboxes, instances, and services in one snapshot (`ps --json`): `instances` the running ones
 * (and those being created), every one with `all`; with machines registered, theirs too (`machine` set).
 */
export declare function ps(opts?: CommonOptions & { all?: boolean }): Promise<PsSnapshot>;
/** The runtime's own inspect document (docker/podman: an array of containers). */
export declare function inspect<T = unknown>(name: string, opts?: CommonOptions): Promise<T>;

export interface RunOptions extends CommonOptions {
  /** Instance name; generated when omitted. */
  name?: string;
  /** Worktree branch (supports `${instance}`). */
  branch?: string;
  /** Start point for the worktree branch, e.g. `origin/develop`. */
  base?: string;
}
/** Create and start an instance of `sandbox`; resolves with where it lives. */
export declare function run(sandbox: string, opts?: RunOptions): Promise<RunRecord>;
export declare function start(target: Target, opts?: CommonOptions): Promise<void>;
export declare function stop(target: Target, opts?: CommonOptions): Promise<void>;
/** Recreate from current config when drifted (`force`: even without drift). */
export declare function rebuild(target: Target, opts?: CommonOptions & { force?: boolean }): Promise<void>;
export declare function rename(name: string, newName: string, opts?: CommonOptions): Promise<void>;
/** Mark an instance done: kept as is (container, worktree), shown dimmed until removed. */
export declare function done(name: string, opts?: CommonOptions): Promise<void>;
/** Clear an instance's done mark. */
export declare function undone(name: string, opts?: CommonOptions): Promise<void>;
/**
 * Remove container, worktree, and state entry. Rejects, removing nothing,
 * when the worktree has uncommitted or untracked changes or the instance's
 * runtime doesn't answer, unless `force`.
 */
export declare function rm(
  name: string,
  opts?: CommonOptions & {
    /**
     * The worktree branch `run` created: `true` deletes it (`git branch -D`,
     * unmerged commits too), `false` or omitted keeps it. Branches `run`
     * reused are always kept.
     */
    deleteBranch?: boolean;
    /**
     * Remove anyway: uncommitted or untracked worktree changes are
     * discarded, and a failed step (logged on stderr) is skipped so the
     * instance still leaves state; what failed stays on disk. With its
     * runtime down, its container and services stay there.
     */
    force?: boolean;
  },
): Promise<void>;
/** Remove unreferenced services (`force`: also orphaned shell history, per-instance caches and bind dirs). */
export declare function gc(opts?: CommonOptions & { force?: boolean }): Promise<void>;

/** Last `lines` (default 50) lines of a container's merged stdout/stderr. */
export declare function logs(name: string, opts?: CommonOptions & { lines?: number }): Promise<string>;

export interface ExecOptions extends CommonOptions {
  /** Piped to the command's stdin (passes `-i`). */
  input?: string | Buffer;
}
/**
 * Run `command` in an instance. Resolves with its exit code rather than
 * rejecting on non-zero.
 */
export declare function exec(name: string, command: readonly string[], opts?: ExecOptions): Promise<CliResult>;

export interface ExecArgvOptions {
  /** Pass `-t` (allocate a pseudo-TTY). */
  tty?: boolean;
  /** Pass `-i` (keep stdin open). */
  interactive?: boolean;
}
/** A spawnable `devsandbox exec` invocation: `spawn(file, args)`, no shell quoting. */
export interface ExecInvocation {
  /** The native binary, as `binaryPath()` returns it. */
  file: string;
  args: string[];
}
/**
 * Argv for running `cmd` in an instance under your own process or pty
 * (node-pty, `child_process.spawn`). Without `cmd`, a login shell (zsh, bash,
 * or sh). With neither flag set the CLI picks: `-i`, plus `-t` when its stdin
 * is a TTY (as under a pty); setting either passes exactly what you set, so
 * set both for an interactive shell.
 */
export declare function execArgv(name: string, cmd?: readonly string[], opts?: ExecArgvOptions): ExecInvocation;

export declare const service: {
  ls(opts?: CommonOptions): Promise<ServiceRow[]>;
  /** Recreate a service's containers and rewire running sandboxes in place. */
  rebuild(name: string, opts?: CommonOptions): Promise<void>;
};

// ---------------------------------------------------------------------------
// Daemon API

/** The API protocol number this package speaks; `connect()` rejects any other. */
export declare const PROTOCOL: 1;

/** `hello` params: what `connect()` sends first. */
export interface HelloParams {
  /** The client's devsandbox version; `connect()` sends `0.0.0` (the relay already handled any version handoff). */
  version: string;
  /** Unix mtime of a dev build; 0 otherwise. */
  build: number;
  /** Who's calling (`npm:<name>`), for `serve.log`. */
  client: string;
}

/** The daemon's answer to `hello` (`api.daemon`). */
export interface HelloResult {
  version: string;
  build: number;
  /** The API protocol number; see {@link PROTOCOL}. */
  protocol: number;
  /** The client is newer: the daemon is exiting. */
  handoff?: boolean;
}

/** An error response's body: `code` is stable, `message` is for humans. */
export interface ApiErrorBody {
  code: string;
  message: string;
  /** Details some codes carry: {@link VerbFailedData} for `failed`, {@link VerbMissingDepsData} for `missing-deps`. */
  data?: unknown;
}

/** What a mutation answers. */
export interface OkResult {
  ok: true;
}

/** A thread state; `needs-you` is waiting on the user. */
export type ThreadState = 'needs-you' | 'active' | 'done';

/** An `inbox.threads.list` view, as in the dashboard. */
export type InboxView = 'needs-you' | 'active' | 'done' | 'all';

/** A notification topic for `subscribe`. */
export type ApiTopic = 'inbox' | 'instances' | 'forwards' | 'opens' | 'roots' | 'access' | 'web';

/** One Inbox thread (`inbox.list()`), and the head of {@link ThreadDetail}. */
export interface ThreadSummary {
  /** Store id, stable for the thread's life: what `{ thread: id }` takes. */
  id: number;
  /** Owner's `instance_id`, or `host:` on an ask thread no instance makes (a pairing request, a pending claim version). */
  owner: string;
  /** Owner's instance name when it last wrote. */
  owner_name: string;
  /** Thread key; `null` on an unkeyed notification. */
  key: string | null;
  /**
   * `thread` (`devsbd thread put`), `notify` (`devsbd notify` records), `guard` (the host asking about an
   * item the git guard set aside, or counting those past the limit that wait) or `ask` (the host asking for a
   * registry, {@link ThreadSummary.ask} says which). A guard or ask thread is answered on the host: every `inbox.*`
   * user op refuses it.
   */
  kind: 'thread' | 'notify' | 'guard' | 'ask';
  /** `null` on a notification. */
  state: ThreadState | null;
  /** The owner's status line. */
  status: string | null;
  /** A thread's or guard thread's title; a notification's newest message, first line. */
  title: string;
  /** A notification's newest level. */
  level: 'info' | 'warn' | 'error' | null;
  unread: boolean;
  /** The owner was removed: read-only history. */
  archived: boolean;
  /** In the `needs-you` view (what badges count). */
  needs_you: boolean;
  /** Unix seconds of the last change. */
  changed_at: number;
  /** An `ask` thread's question, which fixes its answers; `null` on every other kind. */
  ask: HostAsk | null;
}

/** What an `ask` thread asks, by `type`. */
export type HostAsk = AccessAsk | PairingAsk | ClaimAsk;

/**
 * A credential permission request (key `R-…`), answered on the host (`devsandbox access approve|deny <id>`, or
 * `access.decide`).
 */
export interface AccessAsk {
  type: 'access';
  /** `scope`: once, this instance, always or deny; `presence`: never always; `login`: once (store the tokens) or deny. */
  answers: 'scope' | 'presence' | 'login';
}

/**
 * A web pairing request (key `P-…`, owner `host:`), approved on the host with the code its device shows
 * (`devsandbox web approve <code>`, `devsandbox web deny <id>`, or `webPairing.decide`): approve or deny.
 */
export interface PairingAsk {
  type: 'pairing';
}

/**
 * A credential's pending claim version (key `<credential>:<version>`, owner `host:`), approved or dropped on the
 * host (`devsandbox access approve|revoke <credential> --version <v>`, or `access.claimDecide`): approve or drop.
 */
export interface ClaimAsk {
  type: 'claim';
  credential: string;
  /** The full version hash, what `access.claimDecide` takes. */
  version: string;
}

/** A thread with everything the dashboard's pane shows (`inbox.get()`). */
export interface ThreadDetail extends ThreadSummary {
  /** `http(s)` link. */
  link: string | null;
  /** The key, among the owner's dispatcher children, of the child it's about; `null`: the owner itself. */
  child: string | null;
  /** Set when the thread takes replies (`inbox.reply()`). */
  compose: ThreadCompose | null;
  actions: ThreadAction[];
  /** An owner thread's feed, oldest first (first-insert order). */
  feed: FeedItem[];
  /** A notification's records, newest first. */
  notes: ThreadNote[];
  /** Events the owner hasn't acked yet. */
  events_pending: number;
}

/** How a thread takes free-text replies. */
export interface ThreadCompose {
  placeholder: string | null;
  /** What sending does now, shown under the box. */
  hint: string | null;
}

/** An owner's action button (`inbox.act()`). */
export interface ThreadAction {
  id: string;
  label: string;
  /** Pressing it also sets the thread done. */
  done: boolean;
  /**
   * The host verb it runs in the client that shows it; the API runs none. `guard`: a guard thread's answer
   * (`devsandbox guard keep|dismiss`); `access`: an ask thread's answer to a permission request (`access.decide`);
   * `pairing`: an ask thread's answer to a web pairing request (`webPairing.decide`); `claim`: an ask thread's
   * answer to a pending claim version (`access.claimDecide`).
   */
  host: 'vscode' | 'terminal' | 'logs' | 'forward' | 'open' | 'rm' | 'guard' | 'access' | 'pairing' | 'claim' | null;
  /** `false`: host-only, which `inbox.act()` refuses. */
  sends_event: boolean;
}

/** One item of a thread's feed, by `type`. */
export type FeedItem = FeedMessage | FeedReply | FeedAction | FeedSubmission | FeedMarker;

/** What every feed item carries. */
export interface FeedItemBase {
  /** Arrival order across the whole Inbox. */
  seq: number;
  /** Unix seconds of first insert. */
  at: number;
}

/** A message from the thread's owner. */
export interface FeedMessage extends FeedItemBase {
  type: 'message';
  /** The owner's id for it, unique in the thread. */
  id: string;
  blocks: MessageBlock[];
  /** Replaced in place since it was first sent. */
  edited: boolean;
  /** The owner took it back. */
  withdrawn: boolean;
}

/** The user's reply (`inbox.reply()`). */
export interface FeedReply extends FeedItemBase {
  type: 'reply';
  text: string;
}

/** The user pressed an action (`inbox.act()`). */
export interface FeedAction extends FeedItemBase {
  type: 'action';
  /** The action's id. */
  action: string;
  /** Its label when pressed. */
  label: string;
}

/** The user submitted a form (`inbox.form.submit`). */
export interface FeedSubmission extends FeedItemBase {
  type: 'submission';
  /** The message holding the form. */
  message: string;
  /** The form's id. */
  form: string;
  /** Every question's answer; `null` for an optional one left unanswered, or a follow-up that doesn't apply. */
  answers: Record<string, FormAnswer | null>;
}

/**
 * A one-line marker: the user's done/reopen, the owner's state or status change, `gone`: a guard thread's set-aside
 * item no longer exists, or `expired`: an ask thread's question ended unanswered.
 */
export interface FeedMarker extends FeedItemBase {
  type: 'marker';
  marker: 'done' | 'reopen' | 'state' | 'status' | 'gone' | 'expired';
  /** `state`/`status`: the value before; `null` otherwise (or no status). */
  from: string | null;
  /** `state`/`status`: the value after; `null` otherwise (or no status). */
  to: string | null;
}

/** One block of a message, by `type`. */
export type MessageBlock = MarkdownBlock | FieldsBlock | FormBlock;

/**
 * Markdown text; on a `guard` or `ask` thread, plain text written by the host from sandbox- and feature-written
 * values, to show verbatim, never rendered as markdown.
 */
export interface MarkdownBlock {
  type: 'markdown';
  text: string;
}

/** A compact key/value list, shown as aligned `label  value` rows. */
export interface FieldsBlock {
  type: 'fields';
  items: MessageField[];
}

/** One row of a `fields` block. */
export interface MessageField {
  label: string;
  value: string;
}

/**
 * Questions for the user, answered once (`inbox.form.submit`). A submitted
 * form is frozen: re-sends of its message never change it.
 */
export interface FormBlock {
  type: 'form';
  id: string;
  title: string | null;
  /** The submit button's label. */
  submit: string;
  questions: FormQuestion[];
  /** `withdrawn`: the owner withdrew the message or dropped the form. */
  state: 'open' | 'submitted' | 'withdrawn';
  /** Saved partial answers (`inbox.form.saveDraft`) of an open form; `{}` otherwise. */
  draft: Record<string, FormAnswer>;
  /** Once submitted, every question's answer (`null`: optional and unanswered, or a follow-up that doesn't apply); `null` before. */
  answers: Record<string, FormAnswer | null> | null;
}

/** One question of a form, by `type`. */
export type FormQuestion = ChoiceQuestion | TextQuestion | ConfirmQuestion;

/** An answer: an option id (choice), option ids (`multiple` choice), text, or a confirm's yes/no. */
export type FormAnswer = string | string[] | boolean;

/** What every question carries. */
export interface QuestionBase {
  /** Unique in the form; what answers are keyed by. */
  id: string;
  /** Inline markdown, one line. */
  label: string;
  /** Markdown shown above the input. */
  context: string | null;
  /** Must be answered to submit (text: not blank; `multiple`: one pick at least). */
  required: boolean;
  /** A follow-up of this earlier question, shown under it; `null`: top-level. */
  under: string | null;
  /**
   * With `under` a choice: the option this follow-up is for. It applies only
   * while that option is picked (else hidden, never required, answered `null`).
   */
  when: string | null;
}

/** Pick one option, or several when `multiple`. */
export interface ChoiceQuestion extends QuestionBase {
  type: 'choice';
  options: ChoiceOption[];
  multiple: boolean;
  /** An option id, or ids when `multiple`. */
  default: string | string[] | null;
}

/** One option of a choice question. */
export interface ChoiceOption {
  id: string;
  label: string;
  description: string | null;
}

/** Free text. */
export interface TextQuestion extends QuestionBase {
  type: 'text';
  placeholder: string | null;
  /** Prefilled, editable. */
  default: string | null;
  multiline: boolean;
  /** Longest answer, in bytes. */
  max: number;
}

/** Yes or no. */
export interface ConfirmQuestion extends QuestionBase {
  type: 'confirm';
  /** Label of the yes choice; `null`: the client's own. */
  yes: string | null;
  /** Label of the no choice; `null`: the client's own. */
  no: string | null;
  default: boolean | null;
}

/** `inbox.form.*` params: the message holding the form, and answers by question id. */
export type FormParams = ThreadAddress & { message: string; answers?: Record<string, FormAnswer> };

/** One record of a notification thread. */
export interface ThreadNote {
  id: number;
  level: 'info' | 'warn' | 'error';
  msg: string;
  link: string | null;
  /** Unix seconds. */
  at: number;
}

/** A thread by store id, or an owner thread by owner (instance name or id) and key. */
export type ThreadAddress = { thread: number } | { owner: string; key: string };

/** One notification thread by store id, or every one. */
export type NotifyTarget = { thread: number } | { all: true };

/** One daemon port forward (`forwards.list()`). */
export interface ForwardRow {
  /** Daemon-wide id: what `forwards.rm()` takes. */
  id: number;
  /** The canonical config root; with `machine`, the root on that machine. */
  dir: string;
  /** The bound host address, e.g. `127.0.0.1:3000`. */
  local: string;
  /** Route label, e.g. `api:3000`; empty until the route first resolves. A remote forward's is `<machine>/<label>`, best effort until the machine first answers. */
  target: string;
  /** The listening process (`node (pid 412)`). */
  process: string | null;
  /** `active`, `connecting`, or `error: <reason>`. */
  state: string;
  /** Open connections. */
  conns: number;
  /** From a sandbox's `forwardPorts`, not `forwards.add()`. */
  configured: boolean;
  /** Made by the daemon's opener for a URL's loopback port (an open forward), not `forwards.add()`. */
  open: boolean;
  /** The machine whose instance or service it reaches (`forwards.add()` with `machine`); absent for this host's. @experimental */
  machine?: string;
}

/** `forwards.add()` params; `instance`, `service`, or both. */
export interface ForwardAddParams {
  /** Config root (the CLI's `-C`); resolved against `process.cwd()`. With `machine`, the absolute root on that machine. */
  dir: string;
  /** Instance name, as the CLI takes it (never prompts). */
  instance?: string;
  /** Forward one of its services instead. */
  service?: string;
  /** Host address to bind. Default `127.0.0.1`. */
  address?: string;
  /** `port` (that host port or the next free one up) or `host:port` (exactly). */
  spec: string;
  /** A registered machine's instance or service (then `dir` is its config root there and `instance` its name there); the forward still binds on this host. @experimental */
  machine?: string;
}

/** `endpoint.open` params. */
export interface EndpointOpenParams {
  /** Exact instance name or instance id: this host's, or `machine`'s with one. */
  instance: string;
  /** One of the instance's `endpoints` (its row's names). */
  name: string;
  /**
   * A fleet member's machine name: the instance is that machine's (exact name or id), opened over the
   * fleet link (direct, else routed) when the member lends it; its refusals come back with their codes,
   * no link or route up is `failed` (`<machine>: unreachable: …`), so is a stream closed unanswered (a
   * member that doesn't serve endpoints, or its link or daemon gone), and a stopped instance there is
   * started by the member, as a local one is here.
   */
  machine?: string;
  /** Start a stopped instance first and wait for its helper (default `true`); `false` answers `not-running`. With `machine`, the member starts it, with its own env. */
  start?: boolean;
}

/** A forward `forwards.add()` bound. */
export interface ForwardAdded {
  id: number;
  local: string;
  /** Route label, best effort this early. */
  target: string;
}

/** `instances.resolve`'s answer: every instance the name could mean, sorted (several: the caller picks). */
export interface InstancesResolved {
  /** With `machines`: a machine's matches qualified, `<machine>/<name>`. */
  matches: string[];
  /** `matches` in order, with where each lives (absent from older daemons). */
  found?: ResolvedInstance[];
}

/** One {@link InstancesResolved} match. */
export interface ResolvedInstance {
  /** Its name on its own host (unqualified). */
  name: string;
  /** `null`: this host. @experimental */
  machine: string | null;
  /** Its config root on its host; `null` when not recorded. */
  root: string | null;
  /** Its sandbox; `null` from an older machine. */
  sandbox: string | null;
}

/** `instances.cancel`'s answer: the in-flight verb's pid was SIGINTed. */
export interface InstanceCancelled {
  ok: true;
  pid: number;
}

/** `instances.rename`'s answer: the new (trimmed) name. */
export interface InstanceRenamed {
  instance: string;
}

/** `instances.setProfile`'s answer: the profile the instance is in now. */
export interface InstanceProfileSet {
  instance: string;
  profile: string;
}

/** `instances.done`'s answer: the instance's done flag as it now is. */
export interface InstanceDone {
  instance: string;
  done: boolean;
  /** A `done` with `machine` of an instance this host placed there: why fetching it back first failed (the flag is set anyway). @experimental */
  warning?: string;
}

/** One `sandboxes.list` entry (not the snapshot's {@link SandboxRow}). */
export interface SandboxEntry {
  name: string;
  /** With `sandboxes.list`'s `machines`: the machine defining it; absent for this host's. @experimental */
  machine?: string;
  /** The config root defining it: always in `sandboxes.list`, absent in `roots.list`. */
  root?: string;
  /** It says `isolation = "none"`: a host without a container runtime runs it too, for its own user. Absent when it doesn't, and in `roots.list`. */
  on_host?: boolean;
}

/** One `roots.list` entry: a config root this host knows of. @experimental */
export interface RootCandidate {
  /** Absolute, canonicalized (a root that's gone: as recorded). */
  root: string;
  /** Sorted; `[]` when `error` is set or there's no config file. */
  sandboxes: SandboxEntry[];
  /** Why the root's sandboxes can't be read (gone, a config that doesn't load). */
  error: string | null;
  /**
   * Set (`true`) on the asking link peer's fleet root on this host, listed last unless it's one of this host's
   * own roots: where code that peer places here goes. Absent otherwise.
   */
  fleet?: boolean;
  /** The name of the signed config this root is the copy of (exactly the copy, not a root inside it). Absent otherwise. */
  copy?: string;
  /** Set (`true`) on this host's `~/.devsandboxes`. Absent otherwise. */
  home?: boolean;
}

/** `machines.probe`'s answer: the machine's devsandbox, its member key, trust and allowances. @experimental */
export interface MachineProbe {
  version: string;
  protocol: number;
  /** The machine's member key (`ed25519:<64 lowercase hex>`): what `machines.add`'s `key` confirms. */
  key: string;
  /** The key's fingerprint, to show the user. */
  fingerprint: string;
  /** The machine's trust (under `full` no allowance applies). */
  trust: MemberTrust;
  /** The allowances the machine lends placed work now (its `member.get`'s). */
  allow: MemberAllow;
}

/** `machines.add`'s answer. @experimental */
export interface MachineAdded {
  name: string;
  /** The machine's devsandbox semver. */
  version: string;
  /** Set when that semver differs from this daemon's. */
  warning: string | null;
  /** The fleet both ends are in after the add. */
  fleet: MachineFleet;
  /**
   * When this host (not the fleet's authority) introduced the machine: the introduction proposed to the
   * authority (`fleet.propose`, best effort), its id there or why not. When the machine (not the authority)
   * introduced this host: that introduction, which the machine proposed (`membership.propose`, best effort).
   */
  proposed: FleetProposed | null;
  /**
   * On the fleet's authority, from a local client: what signing this host's configs (`~/.devsandboxes` and
   * `member.toml`'s `roots`) did, as `note:` lines. A failure is a note here, never a failed add.
   */
  configs: string[];
  /** The machine's allowances after the add's `allow`; `null` when none was given. */
  allow: MemberAllow | null;
}

/**
 * Who joined at `machines.add`: `target` the machine joined this host's fleet, `this` this host
 * joined the machine's, `new` a fleet of two (`control_plane` says which end, the machine under `control_plane: true`), `same`
 * both were in it already.
 * @experimental
 */
export type FleetJoined = 'target' | 'this' | 'new' | 'same';

/** `machines.add`'s `fleet`. @experimental */
export interface MachineFleet {
  /** The control plane's member name. */
  control_plane: string;
  joined: FleetJoined;
}

/**
 * How a removed member heard of it: `told` it answered `fleet.leave`, `leaving` it asked itself,
 * `unreachable` it wasn't reached (it keeps its control plane and entries until it is).
 * @experimental
 */
export type FleetHeard = 'told' | 'leaving' | 'unreachable';

/** A member a removal didn't reach. @experimental */
export interface FleetMissed {
  name: string;
  error: string;
}

/** `fleet.rm`'s answer: what a removal on the control plane reached. @experimental */
export interface FleetRemoved {
  /** Who's out of the fleet. */
  name: string;
  /** The control plane that ran it. */
  control_plane: string;
  leave: FleetHeard;
  /** Why `name` wasn't reached (`leave` is `unreachable`). */
  error: string | null;
  /** The other members the control plane links to that dropped it. */
  forgot: string[];
  /** Those it couldn't reach. */
  missed: FleetMissed[];
}

/** What a member's `fleet.place` names of the sandbox it runs. @experimental */
export interface FleetPlaceSpec {
  sandbox: string;
  /** The sandbox's config hash as the member's snapshot has it; `null` unknown (no image locality). */
  config_hash: string | null;
  build_hash: string | null;
  /** What the sandbox or one of its services needs of a GPU: `required` goes only where one is usable and lent (or on the member itself), `optional` prefers there; `null` none. */
  gpu: 'required' | 'optional' | null;
  /** The sandbox's `runtime`: only a host that has it takes it; `null` none, each host's default. */
  runtime: Runtime | null;
}

/** `fleet.place`'s params: a member's run, for the control plane to place. @experimental */
export interface FleetPlaceParams {
  spec: FleetPlaceSpec;
  /** The member's own capacity now. */
  capacity: Capacity;
  /** The machines the member reaches (a connected link, or a route over the link graph), its control plane among them: the only other candidates. */
  reachable: string[];
}

/** Where the control plane placed a member's run: the member that asked, the control plane, or another machine. @experimental */
export type FleetPlaceOn = 'requester' | 'control_plane' | 'machine';

/** `fleet.place`'s answer. @experimental */
export interface FleetPlaced {
  on: FleetPlaceOn;
  /** The machine, by the control plane's name for it (the control plane's own member name for `control_plane`). */
  machine: string;
  /** What the run's output starts with: `placed on <machine> (<reasons>)`, then `warning: … over cap: …` lines. */
  lines: string[];
}

/** A membership change proposed to the fleet's authority: its id there, or why it wasn't sent. @experimental */
export interface FleetProposed {
  /** The member the change is about. */
  name: string;
  authority: string;
  id: number | null;
  error: string | null;
}

/** A membership change signed on the authority: whom its push (`fleet.sync`) reached, and a revoke's removal. @experimental */
export interface FleetSigned {
  /** The member the change is about. */
  name: string;
  /** The entry signed, as the log says it (`revoke \`pi\``). */
  change: string;
  /** The machines the push reached. */
  pushed: string[];
  /** Those it didn't: they catch up on their next link. */
  unpushed: FleetMissed[];
  /** A revoke's removal: run here on the control plane, or the control plane's answer to `fleet.rm`. */
  removed: FleetRemoved | null;
  /** Why a revoke has no `removed` (the control plane not reached, or refusing). */
  error: string | null;
}

/** `machines.rm` on the fleet's authority: the machine's key revoked, pushed, then removed by the control plane. @experimental */
export interface MachineRmRevoked extends FleetSigned {
  type: 'revoked';
}

/** `machines.rm` on another member: the revoke proposed to the authority, approved there. @experimental */
export interface MachineRmProposed extends FleetProposed {
  type: 'proposed';
}

/** `machines.rm` of this host's own name: it left its fleet. @experimental */
export interface MachineRmLeft {
  type: 'left';
  /** This host's member name. */
  name: string;
  /** The control plane of the fleet it left (its own name when it was the control plane). */
  control_plane: string;
  /** The control plane's answer to this host's `fleet.rm`; `null` when this host was the control plane, or the control plane wasn't reached. */
  removed: FleetRemoved | null;
  /** Why the control plane wasn't reached. */
  error: string | null;
  /** This host's registry entries, dropped. */
  dropped: string[];
  /** Its own revoke proposed to the authority (another host's), best effort. */
  proposed: FleetProposed | null;
}

/** `machines.rm`'s answer. @experimental */
export type MachineRmResult = MachineRmRevoked | MachineRmProposed | MachineRmLeft;

/** A proposed membership change: a held introduction promoted to an `add`. @experimental */
export interface FleetChangeAdd {
  kind: 'add';
  introduction: MembershipIntroduction;
}

/** A proposed membership change: `name` out of the fleet (its key revoked). @experimental */
export interface FleetChangeRevoke {
  kind: 'revoke';
  name: string;
}

/** A proposed membership change: the proposer's own key from `old` to `new`, countersigned by `old`. @experimental */
export interface FleetChangeRotate {
  kind: 'rotate';
  name: string;
  old: string;
  new: string;
  /** `old`'s signature over the fleet, the name and `new` (128 lowercase hex digits). */
  by_old: string;
}

/** A proposed membership change: the fleet's control-plane role moved to member `name` (a `control_plane` entry). @experimental */
export interface FleetChangeControlPlane {
  kind: 'control_plane';
  name: string;
}

/** A membership change proposed to the authority (`fleet.propose`'s `op`). @experimental */
export type FleetChange = FleetChangeAdd | FleetChangeRevoke | FleetChangeRotate | FleetChangeControlPlane;

/** A proposal waiting on the authority (`proposals.json`). @experimental */
export interface FleetProposal {
  id: number;
  /** The member that proposed it. */
  from: string;
  op: FleetChange;
  /** When it came (unix seconds). */
  at: number;
}

/** `fleet.propose`'s answer: the proposal's id on the authority. @experimental */
export interface FleetQueued {
  id: number;
  pending: boolean;
}

/** `fleet.sync`'s answer: whether this host's log took something, its head after, and each config due here and not installed (with why), if any. @experimental */
export interface FleetSynced {
  changed: boolean;
  head: MembershipHead;
  install_error: string | null;
}

/** One link of a {@link FleetLinkReport}: to `peer`, in `state` since `since_ms` (unix ms, the reporter's clock); `dials`: the reporter dials it (has a shell there). @experimental */
export interface FleetLink {
  peer: string;
  dials: boolean;
  state: LinkState;
  since_ms: number;
}

/** A member's word on its links: its trust, whether its daemon stays up (keep-alive, or the control plane), each link it has, and the members it grants its ssh-agent to (sorted). @experimental */
export interface FleetLinkReport {
  member: string;
  trust: MemberTrust;
  always_on: boolean;
  links: FleetLink[];
  agent: string[];
}

/** A link report as it travels: the member's signed statement (kind `links`, its version only going up) over it. @experimental */
export interface FleetReport {
  statement: MembershipStatement;
  report: FleetLinkReport;
}

/** The link reports a host holds, one per member (`fleet.graph`, `graph.get`). @experimental */
export interface FleetGraph {
  reports: FleetReport[];
}

/** `fleet.report`'s answer: whether the control plane's graph took it as new. @experimental */
export interface FleetReported {
  changed: boolean;
}

/** `membership.approve`'s answer: the proposal's id, and what signing it did. @experimental */
export interface MembershipApproved extends FleetSigned {
  id: number;
}

/** `membership.rotate` on the fleet's authority: the `rotate` signed with the old key, the new key this host's now, pushed. @experimental */
export interface MembershipRotated extends FleetSigned {
  type: 'rotated';
  /** The new key, `ed25519:<64 lowercase hex>`. */
  key: string;
  fingerprint: string;
}

/** `membership.rotate` on another member: the `rotate` proposed to the authority; the new key waits in `member.key.next`. @experimental */
export interface MembershipRotateProposed extends FleetProposed {
  type: 'proposed';
  /** The next key, this host's once the signed `rotate` reaches it. */
  key: string;
  fingerprint: string;
}

/** `membership.rotate`'s answer. @experimental */
export type MembershipRotateResult = MembershipRotated | MembershipRotateProposed;

/** `membership.controlPlane` on the fleet's authority: the `control_plane` entry signed, pushed, then followed here (every link redials). @experimental */
export interface MembershipControlPlaneSigned extends FleetSigned {
  type: 'signed';
}

/** `membership.controlPlane` on another member: the `control_plane` entry proposed to the authority, approved there. @experimental */
export interface MembershipControlPlaneProposed extends FleetProposed {
  type: 'proposed';
}

/** `membership.controlPlane`'s answer. @experimental */
export type MembershipControlPlaneResult = MembershipControlPlaneSigned | MembershipControlPlaneProposed;

/** `machines.get`'s answer (a registered machine, an inbound or a routed one): what an ssh command to the machine needs. @experimental */
export interface MachineInfo {
  name: string;
  kind: MachineKind;
  /** What ssh takes, or an `ssh://` URL; `null` for an `inbound` machine. */
  target: string | null;
  /** The remote devsandbox as shell text; `null` is `devsandbox` on its `PATH`. */
  command: string | null;
  /** Config roots on the machine: what its daemon's `roots.list` last answered over its link (a routed one's: the control plane's view). */
  roots: string[];
  /**
   * The root a command on the machine with no root given takes: its signed config's copy (of several, the one
   * named `.devsandboxes`), else its `~/.devsandboxes`, else its only root (a routed one: its only root);
   * `null` when there's none (several roots, none of them the default; or none listed yet: `listed`).
   */
  default_root: string | null;
  /** Its link has answered `roots.list` since this daemon started (always `true` for a routed machine). */
  listed: boolean;
  /** This host grants its ssh-agent to this member, at its current key (`machines.set {agent}`, `member.toml`'s `[[agent]]`), whatever its kind. */
  agent: boolean;
  /** As {@link MachineRow.host_terminals}. */
  host_terminals: boolean;
}

/**
 * One registered machine, or an inbound neighbor up now (`kind` `inbound`), with its held link's state, or a
 * routed machine (`kind` `routed`: `state` whether a path to it starts with a link up here) (`machines.list`).
 * @experimental
 */
export interface MachineRow {
  name: string;
  kind: MachineKind;
  /** What ssh takes, or an `ssh://` URL; `null` for an `inbound` neighbor. */
  target: string | null;
  /** Config roots on the machine: what its daemon's `roots.list` last answered over its link, in that order (empty until it has; a routed one's: the control plane's view). */
  roots: string[];
  /** The remote devsandbox as shell text; `null` is `devsandbox` on its `PATH`. */
  command: string | null;
  /** This host grants its ssh-agent to this member, at its current key (`machines.set {agent}`, `member.toml`'s `[[agent]]`), whatever its kind. */
  agent: boolean;
  /** This host lets this member open terminals in its instances without a container, in the OS's sandbox only (`machines.set {host_terminals}`, `member.toml`'s `[[host-terminals]]`), at its current key. */
  host_terminals: boolean;
  state: LinkState;
  /** Why it's `unreachable` (or a root it refused). */
  error: string | null;
  /** The machine's devsandbox semver, from its link's last hello. */
  version: string | null;
  /** Its host's capacity, from its last snapshot; `null` before one carried it. */
  capacity: Capacity | null;
  /** Who introduced it, while this host's membership holds it as an introduction (capped: it introduces no one); `null` for a member of the log. */
  introduced_by: string | null;
  /** A routed machine's first hop (or the control plane whose view lists it); `null` for a machine this host links to. */
  via: string | null;
  /** As {@link SnapshotMachine.exposed_by}: the chain from the control plane while it's `worker` and exposed through another machine; `null` otherwise. */
  exposed_by: string[] | null;
  /** While `connected`: why it is behind the fleet's pinned build (it can't or won't take it; its link works); `null` otherwise. */
  behind: string | null;
  /** While `connected`: why this host is behind the fleet's pinned build, as its link to this machine decided; `null` otherwise. */
  behind_here: string | null;
}

/** What a remote caller reaches on this member: `worker` (its own roots and the fleet root, placed work under the worker policy) or `full` (the whole API). @experimental */
export type MemberTrust = 'worker' | 'full';

/** `member.get`'s answer (and `member.set`'s, after the change): this host as a fleet member (`member.toml`). @experimental */
export interface MemberInfo {
  /** `member.toml`'s `name`, else the hostname's first label; `null` when neither is a valid name. */
  name: string | null;
  /** The fleet's control plane: `'self'` on the control plane, else the control plane's member name; `null` in no fleet. */
  control_plane: string | null;
  trust: MemberTrust;
  /** `dev-builds` as the file says (`full` takes the fleet's pinned dev builds either way). */
  dev_builds: boolean;
  /** Config roots shown to the fleet besides those with instances (absolute). */
  roots: string[];
  /** The worker policy's allowances (`member.toml`'s `[allow]`). */
  allow: MemberAllow;
  /** This member's public key, `ed25519:<64 lowercase hex>` (made on first ask). */
  key: string;
  /** The key's fingerprint, `SHA256:` and 8 groups of 4 lowercase hex digits joined by `-`. */
  fingerprint: string;
  /** A pending rotation's next key (`member.key.next`), the key once a membership log listing it is taken; `null` when none is pending. */
  next: MembershipKey | null;
  /**
   * While this host is `worker` and exposed through another machine (this host's link graph): the chain
   * from the control plane, its last but one dialing this host (a shell here `worker` doesn't stop); `null` otherwise.
   */
  exposed_by: string[] | null;
  /**
   * On the fleet's authority: why the daemon's last try didn't pin this build (a dev build while the
   * control plane's platform differs or isn't known yet), until a pin is signed or none is due; `null` otherwise.
   */
  pin_skipped: string | null;
}

/**
 * `member.toml`'s `[allow]`: what the worker policy lets placed work ask of this host beyond its defaults, every key
 * present (the TOML's names in snake case). @experimental
 */
export interface MemberAllow {
  privileged: boolean;
  runtime_socket: boolean;
  host_network: boolean;
  global_services: boolean;
  dispatcher: boolean;
  inbox: boolean;
  initialize_command: boolean;
  publish: boolean;
  gpus: boolean;
  /** This host's env var names a config may read with `${localEnv:NAME}`. */
  local_env: string[];
  /** Host paths outside the fleet root that binds and build contexts may use (absolute). */
  binds: string[];
}

/** `member.set`'s `allow`: each allowance given is set, the rest kept; list entries added (once) or removed. @experimental */
export interface MemberAllowPatch {
  privileged?: boolean;
  runtime_socket?: boolean;
  host_network?: boolean;
  global_services?: boolean;
  dispatcher?: boolean;
  inbox?: boolean;
  initialize_command?: boolean;
  publish?: boolean;
  gpus?: boolean;
  /** Absolute paths. */
  binds_add?: string[];
  binds_rm?: string[];
  /** Env var names (no `:`, `}`, `=`). */
  local_env_add?: string[];
  local_env_rm?: string[];
}

/** A signed statement (a membership entry's, an introduction's): `signer` says, with `key`, the payload of that hash. @experimental */
export interface MembershipStatement {
  signer: string;
  key: string;
  kind: string;
  /** 64 lowercase hex digits. */
  payload_sha256: string;
  version: number;
  sig: string;
}

/** What every membership log entry carries besides its op's fields. @experimental */
export interface MembershipEntryBase {
  /** The previous entry's hash (64 lowercase hex; zeros for the genesis). */
  prev: string;
  /** The authority's signature over the op and `prev`; its `version` is the entry's number. */
  statement: MembershipStatement;
}

/** The first entry: the fleet's authority (its key signs every entry) and its control plane; `id` is random (32 hex). @experimental */
export interface MembershipGenesis extends MembershipEntryBase {
  op: 'genesis';
  id: string;
  authority: string;
  key: string;
  control_plane: string;
}

/** @experimental */
export interface MembershipAdd extends MembershipEntryBase {
  op: 'add';
  name: string;
  key: string;
}

/** @experimental */
export interface MembershipRevoke extends MembershipEntryBase {
  op: 'revoke';
  name: string;
  key: string;
}

/** `name`'s key goes from `old` to `new`, countersigned by `old` (`by_old`). @experimental */
export interface MembershipRotate extends MembershipEntryBase {
  op: 'rotate';
  name: string;
  old: string;
  new: string;
  by_old: string;
}

/** @experimental */
export interface MembershipControlPlane extends MembershipEntryBase {
  op: 'control_plane';
  name: string;
}

/** Config root `root` is now `version` (only ever higher, per root), its packed root hashing to `hash`. @experimental */
export interface MembershipConfig extends MembershipEntryBase {
  op: 'config';
  /** The config root's directory name. */
  root: string;
  version: number;
  /** sha256 of the packed root, 64 lowercase hex. */
  hash: string;
}

/** A dev build: its label, the one platform it runs on, and the sha256 of the binary (64 lowercase hex). @experimental */
export interface MembershipPinDev {
  kind: 'dev';
  semver: string;
  git: string;
  /** `<os>/<arch>`. */
  platform: string;
  sha256: string;
}

/** A release, and the sha256 of its `SHA256SUMS` file (64 lowercase hex). @experimental */
export interface MembershipPinPublished {
  kind: 'published';
  semver: string;
  sums_sha256: string;
}

/** The fleet's build is now `pin`, the `version`th pin (each the one before + 1); only the latest counts. @experimental */
export interface MembershipBuild extends MembershipEntryBase {
  op: 'build';
  version: number;
  pin: MembershipPinDev | MembershipPinPublished;
}

/** One entry of the membership log, a hash chain the fleet's authority signs. @experimental */
export type MembershipEntry = MembershipGenesis | MembershipAdd | MembershipRevoke | MembershipRotate | MembershipControlPlane | MembershipConfig | MembershipBuild;

/** A member's signed word for a key the authority hasn't added: capped until it does. @experimental */
export interface MembershipIntroduction {
  name: string;
  key: string;
  introducer: string;
  statement: MembershipStatement;
}

/** A membership log and the introductions held beside it, as stored (`membership.json`). @experimental */
export interface MembershipStored {
  entries: MembershipEntry[];
  introductions: MembershipIntroduction[];
}

/** Where a log stands: its length, last entry's hash and genesis hash (64 lowercase hex each; zeros when empty). @experimental */
export interface MembershipHead {
  len: number;
  hash: string;
  genesis: string;
}

/** @experimental */
export interface MembershipKey {
  key: string;
  fingerprint: string;
}

/** A held introduction: who, by whom, the introduced key's fingerprint. @experimental */
export interface MembershipIntroduced {
  name: string;
  introducer: string;
  fingerprint: string;
}

/** What a stored log says; all empty in no fleet's log. @experimental */
export interface MembershipSummary {
  authority: string | null;
  control_plane: string | null;
  members: Record<string, MembershipKey>;
  introductions: MembershipIntroduced[];
  head: MembershipHead;
}

/** `membership.get`'s answer (and `membership.adopt`'s, after it). @experimental */
export interface MembershipInfo {
  /** `null` in no fleet's log. */
  stored: MembershipStored | null;
  summary: MembershipSummary;
  /** A pending rotation's next key (`member.key.next`); `null` when none is pending. */
  next: MembershipKey | null;
}

/** One process of an instance, as `ps` printed it. */
export interface ProcessRow {
  pid: string;
  ppid: string;
  args: string;
}

/** One tracked run of an instance's helper (`devsbd run ls`). */
export interface RunRow {
  id: string;
  /** `running`, `lost`, or with its code: `exited 4`, `killed 9`. */
  state: string;
  /** RFC 3339. */
  started: string;
  /** The command, space-joined. */
  argv: string;
}

/** A running instance's processes and runs (`instances.procs`). */
export interface ProcsListing {
  processes: ProcessRow[];
  /** The pids are the container's own, so the process can be signalled; false for the runtime's host-side `top` fallback. */
  signalable: boolean;
  /** Oldest first; `[]` without a helper that tracks runs. */
  runs: RunRow[];
  /** The helper's sessions, oldest first; absent without a helper that has them. */
  sessions?: SessionRow[];
}

/** One of an instance's helper sessions (`devsandbox exec`'s resumable shells and commands; `devsbd session ls`). */
export interface SessionRow {
  id: string;
  /** As a run's: `running`, `lost`, `exited 0`, `killed 9`. */
  state: string;
  /** A client is attached (only ever while running). */
  attached: boolean;
  /** RFC 3339. */
  started: string;
  /** The command, space-joined. */
  argv: string;
}

/** Why an instance has no listing: no such instance, not running, or the listing failed. */
export interface ProcsError {
  error: string;
}

/** One instance's `instances.procs` entry. */
export type InstanceProcs = ProcsListing | ProcsError;

/** `instances.buildLog`'s answer: the end of the instance's build log. */
export interface BuildLogTail {
  text: string;
  /** Earlier lines were left out. */
  cut: boolean;
}

/** `instances.buildLog`'s answer with `offset`: the log's bytes from there. */
export interface BuildLogPage {
  /** At most 128 KiB of the log as UTF-8 (invalid bytes as U+FFFD). */
  text: string;
  /** The offset after them: the next page's. */
  next: number;
  /** A pty log (its header's `# tty` line). */
  tty: boolean;
  /** Nothing comes after: `next` is the log's end and the instance wasn't in flight. */
  complete: boolean;
}

/** `sessions.list`'s answer: the helper's `session ls` lines, oldest first. */
export interface SessionsList {
  /** `<id> <state> <attached|detached|-> <started> <argv…>`. */
  sessions: string[];
}

/** `containers.logs`'s answer: the container's last output lines. */
export interface ContainerLogs {
  text: string;
}

/** `sandboxes.get`'s answer: the sandbox's config as TOML text. */
export interface SandboxConfig {
  /** The table as written, `extends` included. */
  original: string;
  /** Merged with what it `extends`, or why it doesn't merge. */
  resolved: string;
  /** The merged table's config hash; empty when it doesn't merge. */
  hash: string;
}

/** `services.get`'s answer: the service's table as TOML text (services don't `extends`). */
export interface ServiceConfig {
  original: string;
}

/** `config.findings`' answer: what in a config root's file breaks under `identity = "host"`. */
export interface ConfigFindings {
  file: string;
  /** A `yaml` file isn't rewritten: `config.migrate` answers `unsupported`. */
  format: 'toml' | 'yaml';
  /** What `config.migrate` takes back, to refuse a file changed meanwhile (`conflict`). */
  fileHash: string;
  findings: IdentityFinding[];
}

/** One identity finding of a config. */
export interface IdentityFinding {
  /** Stable while its table, key and value are unchanged. */
  id: string;
  /** Where it's written: `template.<name>` | `sandbox.<name>`. */
  table: string;
  kind: 'root-target' | 'root-env' | 'root-path' | 'root-user';
  key: string;
  value: string;
  /** The update as a line for a person; `null`: fixed by hand. */
  edit: string | null;
  /** The sandboxes it applies to; empty for a template no sandbox uses. */
  sandboxes: string[];
  /** The user chose to continue as is (`config.ack`). */
  acked: boolean;
}

/** `config.migrate`'s answer. */
export interface ConfigMigrated {
  /** Findings fixed; 0 wrote nothing. */
  edits: number;
  /** This root's instances whose config hash the rewrite changed (they need a rebuild). */
  drifted: string[];
}

/** `config.ack`'s answer: every acked finding id of the root, sorted. */
export interface ConfigAcked {
  acked: string[];
}

/** What `forwards.rm()` stopped. */
export interface ForwardRemoved {
  ok: true;
  local: string;
  /** A configured forward stays stopped until its owner runs again. */
  configured: boolean;
}

/** A credential call held for a permission (`access.pending`). */
export interface AccessRequest {
  /** `R-` and 12 characters: what `access.decide` takes. */
  id: string;
  instance: string;
  instance_id: string;
  sandbox: string;
  credential: string;
  /** The credential's kind, e.g. `github`. */
  kind: string;
  scope: string;
  /** The repo the call names, for a repo-fenced scope. Control characters escaped. */
  repo: string | null;
  /** The call's HTTP method. Control characters escaped. */
  method: string;
  /** The call's path, query dropped. Control characters escaped. */
  route: string;
  /**
   * A presence request's target (the tag or ref it acts on): answered `once`
   * or `instance` only, `always` is `invalid`. Control characters escaped.
   */
  presence: string | null;
  /**
   * A login request's tokens (`scope` is `login`, the call is the token
   * exchange): answered `once` or `deny` only, never kept.
   */
  login: AccessLogin | null;
  /** Unix seconds. */
  opened_at: number;
  /** A call waits on it now; else only a late answer is left (a `once` then grants the next matching call). */
  held: boolean;
  /** Calls held on it now. */
  waiting: number;
}

/** What a login request would store under its `credential`. */
export interface AccessLogin {
  /** Whose tokens they are, as the provider's token response names them; `null` when the claim names no account field (an MCP server's login). Control characters escaped. */
  account: string | null;
  /** No credential by that name yet: `once` may carry the `name` of the one to create; else it replaces that credential's token, or adds a profile's secret to it (`replaces` `null`), taking no `name`. */
  new: boolean;
  /** The profile whose secret the login writes (`credential` is then `<name>@<profile>`); `null` for the credential's shared secret. */
  profile: string | null;
  /** The claim's terms note. Control characters escaped. */
  note: string | null;
  /**
   * What the login overwrites on an existing credential, as the home's store and `credentials.toml` describe
   * it (`<at>` RFC 3339 UTC): `a pasted token`, `a pasted token, expires|expired <at>`, `a login, renewable`,
   * `a login, renewable until <at>`, `a login, its refresh token expired <at>`, `a login, expires|expired <at>`,
   * `a login, no expiry`, `nothing stored`, or `unknown (cannot read the store: <why>)`; `null` when `new`, and
   * for a profile's secret added to an existing credential (`new` false), whose other secrets stay.
   * A confirmed login is refused, nothing stored, when the credential reads otherwise by then.
   * Control characters escaped.
   */
  replaces: string | null;
}

/** `access.pending`'s answer: unanswered requests, oldest first. */
export interface AccessPending {
  requests: AccessRequest[];
}

/**
 * How `access.decide` answers: once, this instance (until its `rm`), always (a rule for its sandbox), deny (kept).
 * A presence request takes no `always`; a login request only `once` or `deny`, kept by neither.
 */
export type AccessAnswer = 'once' | 'instance' | 'always' | 'deny';

/** `access.decide`'s answer: the request as it was answered. */
export interface AccessDecided {
  request: AccessRequest;
}

/** How `access.claimDecide` answers a pending claim version: approve it, or drop it (it is deleted). */
export type ClaimAnswer = 'approve' | 'drop';

/** `access.claimDecide`'s answer: what was done, as `devsandbox access approve` says it. */
export interface ClaimDecided {
  /** `approved claim version <short> for …` or `dropped pending claim version <short> of …`, naming the credential. */
  line: string;
  /** An approved version fencing org routes on a credential naming no orgs: the broker refuses those routes until `orgs` is set. */
  note: string | null;
}

/**
 * `access.ls`'s answer: this host's credentials, sorted by name, as `devsandbox access ls --json` lists them
 * (without its folders' GitHub fences, nor the fields it keeps on each credential for its shared secret). Never
 * a secret's value. Rule repos, instance names and presence targets come from configs and sandboxes as they are:
 * print them as plain text.
 */
export interface AccessListing {
  credentials: AccessCredential[];
}

/** A credential in `credentials.toml`, with its secrets (`access.ls`). */
export interface AccessCredential {
  name: string;
  /** Its claim kind, e.g. `github`. */
  kind: string;
  /** Where its secrets are kept: `file`. */
  source: string;
  /** The profiles its shared secret is for; `null`: every profile. */
  profiles: string[] | null;
  /** The scopes it may grant at most; `null`: every scope. */
  max: string[] | null;
  members?: string[];
  approvers?: string[];
  delegate?: string[];
  as?: string[];
  /** Its token may reach every repo the account can access (`login --broad`). */
  broad: boolean;
  orgs: string[];
  /** Its latest approved claim version fences org routes (refused while `orgs` is empty). */
  org_fence: boolean;
  approved: AccessVersion[];
  /** Claim versions a sandbox asked for, not approved yet (`access.claimDecide`). */
  pending: AccessVersion[];
  /** Its standing permissions: an always answer leaves one with its request's `id`; one without was written by hand. */
  rules: AccessRule[];
  /** The shared secret first, then each profile's (`<name>@<profile>`). */
  secrets: AccessSecret[];
}

/** A claim version of a credential (`version`: the full hash). */
export interface AccessVersion {
  version: string;
  /** The latest approved one. */
  latest: boolean;
  /** Neither latest nor taken by an instance here. */
  unused: boolean;
}

/** A standing permission on a credential (an always answer, or written by hand in `credentials.toml`). */
export interface AccessRule {
  scope: string;
  repo?: string;
  sandbox?: string;
  profile?: string;
  /** The permission request (`R-…`) that left it, what `access.revoke` takes; absent: written by hand. */
  id?: string;
}

/** One secret of a credential: its shared one (`profile` `null`) or a profile's. */
export interface AccessSecret {
  /** `<name>` or `<name>@<profile>`. */
  key: string;
  profile: string | null;
  /** The shared secret's: the profiles it reaches. */
  reach?: AccessReach;
  /** A profile's secret stored without its `for.<profile>` table in `credentials.toml`: never used. */
  untracked?: boolean;
  token: AccessToken;
  /** Marked broken (a refused refresh, a revoked token): `devsandbox login` replaces it. */
  broken: AccessBroken | null;
  /** When it stops working, when known. */
  expires?: AccessExpires;
  /** The instances here that take it. */
  instances: AccessUse[];
  /** Answers kept for it (this instance, deny), until the instance's `rm` or `access.revoke`. */
  answers: AccessKeptAnswer[];
}

/** The profiles a shared secret reaches: `profiles` (`null`: every profile) but those in `except`, which hold their own. */
export interface AccessReach {
  profiles: string[] | null;
  except: string[];
}

/** What a secret's store holds, never its value. */
export type AccessToken = AccessTokenStatic | AccessTokenOAuth | AccessTokenMissing | AccessTokenUnreadable;

/** A pasted token. */
export interface AccessTokenStatic {
  type: 'static';
}

/** A login's tokens. Unix seconds. */
export interface AccessTokenOAuth {
  type: 'oauth';
  expires_at: number | null;
  refresh_expires_at: number | null;
  refreshable: boolean;
  scope: string | null;
}

/** Nothing stored: `devsandbox login <key>`. */
export interface AccessTokenMissing {
  type: 'missing';
}

/** The store couldn't be read. */
export interface AccessTokenUnreadable {
  type: 'unreadable';
  error: string;
}

/** Why and since when (RFC 3339) a secret is marked broken. */
export interface AccessBroken {
  at: string;
  reason: string;
}

/** A secret's end (`at`, unix seconds), as of the call. */
export interface AccessExpires {
  at: number;
  /** Whole days left. */
  days: number;
  expired: boolean;
  /** Within the warning window (14 days), not expired yet. */
  warn: boolean;
}

/** An instance here taking a secret, at the claim version it runs. */
export interface AccessUse {
  instance: string;
  version: string;
  /** That version is approved. */
  approved: boolean;
  /** Its config can't be read (the reason): the secret it takes can't be told, so it is listed under each of the kind's. */
  unknown?: string;
}

/** An answer kept for one instance's requests (`access.json`). */
export interface AccessKeptAnswer {
  /** The permission request (`R-…`) that left it, what `access.revoke` takes. */
  id: string;
  instance_id: string;
  instance: string;
  /** The secret's key, `<name>` or `<name>@<profile>`. */
  credential: string;
  scope: string;
  repo?: string;
  /** A presence request's: the call and the ref or tag it acts on. */
  presence?: AccessPresence;
  answer: 'instance' | 'deny';
  /** RFC 3339. */
  at: string;
}

/** The call a presence answer was kept for, and its target. */
export interface AccessPresence {
  route: string;
  target: string;
}

/** `access.revoke`'s answer: what was dropped, as `devsandbox access revoke <request>` says it. */
export interface AccessRevoked {
  /** `dropped the rule of request <id> on …` or `dropped the <answer> answer of request <id> (…)`, ending `its calls are asked again`. Control characters escaped. */
  line: string;
}

/** The web dashboard's server, as `web.*` answer and `web.changed` carries. */
export interface WebStatus {
  /** The daemon wants it running (`[web] enabled`), restarting it when it dies. */
  enabled: boolean;
  /** Listening, its address line printed. */
  running: boolean;
  /** The server's process while there is one. */
  pid: number | null;
  port: number;
  /**
   * The reaches that are on (`local`, `network`, `tailscale`, in that order): the wanted run's, or,
   * stopped, those a start without reaches would use (the saved ones, else the default: `tailscale` when
   * this build has the Tailscale sidecar and its node has logged in before, else `local`).
   */
  reaches: WebReach[];
  /**
   * Every reach a start can turn on, with its address: `tailscale` only when this build has the Tailscale
   * sidecar, showing the last state its node reported (`web.changed` follows each).
   */
  choices: WebReachChoice[];
  /** The address of each reach that is on and has one now: `local`'s, the network's, then the node's once it is ready. */
  urls: string[];
  /** Why the last run ended or couldn't start (the port in use, the Tailscale sidecar exiting, …). */
  error: string | null;
  /** Runs started again after one ended, since the last `web.start`. */
  restarts: number;
}

/**
 * One place the web dashboard is reached from, a listener each: this machine (`127.0.0.1`), the network in
 * plain HTTP (the LAN address only), or the tailnet's devices in HTTPS on its own tailnet node
 * `devsandbox-<machine>`.
 */
export type WebReach = 'local' | 'network' | 'tailscale';

/** One reach `web.start` can turn on, as `web.status` lists it. */
export interface WebReachChoice {
  reach: WebReach;
  /** In {@link WebStatus.reaches}. */
  on: boolean;
  /**
   * A start with it can succeed now: for `tailscale`, false only while its running node reports HTTPS
   * certificates off in the tailnet.
   */
  available: boolean;
  /**
   * For `tailscale`, its node's state when not ready: `log in at <url>` (once, to add it to the
   * tailnet), connecting, or HTTPS certificates off; else why it isn't available.
   */
  why: string | null;
  /**
   * The address a device opens with it; none when it has none now (no LAN address, for `network`; the
   * node not ready, for `tailscale`: `https://<its DNS name>/` once it is).
   */
  address: string | null;
}

/** A paired web device (`webDevices.*`): never its token or the token's hash. */
export interface WebDevice {
  /** `D-` and 12 characters. */
  id: string;
  name: string;
  /** Unix seconds. */
  paired: number;
  /** Unix seconds, written at most hourly. */
  last_seen: number;
  /** It may open terminals in this host's instances without a container, in the OS's sandbox only (`webDevices.set`). */
  host_terminals: boolean;
}

/** `webDevices.list`'s answer. */
export interface WebDevicesList {
  devices: WebDevice[];
}

/** `webDevices.verify`'s answer: the token's device, or `null`, and its {@link WebDevice.host_terminals}. */
export interface WebDeviceVerified {
  device: string | null;
  host_terminals: boolean;
}

/** `webPairing.open`'s answer. */
export interface PairingOpened {
  /** `P-` and 12 characters. */
  id: string;
  /** 6 digits: what the device shows, typed to approve it. */
  code: string;
  /** The requesting browser's alone: what `webPairing.wait` takes. */
  secret: string;
}

/** Where a pairing request stands; `pending`: call `webPairing.wait` again. `unknown`: no such request for this secret, or its outcome already answered. */
export type PairingState = 'approved' | 'denied' | 'expired' | 'pending' | 'unknown';

/** `webPairing.wait`'s answer. */
export interface PairingWaited {
  state: PairingState;
  /** The device's token, its cookie: `approved` only. */
  token?: string;
  /** The device's id: `approved` only. */
  device?: string;
}

/** A pending pairing request (`webPairing.pending`): never its code or secret. */
export interface PairingRequest {
  id: string;
  /** The device's name, from its User-Agent. */
  name: string;
  /** Where it connected from. */
  address: string;
  /** Seconds since it opened. */
  age: number;
}

/** `webPairing.pending`'s answer: open requests, oldest first. */
export interface PairingPending {
  requests: PairingRequest[];
}

/** `webPairing.decide`'s answer. */
export interface PairingDecided {
  /** The request's id. */
  request: string;
  approved: boolean;
  /** The device the approval paired. */
  device?: WebDevice;
}

/** `inbox.changed` params: the store changed, re-fetch. */
export interface InboxChanged {
  /** Grows per change this daemon saw; compare within one connection only. */
  generation: number;
}

/** `inbox.shown` params: a container message worth a status line. */
export interface InboxShown {
  instance: string;
  /** The dashboard's status-line text. */
  line: string;
}

/** `forwards.status` params: a one-line forward status. */
export interface ForwardsStatus {
  line: string;
}

/** `opens.done` params: what became of one URL a container opened, told by the host that knows (the instance's host for a refusal at intake or a failed delivery, the opening host for the rest). */
export interface OpensDone {
  /** The instance, `machine/name` for one on another fleet member. */
  instance: string;
  /** The URL opened (rewritten to a forward's port), or the one given when nothing opened. */
  url: string;
  /** The profile it opened in; `null` for none, and for a refusal at intake. */
  profile: string | null;
  outcome: 'opened' | 'refused' | 'failed';
  /** Why it was refused or failed; for `opened`, the loopback ports that couldn't be forwarded, else `null`. */
  why: string | null;
  /** The dashboard's status-line text. */
  line: string;
}

/**
 * What every verb (`run`, `rebuild`, `start`, `stop`, `rm`, `services.rebuild`) takes: the config
 * root and the env the verb runs with (the caller's whole env, never the
 * daemon's).
 */
export interface VerbParams {
  /** Absolute config root (the CLI's `-C`); with `machine`, a path on that machine. */
  root: string;
  env: Record<string, string>;
  /**
   * Run it on that machine (a fresh ssh); answered as it answers there. A
   * hang-up cancels it there unless `detach`, and so does this daemon exiting.
   * @experimental
   */
  machine?: string;
}

/** A terminal's size in cells. */
export interface TtySize {
  cols: number;
  rows: number;
}

/** `run` params: the CLI's flags. */
export interface RunParams extends VerbParams {
  sandbox: string;
  name?: string | null;
  branch?: string | null;
  base?: string | null;
  /**
   * The new instance's profile (`--profile`), one the sandbox allows (its
   * `profiles`); otherwise the run fails. Absent: the profile last chosen for
   * this sandbox while still allowed, else its first.
   */
  profile?: string | null;
  /** The run record arrives on `stdout` (and in a detached answer's `record`). */
  json?: boolean;
  /** Probe the runtime's user-namespace mode again instead of using the cached result (`--reprobe`). */
  reprobe?: boolean;
  /** Answer once the instance is registered. */
  detach?: boolean;
  /**
   * Run the verb's commands on a pty of this size (each side 1 to 1000), so
   * output is coloured and `docker build` shows its TTY progress, as on a
   * terminal; `stdout` then carries both streams, with `\r\n` line ends and
   * terminal escapes. The build log records the size. Absent: pipes, plain output.
   */
  tty?: TtySize | null;
  /**
   * Ask the fleet's control plane where to run it (`run --place`; not with `machine`).
   * Without it the run stays on this host. Placed on a machine, the code
   * moves there first and the answer and `progress` carry `machine`.
   * @experimental
   */
  place?: boolean;
  /**
   * The id the placing host minted for this placed run, which only that
   * host's daemon sends with the run it forwards over its link: `P-` and
   * 12 Crockford base32 characters. A local client's is `denied`, and so
   * is one outside the placer's fleet root on this host.
   */
  placement?: string | null;
  /**
   * Where a claim version its credential hasn't approved would refuse the
   * run, answer `approve` (`data`: `credential`, short `version`), rolled
   * back and the version recorded pending; approve it, then resend.
   */
  ask?: boolean;
}

/** `rebuild` params: `instance` or `all: true`. */
export interface RebuildParams extends VerbParams {
  instance?: string | null;
  all?: boolean;
  force?: boolean;
  /** As {@link RunParams.reprobe}. */
  reprobe?: boolean;
  detach?: boolean;
  /** As {@link RunParams.tty}. */
  tty?: TtySize | null;
}

/** `start` params: `instance` or `all: true`. */
export interface StartParams extends VerbParams {
  instance?: string | null;
  all?: boolean;
  detach?: boolean;
  /** As {@link RunParams.tty}. */
  tty?: TtySize | null;
}

/** `stop` params: `instance` or `all: true`. */
export interface StopParams extends VerbParams {
  instance?: string | null;
  all?: boolean;
  /** A hang-up before the answer leaves it running instead of cancelling it; the answer still comes at the exit. */
  detach?: boolean;
}

export interface RmParams extends VerbParams {
  instance: string;
  /** `true` deletes the branch, `false` keeps it; absent: merged or gone branches go, local work stays. */
  deleteBranch?: boolean | null;
  force?: boolean;
  /** Where the branch question would come up, answer `confirm` (the question as its `message`) having removed nothing; resend with `deleteBranch`. */
  ask?: boolean;
  /** A hang-up before the answer leaves it running instead of cancelling it; the answer still comes at the exit. */
  detach?: boolean;
}

/** `services.rebuild` params: the service's name in the config root. */
export interface ServicesRebuildParams extends VerbParams {
  name: string;
  /** A hang-up before the answer leaves it running instead of cancelling it; the answer still comes at the exit. */
  detach?: boolean;
}

/** `gc` params: the config root's unused services and networks, orphaned shell history, per-instance caches and bind dirs (with `force` only: no prompt can answer) and the host's dangling agent links. */
export interface GcParams extends VerbParams {
  /** Delete orphaned shell history, per-instance caches and bind dirs; without it they are kept. */
  force?: boolean;
  /** A hang-up before the answer leaves it running instead of cancelling it; the answer still comes at the exit. */
  detach?: boolean;
}

/** A verb's answer once it exited 0. */
export interface VerbResult {
  /** The instance it acted on; `null` for `all` or when unknown. */
  instance: string | null;
  exit: 0;
  /** A `run` placed on another machine: that machine (the instance is `<machine>/<instance>`). @experimental */
  machine?: string;
}

/** A `detach` verb's early answer; the verb runs on. */
export interface VerbDetached {
  instance: string | null;
  detached: true;
  /** As {@link VerbResult.machine}. @experimental */
  machine?: string;
  /** `run` with `json`: the in-flight instance's record. */
  record?: RunRecord;
}

/** `data` of a `failed` error: the verb exited non-zero. */
export interface VerbFailedData {
  exit: number;
  instance: string | null;
}

/** What a host may lack that `devsandbox install deps` can install there. */
export type MissingDep = 'gvisor-docker' | 'gvisor-podman' | 'bubblewrap' | 'bubblewrap-profile';

/** `data` of a `missing-deps` error: refused, having made nothing, until these are installed on the verb's host. */
export interface VerbMissingDepsData {
  exit: number;
  instance: string | null;
  deps: MissingDep[];
}

/** `output` params: a chunk of a verb's stdout or stderr. */
export interface VerbOutput {
  /** The verb request's id. */
  request: number;
  stream: 'stdout' | 'stderr';
  /** UTF-8 (lossy), as read. */
  data: string;
}

/** `progress` params: a verb's instance changed phase. */
export interface VerbProgress {
  request: number;
  instance: string;
  /** `preparing`, `building`, `creating`, a lifecycle step, or `failed`. */
  phase: string;
  /** As {@link VerbResult.machine}. @experimental */
  machine?: string;
}

/** `closing` params: the daemon is exiting; connect again (which starts a new one). */
export interface Closing {
  reason: 'handoff' | 'idle' | 'shutdown';
}

/** Any daemon notification, known or not (the `notification` event). */
export interface ApiNotification {
  method: string;
  params: unknown;
}

/** Why a connection closed (the `close` event). */
export interface ApiClose {
  /** The relay's exit code: 0 after `close()`, 75 when the daemon hung up. */
  code: number | null;
  signal: NodeJS.Signals | null;
}

/** Events an {@link Api} emits, by name. Notifications need `subscribe()` first. */
export interface ApiEvents {
  'inbox.changed': InboxChanged;
  'inbox.shown': InboxShown;
  'instances.changed': {};
  /** A root this connection watches (`instances.watch`); needs the `instances` topic. */
  'instances.snapshot': InstancesSnapshot;
  'forwards.changed': {};
  'forwards.status': ForwardsStatus;
  /** One open's outcome; needs the `opens` topic. */
  'opens.done': OpensDone;
  /** What `roots.list` lists moved; needs the `roots` topic. */
  'roots.changed': {};
  /** What `access.pending` lists changed, or `credentials.toml` or `access.json` (kept answers) did; needs the `access` topic (local clients only). */
  'access.changed': {};
  /** The web server started, stopped, died or is restarting; needs the `web` topic (local clients only). */
  'web.changed': WebStatus;
  /** What `webPairing.pending` lists changed; needs the `web` topic (local clients only). */
  'webPairing.changed': {};
  /** A web device was paired, renamed or revoked; needs the `web` topic (local clients only). */
  'webDevices.changed': {};
  /** A verb request's output; sent to its connection, no `subscribe` needed. */
  output: VerbOutput;
  /** A verb request's phase change; sent to its connection, no `subscribe` needed. */
  progress: VerbProgress;
  closing: Closing;
  /** Every notification, including ones this package doesn't know yet. */
  notification: ApiNotification;
  /** The relay exited; pending calls were rejected with code `closed`. */
  close: ApiClose;
}

/** Params and result of each typed method, for {@link Api}'s `call`. */
export interface ApiMethods {
  'inbox.threads.list': { params: { view?: InboxView }; result: ThreadSummary[] };
  'inbox.thread.get': { params: ThreadAddress; result: ThreadDetail };
  'inbox.thread.markRead': { params: ThreadAddress; result: OkResult };
  'inbox.thread.act': { params: ThreadAddress & { action: string }; result: OkResult };
  'inbox.thread.reply': { params: ThreadAddress & { text: string }; result: OkResult };
  'inbox.thread.done': { params: ThreadAddress; result: OkResult };
  'inbox.thread.reopen': { params: ThreadAddress; result: OkResult };
  /** Merge `answers` (any subset) into an open form's draft; no event. */
  'inbox.form.saveDraft': { params: FormParams; result: OkResult };
  /** Submit an open form: `answers` over the draft over the defaults; the owner gets one `submit` event. */
  'inbox.form.submit': { params: FormParams; result: OkResult };
  'inbox.notify.dismiss': { params: NotifyTarget; result: OkResult };
  'inbox.notify.markRead': { params: NotifyTarget; result: OkResult };
  /**
   * `depth`: `disk` (state + config, statuses `unknown`), `listing` (+ statuses, drift), `full` (+ cpu/mem; the default).
   * `machine`: ask that machine (its `dir`), answered as it answers; `not-found` for a machine that isn't registered.
   */
  'instances.list': { params: { dir: string; depth?: SnapshotDepth; machine?: string }; result: InstancesList };
  /**
   * Push `instances.snapshot` for config root `dir` (absolute) while connected; subscribe to
   * `instances` first (else `invalid`). The first one comes at once (cached, or from disk).
   * `machines`: every push also carries the machines' rows and `machines`.
   */
  'instances.watch': { params: { dir: string; machines?: boolean }; result: OkResult };
  /** Stop `instances.watch`ing `dir`; not watching it is fine. */
  'instances.unwatch': { params: { dir: string }; result: OkResult };
  /**
   * `not-found` when nothing matches. `machines`: this host and every machine (5 s each); a
   * `not-found` then names the machines that didn't answer.
   * `machine` (here and on every instance, container and config method below): ask that machine,
   * answered as it answers; `not-found` for a machine that isn't registered.
   */
  'instances.resolve': { params: { name: string; machines?: boolean; machine?: string }; result: InstancesResolved };
  /** SIGINT an in-flight `run`/`rebuild` (it rolls back or records failed); `invalid` when not in flight. */
  'instances.cancel': { params: { instance: string; machine?: string }; result: InstanceCancelled };
  /** Per named instance (exact names), its processes and runs or an `error`; a per-instance failure never fails the call. */
  'instances.procs': { params: { instances: string[]; machine?: string }; result: Record<string, InstanceProcs> };
  /**
   * `instance`: exact name or instance id; `lines` default 500, at most 10000. `null`: no build log yet.
   * A pty log is replayed: plain lines, or with `ansi` lines carrying SGR escapes only.
   */
  'instances.buildLog': { params: { instance: string; lines?: number; ansi?: boolean; offset?: number; machine?: string }; result: BuildLogTail | BuildLogPage | null };
  /** Signal a process in the instance's container (exact name; `pid` from `instances.procs`, digits). */
  'instances.signal': { params: { instance: string; pid: string; signal: 'TERM' | 'KILL'; machine?: string }; result: OkResult };
  /** Exact name; `invalid` for a bad or taken name, or an instance mid-build. */
  'instances.rename': { params: { instance: string; newName: string; machine?: string }; result: InstanceRenamed };
  /** Exact name; `invalid` for a profile its sandbox doesn't allow (or an allowed set that can't be told), or an instance mid-build. Also the sandbox's last profile. */
  'instances.setProfile': { params: { instance: string; profile: string; machine?: string }; result: InstanceProfileSet };
  /** Set or clear the done flag (exact name); idempotent. */
  'instances.done': { params: { instance: string; done: boolean; machine?: string }; result: InstanceDone };
  /**
   * The instance's resumable sessions (exact name or instance id, its config root `root`); `unsupported` without a
   * helper, or when its daemon isn't root. Of an instance without a container: this host's command line and
   * dashboard, a machine or web device with its permission (`device`: that device's token), and only one in the
   * OS's sandbox for the last two; `denied` for others.
   */
  'sessions.list': { params: { root: string; instance: string; machine?: string; device?: string }; result: SessionsList };
  /** End session `id` (SIGHUP, then SIGKILL); params as `sessions.list`'s. */
  'sessions.rm': { params: { root: string; instance: string; id: string; machine?: string; device?: string }; result: OkResult };
  /** `devsandbox-…` containers only; `lines` default 50, at most 10000. */
  'containers.logs': { params: { container: string; lines?: number; machine?: string }; result: ContainerLogs };
  /** `devsandbox-…` containers only: the runtime's inspect JSON (docker's: an array of one object). */
  'containers.inspect': { params: { container: string; machine?: string }; result: unknown };
  /**
   * The config root's sandboxes, sorted; `[]` without a config file. `machines`: then every
   * machine's listed roots' (5 s; one that doesn't answer adds nothing, see `machines.list`).
   */
  'sandboxes.list': { params: { root: string; machines?: boolean; machine?: string }; result: SandboxEntry[] };
  /**
   * This host's config roots: every one its instances were made from, `~/.devsandboxes`, the signed configs'
   * copies and `member.toml`'s `roots`; sorted. What a machine's roots are to the hosts linked to it.
   * @experimental
   */
  'roots.list': { params: {}; result: RootCandidate[] };
  /**
   * Dial a target over ssh and read its member key; `failed` when ssh or the hello fails. `command`: the
   * machine's devsandbox as shell text (default `devsandbox`); `invalid` when empty.
   * @experimental
   */
  'machines.probe': { params: { target: string; command?: string }; result: MachineProbe };
  /**
   * Register a machine (no config roots: its own daemon lists them); `invalid` for a taken name or an empty
   * `command`. `command` as `machines.probe`'s, saved as the machine's. `control_plane`: the machine is
   * the control plane of the new fleet; `denied` when either end is in a fleet whose control plane it isn't. `key`: the machine's
   * key as the user confirmed it (`machines.probe`'s); `denied` when the machine's differs. Writes both ends'
   * membership logs (`denied` for another fleet's log, a fork, a capped member letting a host in). `agent`:
   * grant this host's ssh-agent to the machine by `key` once it's added. `allow`: allowances set on the
   * machine as its own `member.set {allow}` over the add's ssh session, after every check (`invalid` up front
   * for a bad one).
   * @experimental
   */
  'machines.add': { params: { target: string; name?: string; control_plane: boolean; key: string; agent?: boolean; command?: string; allow?: MemberAllowPatch }; result: MachineAdded };
  /** @experimental */
  'machines.list': { params: {}; result: MachineRow[] };
  /**
   * Grant (`agent: true`) or withdraw this host's ssh-agent for a machine of any kind (registered, inbound,
   * routed), by the key its name has in this host's membership log; `not-found` for an unknown name, `failed`
   * for a machine with no key there (or no log). `host_terminals` alike, for terminals in this host's instances
   * without a container: `denied` for any caller but this host's command line. At least one of the two.
   * @experimental
   */
  'machines.set': { params: { name: string; agent?: boolean; host_terminals?: boolean }; result: OkResult };
  /**
   * Drop this host's link to a registered machine (it stays a fleet member); `not-found` for an unknown name,
   * `denied` for an inbound one (its link is dialed from there).
   * @experimental
   */
  'machines.unlink': { params: { name: string }; result: OkResult };
  /**
   * End this host's link to a registered ssh machine and redial it at once (`machine upgrade`, after copying a new
   * binary there); `not-found` for no such ssh machine, `denied` for an inbound one (its link is dialed from there).
   * @experimental
   */
  'machines.cycle': { params: { name: string }; result: OkResult };
  /**
   * Take a machine out of the fleet. On the authority: its key revoked, pushed, then removed by the control plane. On
   * another member: proposed to the authority over any path, its direct link while up, else a route (`failed`
   * naming it when none reaches it). This host's own name leaves the fleet (its revoke proposed, best effort). `denied` for the
   * control plane, the authority, or the control plane leaving while it has machines; `not-found` for a name neither linked, in the
   * log, nor seen through the control plane.
   * @experimental
   */
  'machines.rm': { params: { name: string }; result: MachineRmResult };
  /**
   * On the control plane, from one of its machines: the removal of a member the control plane's log has revoked, or of the asking
   * member itself (leaving). Never from a local client.
   * @experimental
   */
  'fleet.rm': { params: { name: string }; result: FleetRemoved };
  /**
   * On the control plane, from one of its machines: where that member's `run --place` goes, among itself, the control plane and the control plane's
   * connected machines in `reachable`. Never from a local client.
   * @experimental
   */
  'fleet.place': { params: FleetPlaceParams; result: FleetPlaced };
  /**
   * From this host's control plane only, once this host's log revokes its key: clear `control_plane` and drop every registry entry
   * and the log; the links end once answered.
   * @experimental
   */
  'fleet.leave': { params: {}; result: OkResult };
  /** From this host's control plane only, once this host's log revokes `name`: drop its entry, or end its inbound link. @experimental */
  'fleet.forget': { params: { name: string }; result: OkResult };
  /**
   * On the fleet's authority, from a member of its log (never a capped one): queue a membership change for the
   * user's approval there (a desktop notification). `invalid` for one that doesn't apply to the log.
   * @experimental
   */
  'fleet.propose': { params: { op: FleetChange }; result: FleetQueued };
  /**
   * From a member or an introduced peer: take newer membership entries (self-verifying; `denied` for another
   * fleet's or a fork) and send them on to this host's other connected machines.
   * @experimental
   */
  'fleet.sync': { params: MembershipStored; result: FleetSynced };
  /**
   * On the control plane, from a member or an introduced peer: its own link report, taken into the control plane's graph (`invalid`
   * for one refused: older, forged, another member's); a change is pushed to the control plane's linked members.
   * @experimental
   */
  'fleet.report': { params: FleetReport; result: FleetReported };
  /**
   * From a member or an introduced peer: the reports it carries taken (each verifies itself; refusals are
   * logged), answered with every report this host holds. On the control plane a change is pushed on.
   * @experimental
   */
  'fleet.graph': { params: { reports?: FleetReport[] }; result: FleetGraph };
  /**
   * One registered machine, to build an ssh command to it; `not-found` for an unknown name. `agent`, the
   * caller's absolute `SSH_AUTH_SOCK`, becomes the agent this host serves the machine's `AGENT` streams with.
   * @experimental
   */
  'machines.get': { params: { name: string; agent?: string }; result: MachineInfo };
  /**
   * This host's capacity report now (the one its snapshots carry), built on demand: no
   * watched root needed. Placement asks each connected machine before placing a `run`.
   * @experimental
   */
  'capacity.get': { params: {}; result: Capacity };
  /**
   * From a link peer only: what this host has under the caller's fleet root here (the roots unpacked, the
   * tips of its cache of each of `repos`, at most 32 repo identities). `denied` from a local client.
   * @experimental
   */
  'code.haves': { params: { repos: string[] }; result: CodeHaves };
  /**
   * The folders of `sandbox` of a signed config's copy here (`root`, exactly `mesh/tree/<name>`; else
   * `denied`), each one's state: what the fleet's authority lands before it runs the copy. `not-found`
   * for an unknown sandbox, `failed` for a config that doesn't load.
   * @experimental
   */
  'mesh.folders': { params: { root: string; sandbox: string }; result: MeshFolders };
  /**
   * From a link peer only: one of this host's instances (under the peer's fleet root under `worker`
   * trust, any under `full`) snapshotted and bundled for the peer `--not` `haves` (commit ids, at most
   * 256). `not-found`, `failed` (a detached `HEAD`, git), `denied` from a local client.
   * @experimental
   */
  'instances.fetch': { params: { instance: string; haves?: string[] }; result: InstancesFetched };
  /**
   * Local only: fetch back an instance this host placed (`placements.json`) into the checkout it came
   * from, as hidden refs. `machine` optional when one placement has that instance name. `not-found`
   * (not placed from here, ambiguous), `failed` (the worker, the pull, the landing).
   * @experimental
   */
  'placements.fetch': { params: { machine?: string; instance: string }; result: PlacementsFetched };
  /** This host as a fleet member (`member.toml`). Local only: never over a fleet link. @experimental */
  'member.get': { params: {}; result: MemberInfo };
  /**
   * Change what's given: `name` (`''` clears it; a peer link this host dials says it from its next dial), `trust`,
   * `roots_add` / `roots_rm` (absolute paths) and `allow` (the worker policy's allowances). `invalid` for a bad name,
   * a relative root or bind, a bad env var name or an unknown `allow` key. `control_plane` isn't settable: it comes
   * from the membership log (`membership.adopt`). Local only, as `member.get`: no peer sets this host's allowances.
   * @experimental
   */
  'member.set': { params: { name?: string; trust?: MemberTrust; roots_add?: string[]; roots_rm?: string[]; allow?: MemberAllowPatch }; result: MemberInfo };
  /** This host's membership log and the introductions it holds. Local only: never over a fleet link. @experimental */
  'membership.get': { params: {}; result: MembershipInfo };
  /** The link reports this host holds (in memory: rebuilt from its peers after a restart). Local only. @experimental */
  'graph.get': { params: {}; result: FleetGraph };
  /**
   * Take a membership log: none here takes it, one behind takes its later entries, the same or ahead keeps
   * this host's; their introductions are held. `denied` for another fleet's log, a fork, or a log that lists
   * this host neither as a member nor introduced; `invalid` for one that doesn't verify. Writes `control_plane` from the
   * log (a change ends every link of this host, which redial). Local only.
   * @experimental
   */
  'membership.adopt': { params: MembershipStored; result: MembershipInfo };
  /**
   * Let `name` (`key`) into this host's fleet: the authority signs an `add`, another member an introduction;
   * stored, the whole answered. `denied` in no fleet's log or as a capped (introduced) member; `invalid` for a
   * name or key the fleet knows. Local only.
   * @experimental
   */
  'membership.sign': { params: { name: string; key: string }; result: MembershipStored };
  /**
   * Propose the introduction of `name` this host signed (`membership.sign`) to the fleet's authority as an `add`,
   * over any path (a pending one of the same change answers its id). `not-found` when this host holds no
   * introduction of `name` it signed, `invalid` on the authority or for a name in the log already, `failed`
   * in no fleet's log or with no path to the authority. Local only.
   * @experimental
   */
  'membership.propose': { params: { name: string }; result: FleetProposed };
  /** The membership changes proposed to this host (the fleet's authority), oldest first. Local only. @experimental */
  'membership.pending': { params: {}; result: FleetProposal[] };
  /**
   * Sign proposal `id` here, push it, and run a revoke's removal; dropped from the queue. `denied` off the
   * authority, `not-found` for no such proposal, `invalid` for one that no longer applies. Local only.
   * @experimental
   */
  'membership.approve': { params: { id: number }; result: MembershipApproved };
  /** Drop proposal `id`, signing nothing; `not-found` for no such proposal. Local only. @experimental */
  'membership.deny': { params: { id: number }; result: OkResult };
  /**
   * Rotate this host's member key: a next key (`member.key.next`, a pending one reused) countersigned by the key.
   * On the authority the `rotate` is signed, stored (the next key becomes the key) and pushed; elsewhere it's
   * proposed to the authority over any path, and the next key becomes the key when a log listing it is
   * taken. `denied` for a capped (introduced) member or one in no fleet's log, `failed` with no path to the
   * authority; `invalid` when the log refuses it. Local only.
   * @experimental
   */
  'membership.rotate': { params: {}; result: MembershipRotateResult };
  /**
   * Move the fleet's control-plane role to member `name`. On the authority the `control_plane` entry is signed, stored, pushed, and
   * only then followed here (every link ends and redials saying the new control plane); elsewhere it's proposed to the
   * authority over any path (a pending one of the same name answers its id). `invalid` for a name not in the
   * log (an introduced member can't be the control plane) or the control plane already; `denied` for a capped (introduced) member,
   * `failed` in no fleet's log or with no path to the authority. Local only.
   * @experimental
   */
  'membership.controlPlane': { params: { name: string }; result: MembershipControlPlaneResult };
  /** `not-found` for an unknown sandbox; one that doesn't merge answers why in `resolved`. */
  'sandboxes.get': { params: { root: string; name: string; machine?: string }; result: SandboxConfig };
  'services.get': { params: { root: string; name: string; machine?: string }; result: ServiceConfig };
  /** `not-found` for no config file or an unknown `sandbox`; with `sandbox`, only the findings applying to it. */
  'config.findings': { params: { root: string; sandbox?: string; machine?: string }; result: ConfigFindings };
  /**
   * Rewrite the config file: `ids` (absent: every finding with an edit), and "continue as is" for the
   * `root-user` findings in `keep`. `conflict` when the file's hash isn't `fileHash`; `unsupported` for YAML
   * (the message lists the edits).
   */
  'config.migrate': { params: { root: string; ids?: string[]; keep?: string[]; fileHash: string; machine?: string }; result: ConfigMigrated };
  /** Continue as is: ack `ids`, dropping acked ids no longer among the root's findings. */
  'config.ack': { params: { root: string; ids: string[]; machine?: string }; result: ConfigAcked };
  'forwards.list': { params: { dir?: string; machines?: boolean }; result: ForwardRow[] };
  'forwards.add': { params: ForwardAddParams; result: ForwardAdded };
  'forwards.rm': { params: { id: number }; result: ForwardRemoved };
  /** Local clients only. */
  'access.pending': { params: {}; result: AccessPending };
  /**
   * `not-found` for a request answered meanwhile or gone past its late window. `name`: the credential to
   * create, with `once` on a login request whose `login.new` is set only (else `invalid`). Local clients only.
   */
  'access.decide': { params: { request: string; answer: AccessAnswer; name?: string }; result: AccessDecided };
  /**
   * Approve or drop a pending claim version (`version`: the full hash). `not-found` for no such credential or
   * pending version (approved or dropped meanwhile); `conflict` dropping an approved one (the CLI's
   * `access revoke --version`). Local clients only.
   */
  'access.claimDecide': { params: { credential: string; version: string; answer: ClaimAnswer }; result: ClaimDecided };
  /** This host's credentials; `credential`: that one only (`not-found` when there is none). Local clients only. */
  'access.ls': { params: { credential?: string }; result: AccessListing };
  /**
   * Drop the rule or kept answer permission request `request` (`R-…`) left: its calls are asked again.
   * `invalid` for anything but a request id (revoking a credential, a secret or a claim version is
   * `devsandbox access revoke`'s); `not-found` when nothing of it is left. Local clients only.
   */
  'access.revoke': { params: { request: string }; result: AccessRevoked };
  /** Local clients only. */
  'web.status': { params: {}; result: WebStatus };
  /**
   * Run the web server, now and whenever the daemon starts (`[web] enabled = true` in
   * `daemon.config.toml`, with `port` when given and the reaches it uses: `reaches` (any combination,
   * duplicates and order ignored), else the saved ones, else the default: `tailscale` when this build has
   * the Tailscale sidecar and its node has logged in before, else `local`); restarted when its port or
   * reaches changed or it isn't running. With `tailscale` on, the server runs its own tailnet node, whose
   * state `web.status` then shows (a first start shows the URL to log it in). `invalid` for an unknown
   * reach, an empty `reaches` or port 0; `internal` when `tailscale` is on and this build has no
   * Tailscale sidecar (never a fallback to another reach). Local clients only.
   */
  'web.start': { params: { port?: number; reaches?: WebReach[] }; result: WebStatus };
  /** Stop the web server and keep it stopped (`[web] enabled = false`). Local clients only. */
  'web.stop': { params: {}; result: WebStatus };
  /**
   * Open a pairing request for a web device. `invalid` for a bad name; `busy` past a limit (5 open, 2 per
   * address, one per address every 10 s), the message saying when to retry. Local clients only.
   */
  'webPairing.open': { params: { name: string; address: string }; result: PairingOpened };
  /** Wait up to `timeoutMs` (default and cap 25 s) for the request's outcome; each outcome is answered once. Local clients only. */
  'webPairing.wait': { params: { id: string; secret: string; timeoutMs?: number }; result: PairingWaited };
  /** Local clients only. */
  'webPairing.pending': { params: {}; result: PairingPending };
  /**
   * Approve with the `code` the device shows (with `id`, or alone to find the request by it), or deny with
   * `deny: true` and `id` or `code`. `invalid` for a code that doesn't match (the request stays pending);
   * `not-found` for a request ended, expired or never opened. Local clients only.
   */
  'webPairing.decide': { params: { id?: string; code?: string; deny?: boolean }; result: PairingDecided };
  /** Local clients only. */
  'webDevices.list': { params: {}; result: WebDevicesList };
  /** `not-found` for an unknown device, `invalid` for a bad name. Local clients only. */
  'webDevices.rename': { params: { id: string; name: string }; result: WebDevice };
  /** `not-found` for an unknown device. Local clients only. */
  'webDevices.revoke': { params: { id: string }; result: OkResult };
  /**
   * Let a device open terminals in this host's instances without a container, or stop it, which hangs up what it
   * has open; `not-found` for an unknown device. This host's command line only, `denied` for any other caller.
   */
  'webDevices.set': { params: { id: string; host_terminals: boolean }; result: WebDevice };
  /** Local clients only. */
  'webDevices.verify': { params: { token: string }; result: WebDeviceVerified };
  /**
   * Local clients only. After the `ok` the connection is the endpoint socket's raw byte stream (its
   * first line `{"caller":"user"}`, written by devsandbox, unless the endpoint declares
   * `"caller": "none"`: then the client's bytes come first), or a command endpoint's stdin and stdout
   * (no caller line: the command has it in `DEVSANDBOX_CALLER`), so open it on a connection of its own.
   * `no-endpoint` lists the declared names. A stopped instance is started first (the request held, up to
   * the start plus 60 s for its helper) unless `start: false`; `not-running` without a live bridge then.
   * With `machine`, the member's instance over the fleet: the member writes the caller line and answers
   * with the same codes; a stopped instance on a machine is started there unless `start: false`; a member that
   * doesn't serve endpoints, or a link or daemon gone before answering, is `failed`.
   */
  'endpoint.open': { params: EndpointOpenParams; result: OkResult };
  /** Verbs hold the connection until they exit (or a `detach` answer); hanging up cancels. */
  run: { params: RunParams; result: VerbResult | VerbDetached };
  rebuild: { params: RebuildParams; result: VerbResult | VerbDetached };
  start: { params: StartParams; result: VerbResult | VerbDetached };
  stop: { params: StopParams; result: VerbResult };
  rm: { params: RmParams; result: VerbResult };
  /** No instance verb: `instance` is always `null`; `detach` only keeps it running past a hang-up, the answer comes at its exit. */
  'services.rebuild': { params: ServicesRebuildParams; result: VerbResult };
  /** Host maintenance, no instance verb: `instance` is always `null`. A remote caller needs the member's `full` trust. */
  gc: { params: GcParams; result: VerbResult };
  subscribe: { params: { topics: ApiTopic[] }; result: OkResult };
  unsubscribe: { params: { topics: ApiTopic[] }; result: OkResult };
  /** Stop the daemon (it drains, then exits); `devsandbox serve install` sends it. */
  shutdown: { params: {}; result: OkResult };
}

/** `inbox.*` methods; mutations resolve once the store is written. */
export interface ApiInbox {
  /** Threads in `view` (default `all`), last change first. */
  list: (view?: InboxView) => Promise<ThreadSummary[]>;
  get: (thread: ThreadAddress) => Promise<ThreadDetail>;
  markRead: (thread: ThreadAddress) => Promise<void>;
  /** Press an owner's action (its event; host-only actions are refused). */
  act: (thread: ThreadAddress, action: string) => Promise<void>;
  /** Send a reply; trimmed, cut at 2000 chars. */
  reply: (thread: ThreadAddress, text: string) => Promise<void>;
  done: (thread: ThreadAddress) => Promise<void>;
  reopen: (thread: ThreadAddress) => Promise<void>;
  /** Remove one notification thread, or every one. */
  dismiss: (target: NotifyTarget) => Promise<void>;
  /** Mark one notification thread read, or every one. */
  markNotifyRead: (target: NotifyTarget) => Promise<void>;
}

export interface ApiInstances {
  /** The {@link status} snapshot of config root `dir` (resolved against `process.cwd()`), full depth. */
  list: (dir: string) => Promise<InstancesList>;
}

/** `forwards.*` methods. Ad-hoc forwards outlive the connection until `rm`. */
export interface ApiForwards {
  /** Forwards of config root `dir`, or of every root. */
  list: (dir?: string) => Promise<ForwardRow[]>;
  /** Start an ad-hoc forward; resolves once its listener is bound. */
  add: (params: ForwardAddParams) => Promise<ForwardAdded>;
  rm: (id: number) => Promise<ForwardRemoved>;
}

/** A connection to the daemon (`connect()`), an EventEmitter of {@link ApiEvents}. */
export interface Api {
  /** The daemon's `hello` answer. */
  readonly daemon: HelloResult;
  /** The relay has exited; calls reject with code `closed`. */
  readonly closed: boolean;
  /** Any method; typed for {@link ApiMethods}, `unknown` for the rest. */
  call: <M extends string>(
    method: M,
    params?: M extends keyof ApiMethods ? ApiMethods[M]['params'] : unknown,
  ) => Promise<M extends keyof ApiMethods ? ApiMethods[M]['result'] : unknown>;
  /** Start notifications for `topics`; subscribe first, then fetch. */
  subscribe: (topics: readonly ApiTopic[]) => Promise<void>;
  unsubscribe: (topics: readonly ApiTopic[]) => Promise<void>;
  on: <E extends keyof ApiEvents>(event: E, listener: (params: ApiEvents[E]) => void) => Api;
  once: <E extends keyof ApiEvents>(event: E, listener: (params: ApiEvents[E]) => void) => Api;
  off: <E extends keyof ApiEvents>(event: E, listener: (params: ApiEvents[E]) => void) => Api;
  /** Hang up: closes the relay's stdin, resolves once it exited. */
  close: () => Promise<void>;
  inbox: ApiInbox;
  instances: ApiInstances;
  forwards: ApiForwards;
}

export interface ConnectOptions {
  /** Sent as `npm:<name>` in the hello and passed to the relay, for `serve.log`. Default `node`. */
  name?: string;
  env?: NodeJS.ProcessEnv;
  /** `inherit` passes the relay's diagnostics to this process's stderr. Default `pipe` (kept for error messages). */
  stderr?: 'pipe' | 'inherit';
}

/**
 * Connect to the host daemon through `devsandbox api --stdio`, starting the
 * daemon if needed, and say hello. Rejects with {@link DevsandboxApiError}:
 * `unsupported` on Windows (the daemon is unix only), `protocol` when the
 * daemon speaks another protocol, `closed` when the relay exits first.
 */
export declare function connect(opts?: ConnectOptions): Promise<Api>;

/**
 * Rejection of an API call. `code` is the daemon's (`not-found`, `invalid`,
 * `denied`, `closed-form`, `conflict`, `unsupported`, `bind-failed`, `failed`, `missing-deps`, `unknown-method`, `internal`, …) or the client's
 * own: `closed` (the connection ended), `protocol`, `unsupported`.
 */
export declare class DevsandboxApiError extends Error {
  readonly name: 'DevsandboxApiError';
  readonly code: string;
  /** The method called; `hello` for a failed connect. */
  readonly method: string;
  /** The error body's `data`, when its code carries some ({@link VerbFailedData} for `failed`, {@link VerbMissingDepsData} for `missing-deps`). */
  readonly data?: unknown;
}
