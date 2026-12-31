# Snapshot and JSON output

The `Snapshot` is the one model of sandboxes, instances and services that
the dashboard renders and that `ps --json` prints; the other `--json`
verbs share its row types and envelope. Read this before adding a field
to a row or a `--json` flag.

Code: `src/snapshot.rs` (`Snapshot`, `InstanceRow`, `SandboxRow`,
`ServiceRow`, `ContainerStatus`, `PhaseRow`, `Depth`, `RuntimeView`,
`collect_with`, `collect_from`, `sandbox_rows`, `service_rows`),
`src/commands/mod.rs` (`Envelope`, `SCHEMA`),
`src/commands/{ls,ps,inspect,services,inbox,machine}.rs`,
`src/commands/run/mod.rs` (`RunRecord`, `run_record_json`),
`src/json_stdout.rs` (`JsonStdout`), `src/serve/api.rs`
(`InstancesList`), `src/tui/data.rs`.

## The snapshot

State is the truth for which rows exist; config and the runtime enrich
them. When the runtime or config is unavailable the rows still come from
state and `Snapshot.error` says why.

- `InstanceRow`: name, sandbox, container, `status`
  (`ContainerStatus`: `running`/`exited` with the runtime's text,
  `missing`, `host` for an instance
  [without a container](../instances/lifecycle.md#on-the-host), whose row
  has `container` and `runtime` `null`, and `activity` with how many
  sessions and runs there are and `ports` with those it was given, each
  absent when none, `unknown` while its runtime wasn't asked or has never
  answered), `runtime` (the one its container is on), uptime, cpu/mem as
  the runtime's preformatted strings, folders, services, `drift`
  (`Drift`: `kind` `config`/`build`/`both` and the build `parts` that
  moved, `null` when none; [drift](../instances/rebuild-and-drift.md)),
  `instance_id`, `dispatcher`, `done`, `profile` (absent when none),
  `profile_disallowed`, `browser_sandbox` (`tool_env::label` of the
  recorded check, `null` when unknown), `github_repos`, `build_notes`
  (`Instance::build_notes`), `endpoints` (the names of
  `Instance::endpoints`, sorted, absent when none), `phase` (`PhaseRow`,
  absent once ready),
  `root`, `machine`.
- `SandboxRow`: every configured sandbox, resolved or not (source `?`):
  source, folder, services, `extends`, config/build hashes, `issues`,
  `identity`, `dispatcher`, `worktree_branch`, `profiles`, `root`,
  `machine`. `profiles` is the sandbox's allowed set
  (`Config::allowed_profiles`, absent when empty: no profiles declared, or
  the sandbox doesn't resolve); the instance join flags
  `profile_disallowed` against it (`SandboxFacts`), so nothing is
  resolved twice, and the dashboard's `P` offers it. `identity` is the `IdentityNote`s (`id`, `text`, `acked`) of the
  identity findings reaching the sandbox (`identity_notes` over
  `config_identity::identity_findings`); `sandbox_rows` takes the root's
  acked ids (`State::identity_acks` under its project id) from its
  caller: the join's loaded state, `ls --json`'s own `State::load`.
- `ServiceRow`: scope, source, ports, backing `containers` (name, status,
  runtime: an isolated one per instance, on its runtime; a global one per
  runtime its users are on, the default first, or the default's unused),
  `used_by`, `drift` (its containers' `Drift`s merged), `root`,
  `machine`.
- Header data: `sandbox_count`, and `runtimes`, a `RuntimeRow` (`name`,
  `installed`, `version`, `error`) per runtime in use, the default first.
  Their errors are in `Snapshot.error` too. None installed: nothing was
  asked, and no error says so (`Snapshot::no_runtime`).
  `collected_at` is `#[serde(skip)]`.
- `depth`: how far the runtimes were asked (`disk`, `listing`, `full`).
  The daemon's poll says `full` for a listing pass on a root that has had
  stats (`serve::snapshots::Snapshots::collect`: its cpu/mem are carried
  over), so `full` means the cpu/mem are in.

`root` is the config root a row came from; `machine` is set only on a
federated snapshot's remote rows.

## Collection

`collect_with(dir, depth)` = `RuntimeView::gather(depth, state)` + a join of
state and config for `dir`. The view holds an `EngineView` per runtime in
use (`runtimes_in_use`), several asked in parallel; one that doesn't answer
within `OTHERS_GRACE` (5 s) of the first is left out, with an error naming
it. `Depth` is how much of each runtime is asked:
`Disk` (nothing: statuses `unknown`), `Listing` (`ps` + version: statuses
and drift), `Full` (plus `stats`, which dominates collection time).
`collect_from(dir, view)` joins against a `RuntimeView` already gathered,
which is how the daemon's one poll serves every watched root
([../daemon/host-poll.md](../daemon/host-poll.md)).

Callers: `ps`'s local fallback (`collect_with(Full)`; it warns on the
runtimes' own errors only), the daemon's poll
(`collect_from`, pushed as `instances.snapshot`), `instances.list`
(`collect_with` at the requested `depth`). The dashboard collects nothing
itself.

## The dashboard's copy

`instances.snapshot` and `instances.list` carry `InstancesList`: the
`Snapshot` flattened, plus `thread_children` (dispatcher children by
owner and key, for the Inbox thread pane). The row types derive
`Deserialize`, so the dashboard reads the same structs back
(`tui::daemon::snapshot_update`); the remote machines' link states ride
alongside. `src/tui/data.rs` re-exports the types and holds the
render-side helpers (`Node`, `visible_nodes`, header totals). Parity with
`ps --json` holds by construction: one struct, one serde shape.

## `ps`

`ps` (`commands::ps`) is the Instances tree as a table. `rows` keeps the
running instances and those a `run`/`rebuild` is materializing (every
one with `-a`), this host's first, then by machine, each by name.
`table_of` prints `NAME SANDBOX STATUS UPTIME CPU MEM`: STATUS is
`InstanceRow::status_label` (` (done)` added for a done instance),
UPTIME `render::humanize_secs` for a running one; then PROFILE when some
row has a profile (`<p> (not allowed)` when flagged), RUNTIME when the
rows are on more than one runtime, and MACHINE when
the snapshot has `machines` entries (`LOCAL_MACHINE`, `@`, for this
host's rows). Services are `service ls`'s.

The rows are what the dashboard's tree reads: `ps` connects to the daemon
(`serve::client::connect`, started on demand), `subscribe`s to
`instances`, sends `instances.watch {dir, machines: true}` and reads the
`instances.snapshot` pushes (`ps::watch_once`, over the `ps::Watcher`
trait) until one is `ps::complete` or `ps::WAIT` (5 s, connecting
included) passes, then `instances.unwatch`es and prints the last one.
Complete: this host's `depth` is `full` (or nothing more comes: no
runtime, or a listing every installed runtime failed), and every
`machines` entry is settled (`ps::settled`: it has an `error`, or it's
`connected` with its `depth` at least `listing`). Each machine with an
`error` or not settled is one `warning: machine `<name>`: …` line on
stderr (`ps::machine_warnings`); its rows show as the merge left them
(last known). A push still at `disk` warns that statuses are unknown.

Under `--in-process` (`serve::client::in_process`), off unix, or when
the daemon can't be reached or no push came, `ps` collects this host
itself (no machines), after one `warning:` naming why (none for
`--in-process` or off unix). `--machine m ps` is one `instances.list` on
`m` rendered by the same `ps::render`.

## JSON output

`Envelope { schema, data }`, `SCHEMA = 1`; additive fields keep the
number, a breaking change bumps it. Pretty-printed to stdout.

| verb | `data` |
|---|---|
| `ps --json` | `Snapshot`, `instances` cut as the table's (`-a`: all), machines' rows merged, plus the push's `machines` when there are any |
| `ls --json` | `SandboxRow`s (`sandbox_rows`, no runtime call) |
| `service ls --json` | `ServiceRow`s (`service_rows`) |
| `run --json` | `RunRecord` |
| `inbox ls --json` / `inbox show --json` | `ThreadSummary`s / `ThreadDetail` |

Not enveloped: `inspect --json` prints the runtime's own inspect document;
`machine ls --json` prints the daemon's `machines.list` answer as is.
(`inbox submit --json` is input, not output.)

`ps --json` never fails on the runtime: its being down is data
(`Snapshot.error`), exit 0. An empty config gives `data: []` for `ls`/`service ls`.

## `run --json` and clean stdout

`run` spawns children that write to stdout (image builds, `docker run -d`,
git, lifecycle hooks, the autostart pass after it). `JsonStdout::capture`
runs before any work: it saves the real stdout and points fd 1 (or
`STD_OUTPUT_HANDLE`) at stderr, so every inherited child stream and stray
`println!` lands on stderr, and `emit` writes the one document to the
saved handle. `run_record_json` reads the record back from state. A
failure prints nothing on stdout and exits non-zero.

Limitations: [status.md](../../status.md#dashboard)
