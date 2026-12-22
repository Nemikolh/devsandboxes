# Dashboard overview

The TUI dashboard (`devsandbox` with no subcommand on a TTY) is a client
of `devsandbox serve`: it renders the daemon's snapshot pushes and sends
its actions as API requests. Read this first for anything under
`src/tui/`; the sibling docs go deeper.

Code: `src/main.rs` (no-subcommand branch), `src/tui/mod.rs` (`dashboard`,
`setup`, `enter`, `restore`, `install_panic_hook`, `run`, `spawn_verb`,
`spawn_code`, `run_suspended`, `open_link`), `src/tui/daemon.rs`
(`DaemonWorker`, `Cmd`, `DaemonUpdate`, `Backoff`, `open`, `connect`,
`watch_call`, `op_call`), `src/tui/poll.rs` (`PollWorker`, `PollUpdate`),
`src/tui/app/mod.rs` (`App`, `Tab`, `Focus`, `on_key`, `on_mouse`),
`src/tui/ui.rs` (`draw`), `src/tui/data.rs`, `src/tui/remote.rs`,
`src/tui/settings.rs` (`Settings`, `SETTINGS`, `load`, `save`).

## Entry

`main` opens the dashboard when there is no subcommand and both stdin and
stdout are TTYs; otherwise it prints help and exits 2. `--machine` is
refused. `mod tui` is unix-only: off unix the no-subcommand TTY case says
the dashboard needs `devsandbox serve`
([../daemon/platform-support.md](../daemon/platform-support.md)).
`dashboard` installs a panic hook that restores the terminal, enables raw
mode, probes the kitty keyboard protocol, enters the alternate screen with
mouse capture, runs the loop, and restores on every exit path.

## A client of the daemon

The dashboard reads no config and runs no runtime command for its views:
the tree is the daemon's `instances.snapshot` push for this config root,
processes come from `instances.procs`, modal contents from one-shot reads,
the Ports tab from `forwards.*`, the Web UI tab from `webDevices.*` and
`webPairing.pending`, the Credentials tab from `access.ls`, verbs are verb requests
([tabs-and-actions.md](tabs-and-actions.md)). It runs no autostart pass
either; the daemon does.

Still local:

- the Inbox store (`inbox.json`): loaded at start, reloaded when its
  mtime/size stamp moves or on `inbox.changed`; written locally only when
  no daemon is connected ([inbox-tab.md](inbox-tab.md));
- `dashboard.toml` (settings) and `prompt_history`, next to `state.toml`;
- `state.toml`, read by the VS Code launch (`spawn_code` →
  `commands::vscode::launch`);
- child processes it starts itself: terminal tabs (`devsandbox exec`, or
  `<runtime> exec` for a service, [terminal.md](terminal.md)), `:exec`
  suspended in the foreground, the desktop opener for Inbox links.

Without a daemon the tree says why (or keeps the last snapshot, marked
stale), verbs fail with "needs devsandbox serve", and the Inbox
works on the store alone. A snapshot older than `tui::data::STALE_AFTER_SECS`
(10 s) is marked stale too: the daemon pushes every collection every 2 s,
changed or not, so that age means collection is slow or failing.

## Threads

- **Main thread**: the event loop in `tui::run`. Each pass: resize PTYs,
  `ui::draw`, write pending clipboard output, poll one crossterm event
  (`tui::POLL_INTERVAL`, 250 ms; `tui::TERM_POLL_INTERVAL`, 30 ms, while a terminal
  is open or a build log is followed, since child output only shows on a
  draw) into `App::on_key` / `App::on_mouse`, then drain `App`'s pending
  requests to the workers and the workers' answers back into `App`.
- **Daemon worker** (`DaemonWorker`): owns the long-lived connection
  (client `tui`), so the dashboard is a holder. Connects lazily (starting
  a daemon if none answers; after a version handoff it waits for the
  successor first), subscribes to `inbox`, `instances`, `forwards`,
  `opens`, `access`, `web`, and watches this root (`instances.watch` with `machines: true`) on every
  (re)connect, since a watch doesn't survive the connection; a refused
  subscribe or watch fails the connect. Each (re)connect also refetches
  the forwards, web devices, pairing requests and credentials
  (`access.ls`; a new daemon may hold others) and has the loop reload the
  Inbox (changes meanwhile only reached it by the store's stamp). The
  credentials are refetched on `access.changed` too, and on the App's ask
  (`Cmd::Credentials`: the Credentials tab shown, then every 5 s while it
  is, [tabs-and-actions.md](tabs-and-actions.md#tabs)).
  Reconnects after a `closing`, an EOF or an error on the `Backoff`
  schedule (at once, then 1 s doubling to 30 s). A lost connection, or
  one that can't be made, is a `DaemonUpdate::Down`: the tree keeps its
  last snapshot, marked stale with why, until the next push, and the
  Ports, device and credential rows empty (the Credentials tab saying
  why); the pairing requests are left
  to the `Down` (`App::pairings_lost`), so the dashboard can tell a lost
  connection from requests that ended. Relays pushes as `DaemonUpdate`s
  (`Snapshot`, `Down`, `InboxChanged`, `InstancesChanged`, `Shown`,
  `Ports`, `AccessDecided`, `ClaimDecided`, `Credentials`, `WebDevices`, `Pairings`, `PairingDecided`, …; `forwards.status` and `opens.done` lines are `Status`,
  `line_update`) and carries the one-shot `Cmd`s: `Fetch` (logs, config,
  inspect), `BuildLog`, `Signal`, `Rename`, `Done`, `Cancel`, `Inbox`
  ops, `ForwardAdd`/`ForwardRm`, `AccessDecide`, `ClaimDecide`,
  `Credentials`, `AccessRevoke`, `DeviceRevoke`/`DeviceRename`, `PairingDecide`. Disconnected, each answers with a
  "needs devsandbox serve" line. Its `Drop` closes the command channel,
  which ends the worker within `tui::daemon::POLL` (the latency of a
  queued write), and waits at most `tui::daemon::JOIN_TIMEOUT` before detaching one mid-connect, so
  the terminal restore never hangs on the daemon.
- **Poll worker** (`PollWorker`): `instances.procs` on a connection of its
  own, so a slow `docker exec` never delays notifications; at most one
  request outstanding; never starts a daemon.
- **One thread per verb request** (`spawn_verb`, own connection) and per
  VS Code launch (`spawn_code`).
- **One reader thread per terminal tab** (`term::spawn_reader`).

Nothing is written to stderr while the dashboard runs; failures become
status lines.

## `App`: the state machine

`App` holds all view state (tab, selections, snapshot, modal, prompt,
terminal tabs, Inbox view, settings) and turns key and mouse events into
state changes plus pending requests (`pending_action`, `pending_fetch`,
`pending_inbox`, …) that the event loop takes with `take_*`. It does no
socket or runtime I/O, so key handling is unit-tested without a terminal
or daemon (`app/test_support.rs`). Accepted exceptions: spawning a
terminal tab's PTY and reading/appending prompt history happen inline.
`ui::draw` renders from `&App` and registers selection regions through
`RefCell`s; layout helpers (`terminal_panel_rect`, `tab_hit`, …) are
shared with `App`'s mouse hit-tests so drawing and hit-testing can't
drift.

## Machines

With machines registered the snapshot is federated: remote rows carry
`machine`, and the snapshot's `machines` give each link's state
([../daemon/machines.md](../daemon/machines.md)). Everything the
dashboard keys by name (tree groups, process cache, in-flight sets,
pending actions, terminal tabs) uses `remote::qualify`: the bare name
locally, `box/web-2` on machine `box` (names can't hold `/`). `App` queues
keys; the I/O edges split them back (`remote::split`) into the request's
`machine` param and, from the row, its remote config `root`
(`remote::Route`, `instance_route`/`sandbox_route`/`service_route`).

- Rows of a machine whose link isn't `connected` show `unreachable`
  (`remote::unreachable`).
- The header notes machines with no rows yet: `box: connecting` /
  `box: unreachable: <why>`; a connected machine behind the fleet's
  pinned build, rows or not: `box: behind: <why>`; and this host behind,
  as a connected link decided: `this host: behind: <why>`
  (`machines_note`).
- Typed names resolve against the snapshot: bare when unique across
  machines, else `box/web` or `@/web` for this host (`remote::resolve`).
- Remote terminals and `:exec` run this host's `devsandbox exec` on the
  qualified name, which reaches the machine over its link's `PTY` streams
  (`remote::exec_argv`, `service_argv`). Port forwards to a machine's rows bind here
  (`forwards.add` with `machine`); VS Code is refused for them.

## Settings

`Settings` persists per-user toggles in
`<data dir>/devsandbox/dashboard.toml`; every field defaults on its own,
unknown keys are ignored. The `?` modal's rows, toggling and hit-testing
derive from `SETTINGS`, so a new setting is a field plus one table entry.
The event loop loads at start, before the Inbox so an Inbox error can't
hide theirs (an invalid file runs on defaults, with a status line), and
saves after a toggle. The two toggles are described in
[selection.md](selection.md#settings).

Further reading: [tabs-and-actions.md](tabs-and-actions.md),
[command-line.md](command-line.md), [terminal.md](terminal.md),
[selection.md](selection.md), [inbox-tab.md](inbox-tab.md),
[snapshot-and-json.md](snapshot-and-json.md),
[../daemon/client-server.md](../daemon/client-server.md),
[../../reference/api.md](../../reference/api.md).

Limitations: [status.md](../../status.md#dashboard)
