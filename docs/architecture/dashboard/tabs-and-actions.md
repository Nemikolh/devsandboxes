# Tabs, modals and actions

What the dashboard shows on each tab and how a key becomes a request to
the daemon. Not a keymap (the `?` modal and the help bar are that). Read
this before adding a tab, a modal, or a one-key action.

Code: `src/tui/app/mod.rs` (`Tab`, `App`, `dispatch_key`, `PortRow`,
`PortRequest`), `src/tui/data.rs` (`Node`, `visible_nodes`, `group_of`,
`ORPHANS_NAME`, `totals_line`, `STALE_AFTER_SECS`, `identity_line`), `src/tui/app/tree.rs`,
`src/tui/procs.rs` (`ProcState`, `ProcRow`, `build_forest`, `run_rows`,
`proc_state`, `is_agent`, `AGENT_NAMES`), `src/tui/app/procs.rs`
(`Signal`, `PendingSignal`, `proc_fetch_targets`, `agent_count`),
`src/tui/app/actions.rs` (`busy`, `stop_or_start_instance`,
`remove_instance`, `attach_code`, `verb_answered`, `VerbEnd`,
`PendingDone`), `src/tui/app/view.rs` (`Modal`, `Fetch`, `ConfigView`,
`BuildLogModal`, `ConfirmModal`, `open_config`, `open_build_log`,
`refresh_build_log`), `src/tui/app/identity.rs` (`identity_gate`,
`IdentityReq`, `IdentityOn`, `offer_routes`, `App::identity_offer`,
`App::identity_answered`), `src/tui/app/web_ui.rs` (`DeviceRow`,
`App::device_rows`, `App::attention_note`, `App::pairing_note`, `PairingModal`,
`PairingAnswer`, `PairingOutcome`, `App::pairing_answered`,
`App::answer_pairing_ask`, `App::open_oldest_pairing`,
`App::set_web_server`, `App::web_server_lines`, `App::web_login_url`, `WebPower`),
`src/tui/app/credentials.rs` (`credential_nodes`, `CredNode`, `CredRow`,
`DetailLine`, `App::set_credentials`, `App::tick_credentials`,
`App::revoke_selected_access`, `CREDENTIALS_REFRESH`),
`src/tui/qr.rs` (`cells`, `lines`), `src/tui/ansi.rs`, `src/tui/mod.rs` (`run`,
`spawn_verb`, `verb_call`, `verb_status`), `src/tui/daemon.rs` (`Cmd`,
`DaemonUpdate`), `src/tui/ui.rs`.

## Tabs

`Tab::ALL`: Instances, Services, Ports, Inbox, Machines, Web UI,
Credentials (`1`-`7`, `tab`/`shift-tab`, or a click on the title). Each
number is its tab's place in `Tab::ALL`, listed or not. Machines is listed
only while a machine is registered: `App::tabs` is what the bar (`ui.rs`
`tab_spans`, `tab_hit`), cycling and `5` follow, and `App::set_machines`
leaves the tab for Instances when the last machine goes; Web UI and
Credentials are always listed. Each keeps its own selected row.

- **Instances**: a tree. `visible_nodes` flattens sandboxes (config
  order) → instances → processes into `Node`s: `Sandbox`, `Instance`,
  `Empty` (a sandbox with no instances), `Orphans` (the `(not in config)`
  group for instances whose sandbox is gone) and `Proc`. A group is one
  config root's sandbox (`GroupKey`, `group_key`): a signed root's
  (`mesh_root`) rows merge across machines, an unsigned root's stay its
  host's (machine, root path), so two roots defining one name are two
  groups. `sandbox_order` yields each group's representative row (its
  first in tree order: this host's in config order, then machines by
  machine and name), which the `Sandbox` node indexes and header actions
  route by; `group_of` puts an instance in its `mesh_root`'s group, else
  its root's on its machine, else (no recorded root) the first mesh group
  defining its sandbox, else its machine's first row of that name. A
  mesh group with rows from several hosts leaves the MACHINE cell blank
  (`ui.rs` `node_machine`). Collapse state (by `GroupKey::collapse_key`) and
  expanded process layers survive snapshot refreshes. The Detail pane
  shows the selected row. An instance's (`ui.rs` `instance_detail`, laid
  out for the panel's inner width): a red `failed at <step>: <error>` line
  first; then its `key: value` pairs (container, workspace, remoteUser,
  remoteEnv, agents, sessions, profile, base folder or base and worktree,
  `browser sandbox`, `github fence`; `-` when unknown or empty), in two
  columns when both fit at their widest pair with a 3-space gap
  (`detail_columns`), else one per line; then the yellow drift line
  (`drift: <reason> since the container was created`, the `Drift`'s
  `Display`) and
  its build notes (`InstanceRow.build_notes`,
  [lifecycle](../instances/lifecycle.md#build-notes); `build_note_lines`):
  warnings yellow, the rest dim, each wrapped at spaces to at most three
  rows, the browser sandbox line left to its pair. The full-width panel
  grows to the line count (`fit_detail`). Done instances render dimmed. An instance's
  profile follows its name as `[<p>]` and gets a `profile:` Detail line,
  yellow with `(not allowed by the config any more)` when
  `InstanceRow.profile_disallowed` (`ui.rs` `instance_tree_row`,
  `profile_detail_line`; [profiles](../instances/profiles.md#shown)). A sandbox's
  Detail (`ui.rs` `sandbox_detail`) lists its validation `issues` in red,
  then its identity notes (`SandboxRow.identity`: what uses `/root` and
  breaks under `identity = "host"`) in yellow, dimmed once acked.
- **Services**: one row per `ServiceRow` with its backing containers.
- **Ports**: the daemon's forwards for this config root plus every
  forward into a machine (`PortRow`, `configured` for a sandbox's
  `forwardPorts`, `machine` for a remote one, shown in a MACHINE column
  like the Instances tab's). The worker fetches `forwards.list {machines:
  true}` on connect and on `forwards.changed`. `p` on an
  instance or service (a prefilled `port` prompt) adds through
  `forwards.add` and switches here; `d` stops through `forwards.rm`.
  Disconnected, the tab is empty
  ([../daemon/forwards.md](../daemon/forwards.md)).
- **Inbox**: threads from the shared Inbox store
  ([inbox-tab.md](inbox-tab.md)).
- **Machines**: one row per machine, in the snapshot's `machines` order
  (`SnapshotMachine`, `ui.rs` `draw_machines`; on a fleet member those
  seen through the control plane last): NAME (then `exposed via <dialer>` in
  yellow while it's `worker` and exposed through another machine,
  `ui.rs` `machine_name_text`;
  [../daemon/fleet.md](../daemon/fleet.md#exposure)), TARGET (dimmed `inbound` for an
  inbound one, `via <control-plane>` for a routed one, seen through the control plane), STATE
  (`LinkState::as_str`, with `: <error>` when set), AGENT
  (`on`/`off`, `-` for an inbound one or one via the control plane), VERSION (`-` before a link) and
  CAPACITY (`ui.rs` `capacity_text`: `capacity::summary`, e.g. `8 cpu ·
  12/32G · 120G free · 3 run`, then `over cap: mem 18G/16G` in yellow
  when `capacity::over_caps` finds a soft cap exceeded), from the
  machine's last snapshot's capacity report
  ([../daemon/fleet.md](../daemon/fleet.md#capacity)). `a` flips the selected
  machine's agent grant (any kind: registered, inbound or routed): `App::toggle_selected_agent` queues it
  (`take_pending_machine_set`), the event loop hands it to the daemon
  worker (`Cmd::MachineSet`, `machines.set {name, agent}`), and the
  answer is a status line; the row isn't touched, it shows the new value
  with the next snapshot push
  ([../daemon/machines.md](../daemon/machines.md) *Dashboard*). A
  routed machine's actions and tabs work as on any machine's rows.
- **Web UI**: the web dashboard's server, then the browsers paired with
  it ([../web/devices.md](../web/devices.md)), modelled on Ports; the tab
  title carries their count (`App::tab_title`). The worker
  fetches `webDevices.list` and `webPairing.pending` on connect and on
  `webDevices.changed` / `webPairing.changed` (topic `web`);
  `DaemonUpdate::WebDevices` and `Pairings` reach `App::set_web_devices`
  and `App::set_pairings`, a lost connection empties both. `device_rows`
  lists the open pairing requests first (yellow `asking to pair`, their
  address, when they opened), then the devices (name, id, paired, last
  seen, as `inbox::clock::short_age` ages). On a device, `d` asks `Revoke
  <name>?` (`Confirmed::DeviceRevoke`) and a yes queues
  `pending_device_revoke`, sent as `webDevices.revoke`
  (`Cmd::DeviceRevoke`); `r` prefills `device-rename <id> `
  ([command-line.md](command-line.md)), sent as `webDevices.rename`. Both
  answer with a status line worded as `devsandbox web revoke|rename`'s.
  On a request, `enter` opens its pairing modal and `d` denies it
  ([Pairing requests](#pairing-requests)). While any request's Inbox
  thread is pending, the tab bar's right side counts them, after the
  permission requests: `N device(s) asking to pair (Inbox)`
  (`App::pairing_note`, `App::attention_note`).

  Above the list, a "Web dashboard" panel shows the web server the
  daemon runs ([../web/server.md](../web/server.md)). The worker fetches
  `web.status` on connect and takes `web.changed`'s status as is
  (`DaemonUpdate::WebServer`, `App::set_web_server`); a lost daemon
  removes the panel (`App::web_server_lost`). Its lines are
  `App::web_server_lines`: off, `s starts the web dashboard on <address>
  (<this machine only | plain HTTP on your network | HTTPS on your
  tailnet>)` (the address of
  the `choices` entry of `reaches`, the set a start would use, when it
  is one reach; `no address now` when it has none; several, listed in
  its place) and the last run's error; on, `running`,
  `starting…` or `restarting (<n>), <error>`, `S stops it`, then a line
  per `choices` entry that is on, in their order: its address and reach
  (`this machine`, `your network, plain HTTP` or `tailscale`);
  `network` without an address says `NO_LAN`; `tailscale` without one
  says its node's state (`App::web_login_url`): `<url>  log in to add
  this machine's dashboard node to your tailnet` (`LOG_IN_NOTE`) while
  it needs a login, the URL a link as the addresses are, `connecting to
  the tailnet` dimmed, HTTPS certificates off in yellow, else
  `NODE_PENDING`;
  running with an error (why the run before this one ended) `last error: <error>` in yellow under the
  addresses (`LAST_ERROR`, the CLI's `web status` wording), and, when there is no unit file where `devsandbox serve
  install` writes it (`serve::install::unit_installed`, checked by the
  worker with each status; an OS without a service manager counts as
  installed), that the web dashboard lives as long as the daemon and
  `devsandbox serve install` keeps it after a reboot. While on, each
  address is underlined and a click opens it in the browser, or copies
  it where there is no desktop to open it on
  ([selection.md](selection.md#routing)); the off line's address is no
  link. The panel is selectable (`RegionId::WebServer`). On, with a tailnet
  or network address (`App::web_qr_url`: the tailnet one while
  `tailscale` is on and its node ready, else the network one while
  `network` is on and has one, as `GET /api/address` prefers), the panel says
  `c shows the QR code`, and `c` opens `Modal::Qr`: that address drawn
  as a QR code (`qr::cells`, low error correction, each cell a 2×2 grid
  of sub-pixels drawn with the quadrant glyphs (`qr::glyph`), indexed
  black 0 on white 15, a 2-module border) centered with the address
  under it, a link as in the panel. Each module is `sub_cols` by `sub_rows` sub-pixels
  (`qr::Scale`, 1 to 6 by 1 to 4): `qr::scale` picks, among the sizes
  that fit the screen, the smallest drawing whose module is within a
  tenth of square for the cell aspect the event loop reads from the
  terminal's pixel size at startup and on resize
  (`App::set_cell_aspect`), else the closest to square, the smallest on a
  tie; with no pixel size reported it draws 2×1 (`Scale::HALF_BLOCK`).
  Sub-pixels past an odd-sized drawing's last column or row are the
  terminal's background (`Color::Reset`), keeping the border even.
  `enlarge the terminal for the QR code` shows when no size fits; esc,
  `q`, enter or `c` close
  it, and it follows the address, closing when the server stops or the
  daemon is lost (`App::show_web_qr`); on without such an address, `c`
  says `no network address: no QR code`, with `(last error: <error>)`
  when there is one. `s` while off, and `e` on or off,
  open the reach picker (`App::pick_web_reach`, `Confirmed::WebReach`),
  toggles in the Inbox forms' several-pick look: a row per `web.status`
  choice, `[x]` or `[ ]` then `<reach>  <address or no address now>`,
  checked from the choice's `on` (the running set, or stopped, the set a
  start would use), the cursor on the first reach that is on. An
  unavailable one is dimmed (`ConfirmModal::dimmed`) with its `why`; an
  available one's `why` (the node needing a login, or connecting)
  follows its address as a dimmed hint (`ConfirmModal::hint`) and the
  row toggles as any other. `↑↓`/`j`/`k` move, `space` turns the reach
  under the cursor on or off (an unavailable one can't be turned on: its
  why goes to the status line; turned off, it can), `enter` applies the
  set, `esc`/`q` cancel; `s` while on says `e` changes where.
  Applying (`App::web_reaches_picked`) the running set again closes
  with a status line, an unavailable reach in it included; else the
  picker stays open with a status line when the set holds an
  unavailable reach or is empty (`at least one reach`);
  a set adding `network` to what runs (all of it while off) asks first
  (`Confirmed::WebStart`: plain HTTP, anyone watching the network can
  take a paired device's session, terminals included); anything else
  starts at once, a changed set restarting the server. A new status
  rebuilds an open picker, the cursor kept on its reach while listed,
  the rows the user toggled (those differing from the status the picker
  was last built from) kept, every other row checked from the new
  status, and closes an open `WebStart` whose server was
  turned on or off or changed set since it asked (`the web dashboard
  changed: pick again`); a lost daemon closes either
  (`App::follow_web_reach`). A start queues `pending_web`
  (`WebPower::Start(reaches)`, `web.start {reaches: [...]}`); `S` asks `Stop the web
  dashboard?` (`Confirmed::WebStop`, it cuts off every browser) and a
  yes queues `WebPower::Stop` (`web.stop`), both sent as `Cmd::Web`. An
  answer refreshes the panel and says `started|stopped the web
  dashboard`; a failure is a status line.
- **Credentials**: this host's credentials as `devsandbox access ls`
  lists them, from the daemon's `access.ls`
  ([../../reference/credentials-cli.md](../../reference/credentials-cli.md#access-ls)),
  a tree as the Instances tab's, in `access.ls`'s order. `credential_nodes` flattens them into
  `CredNode`s: a `Credential` row each (NAME `▸`/`▾` and its name, KIND,
  SOURCE, TOKEN, EXPIRES, INSTANCES), expanded by `→`/`space` into a
  `Secret` row per secret (`shared`, `@<profile>`: its token and expiry,
  how many instances take it), each followed by its `Rule` rows (under
  the secret of its `profile`, else the shared one) and its `Answer`
  rows (the answers kept in `access.json`). Both read effect, who, what,
  how long: a kept answer `allowed  <instance>  <scope>[ on <repo>][ for
  <target>]  until <instance>'s rm  <request id>` or `denied  <instance>
  <scope>…  until revoked  <request id>`; a rule `allowed  sandbox <s>
  <scope>[ on <repo>][ (profile <p>)]  always (rule)  <request id|by
  hand>`, `every sandbox` for a rule naming none (`grant_row`). Within
  one secret's children the effect, who and scope columns are padded
  by char count to their widest (`grant_widths`), as
  `devsandbox access ls` pads instance names, so the columns line up. A
  credential's TOKEN is its one secret's (`static`, `oauth`, `none
  stored` yellow, `unreadable` or `broken` red) or `N secrets` in the
  worst one's colour; EXPIRES the soonest secret's (`Expires`,
  `tokens::in_days`), yellow within the warn window, red once expired,
  `-` when unknown; INSTANCES the distinct instances taking any of its
  secrets. `←` collapses a credential and jumps from a child to its
  credential; which credentials are expanded (by name) survives every
  refresh. Rows and Detail lines carry `Shade`d segments (`App` names
  the meaning, `ui.rs` `shade_style` the colour), styled as the
  Instances tab and `devsandbox access ls`: a credential's marker and
  name in `ACCENT` bold like a sandbox row, its SOURCE dim, INSTANCES
  green above 0 and dim at 0; `shared` italic and `@<profile>` with a
  dim `@` and a cyan profile, so the two never look alike; in a rule
  or kept answer row `allowed` green, `denied` red, an instance bold
  cyan, `sandbox <s>`/`every sandbox` and the scope plain, how long and
  the request id dim. Detail (`App::credential_detail`, `DetailLine`s drawn by
  `ui.rs` `credential_detail_line`, `fit_detail` growing the panel)
  pads its dim labels to the widest one so every value starts in one
  column, a continuation line under a blank label as wide; it holds a
  credential's name (`ACCENT` bold), kind and source, profiles, the shared secret's reach and
  the profiles holding their own, `max`, `members`/`approvers`/
  `delegate`/`as`, broad and orgs, then a line per approved and pending
  claim version (`<short> (latest) · <instances running it>`: the short
  hash dim, `(latest)` green, the instances bold cyan; a pending one all
  yellow) and its instances (bold cyan); a secret's key (shared italic,
  profile cyan), reach, token (`commands::access::render_token`), broken
  mark, expiry and each instance taking it, one per line as
  `commands::access::render_secret_state` prints them (the name padded
  to the widest, bold cyan; the short version dim; `approved` green or
  `not approved` yellow; why its credential can't be told dim); a rule's
  answer (`allowed for every instance of sandbox <s>`, or `of every
  sandbox`), how (`you picked "Always" on <request id>`, the id dim, or
  `written by hand in credentials.toml (edit it there)`), scope and
  repo, profile when set, credential (`ACCENT` bold) and, with a request
  id, the `d` hint; a kept answer's answer (`allowed for <instance>
  until it is removed` or `denied for <instance> until revoked`, the
  effect green or red, the instance bold cyan), how (`you picked "This
  instance"`, `"This instance (this target)"` for a presence answer, or
  `"Deny" on <request id>`), scope, presence target and
  call, secret, since when and the `d` hint.
  Every cell and line is plain text through `inbox::sanitize` (rule
  repos, instance names and targets come from configs and sandboxes).

  The worker fetches `access.ls` on connect and on `access.changed`
  (topic `access`); the App asks for it (`App::take_credentials_fetch`)
  when the tab is shown and every `CREDENTIALS_REFRESH` (5 s) while it
  is (`App::tick_credentials`, the event loop's clock), as expiry moves
  with time. `DaemonUpdate::Credentials` reaches `App::set_credentials`;
  a refused or failed fetch, or a lost connection, empties the list and
  the tab says why (`App::credentials_empty_line`: `credentials: needs
  devsandbox serve (<why>)`, the daemon's refusal), `loading…` before
  the first answer.

  `d` on a rule or kept answer row with a request id asks `Stop
  allowing <instance> <scope…>?`, `Stop denying <instance> <scope…>?` or
  `Stop allowing sandbox <s> <scope…>?` (`every sandbox` for a rule
  naming none), the scope as its row has it (`Confirmed::AccessRevoke`,
  `  on <credential or secret>, request <id>` and `  its next matching
  call asks again` under it); a yes says `revoking: allowing|denying
  <who> <scope…> (<request id>)…` and queues
  `pending_access_revoke`, sent as `access.revoke` (`Cmd::AccessRevoke`),
  whose reply line (`devsandbox access revoke <request>`'s) or refusal
  is the status line. A rule with no request id says `allowing <who>
  <scope…> on <credential> is written by hand in credentials.toml: edit
  it there`; on a
  credential or a secret `d` says it revokes rules and kept answers only,
  a credential or a secret being `devsandbox access revoke`'s.

The header's totals line (`data.rs` `totals_line`) ends with each installed
runtime in use and its version (`docker 24.0.7, podman 5.4.0`, `docker ?`
while unknown), or `no runtime` on a host without one
(`Snapshot::no_runtime`, a driver:
[../daemon/host-poll.md](../daemon/host-poll.md#a-host-with-no-runtime)).
It marks the snapshot stale with why when the daemon
connection is down, or after `STALE_AFTER_SECS` without a push.

Above the Instances and Services tables (`ui.rs` `draw_status_lines`),
each one row and only while set: `Snapshot.error` in red (a driver's
says nothing about the runtime), then
`identity_line` in yellow, `N sandboxes use /root (U to update)`,
counting the rows (a machine's included) with an un-acked identity note.
`U` opens the offer ([Identity modals](#identity-modals)).

The Instances, Services, Ports, Machines, Web UI and Credentials tables keep a scroll offset
per tab (`App::table_offset`), moved only when the selection leaves the
visible rows (`ui.rs` `render_table`, `scroll_offset`), and mark rows
hidden above or below with `▲`/`▼` on the right border.

## Process layer

`→`/`space` on an instance expands its processes. `poll.rs` asks the
daemon (`instances.procs`) for the expanded running instances plus the
selected one (for the Detail agent count), on expand, after a change, and
every 5 s (`PROC_TICK`), one request at a time and only on the Instances
tab (nothing else shows processes, and each target costs three `docker
exec`s). Signals are offered only on a container-namespace listing: a
`top` fallback's host pids are out of `exec kill`'s reach. `proc_state` turns each answer into a `ps --forest`-style
`ProcState::Rows` (then up to 5 tracked `devsbd run` rows, `run` in the
pid column, then a row per running helper session, `session` in the pid
column and `<id> attached|detached <argv>`: `session_rows`; ended and
`lost` ones can't be attached, so aren't rows) or a placeholder
`Message`. `is_agent` counts coding-agent processes by argv basename
(`AGENT_NAMES`) for Detail, run and session rows left out. The answer's
sessions, counted (`SessionCount::of`), ride on `ProcState::Rows`
(`sessions`, `App::session_count`): Detail shows `sessions: N (M detached)`
(`ui.rs` `sessions_line`, the detached part only when some are), and the
instance's tree row a `▣N` badge of the running ones (`SESSION_BADGE`,
yellow while some are detached) when the count is above zero. Only
fetched instances (expanded or selected, running) have a count; the
others show none, as with a helper predating sessions.

An instance [with no container](../instances/lifecycle.md#on-the-host) on
this host expands the same way (`has_processes`), its processes being those
devsandbox started there, and `s` stops it when something runs in it or one
of its own services does, else starts those (`App::own_services_up`).

On a process row only navigation and signals apply: `t` SIGTERM, `K`
SIGKILL, sent as `instances.signal`, and only when the rows are
container-namespace pids (`signalable`). A session row
(`App::selected_session`, its id from `tui::procs::session_id`) isn't a
process: `a`/`enter` attach it (`App::open_attach`,
[terminal.md](terminal.md)), `K` ends it (`pending_session_rm` →
`Cmd::SessionRm`, `sessions.rm` in the dashboard's root, a machine's
instance in its route's root there, `remote::instance_route`; the
answer's status line and a procs refetch come as a signal's,
`DaemonUpdate::Signalled`), and `t` is a status line saying so.

## Modals

`Modal`: `Config`, `Help`, `Logs`, `BuildLog`, `Confirm`, `Pairing`, `Qr`. A modal takes
every key and the wheel while up. Their data comes from the daemon as
`Fetch`es, one-shots on the daemon worker's connection
([overview.md](overview.md#threads)), answered by a `DaemonUpdate` that
fills the modal if it is still the one open:

- `enter`/`e` → `Config`: original and resolved config
  (`sandboxes.get`/`services.get`) beside the container's
  `containers.inspect`, a draggable divider between them.
- `l` (Instances) → `Logs`: `containers.logs` tail.
- `b` → `BuildLog`: `instances.buildLog` with `ansi`, coloured by
  `ansi::parse_line` (SGR only, other escapes dropped). While the instance
  is in flight, it's re-read `BUILD_LOG_REREAD` (100 ms) after each
  answer (`App::tick_build_log`, the event loop's clock, which then wakes
  every 30 ms: `App::following_build_log`) and on each
  snapshot, plus once after it ends; only the open log is read. One read
  is outstanding at a time, the interval counted from its answer, so
  2 s snapshots can't pile reads up and a slow daemon or link isn't
  asked back to back; 100 ms reads as live where snapshots alone come
  2 s or more apart. It shows the last `BUILD_LOG_LINES` (the end is
  what matters; `logs --build` has the rest) and follows the bottom
  unless scrolled away. Scrolled up, a re-read keeps the same lines shown
  as the cut window slides (`slid_by`: a replayed pty log isn't
  append-only, its last screenful may be redrawn between reads, so the
  longest shared prefix counts too). A removed instance's log (a
  cancelled `run` takes its record along) stays up as last read.
- `Confirm`: rm's branch question, "cancel the build?", the install of what
  a start lacks (`Confirmed::InstallDeps`), and the identity
  modals (`Confirmed::Identity`/`IdentityOffer`, a listing under the
  question: [Identity modals](#identity-modals)), and `P`'s profile
  picker (`Confirmed::Profile`: the allowed profiles listed, the current
  one marked, `↑↓`/`j`/`k` move, `enter` switches, `esc`/`q` cancel),
  and `a`'s session picker (`Confirmed::Attach`, the same keys, `enter`
  attaching), and a web device's
  revoke, the web server's stop and start (`Confirmed::DeviceRevoke`,
  `Confirmed::WebStop`, `Confirmed::WebStart`, y/n: Web UI tab), a rule
  or kept answer's revoke (`Confirmed::AccessRevoke`, y/n: Credentials
  tab), and
  the web server's reach picker (`Confirmed::WebReach`, the picker keys,
  `space` toggling, `enter` applying).
- `Pairing`: a pairing request's code field
  ([Pairing requests](#pairing-requests)).
- `Qr`: the web server's network address as a QR code (Web UI tab).
- `?` → `Help`: settings toggles, then every key by context.

## One-key actions and the pending queue

`App` never sends anything. A key sets a pending field (`pending_action`,
`pending_signal`, `pending_session_rm`, `pending_done`, `pending_fetch`, `pending_cancel`,
`pending_port`/`pending_unport`, `pending_machine_set`,
`pending_device_revoke`, `pending_pairing`, `pending_web`, `pending_inbox`,
`pending_open`, `pending_identity`, `pending_decide`,
`pending_access_revoke`, the `credentials_fetch` flag), and the
event loop takes each once per pass and hands it to a thread.

`App::dispatch_key` gives a key to the first of these that takes it:
`esc` over a selection (not into a focused shell, which owns `esc`), the
copy key over a selection, plain ctrl-c over a dashboard selection (a
legacy terminal sends ctrl+shift+c as it; a focused shell keeps its
SIGINT), the prompt, a stray chord (dropped), the modal, a focused
terminal, a focused Inbox thread zone, then the dashboard bindings. After
every key `App::on_key` clears the selection when a modal opened or
closed or the terminal tab changed (it would read another screen's rows),
and brings the Inbox pane in line with the cursor. No modal opens by
itself.

A letter or symbol key fires bare or with shift only: `App::stray_chord`
drops it with ctrl, alt or super ahead of the modals, the Inbox thread
and form zones and the tables, so ctrl-d (a shell habit, or the EOF a
closing pty sends) is not `d`. The chords that stay are ctrl-c (quit)
and ctrl-] (the terminal); the prompt, the Inbox input, a form's text
edit and a focused terminal take modified keys as their own.

- `s`: stop a running instance, start an exited one; an exited drifted
  one, a missing container or a failed phase gets a `rebuild` instead
  (worktree kept: `run` refuses the taken name and `rm` would destroy
  the worktree). `stopping`/`starting` sets drop repeat presses until
  the answer.
- `d`: `rm` right away (non-forced, so rm's own refusals and branch
  question still apply); on an in-flight row it asks to cancel the build
  (`instances.cancel`) instead.
- `o`: VS Code (`spawn_code`, reading `state.toml` locally); refused for
  a machine's row. A launch refused for credential claims comes back as
  `OpDone::LeakRefused` and opens a yes/no modal (`App::code_refused`),
  a yes resending it allowed ([ssh-agent.md](../helper/ssh-agent.md)).
- `P`: switch the instance's profile within its sandbox row's
  `profiles` (`remote::instance_sandbox`: a machine's row its machine's
  sandbox row; `actions.rs` `profile_switch`): with two allowed, the
  other one (the first when the current is neither); with more, the
  picker; with none other, a status line. It queues the same
  `PromptAction::Profile` as `:profile <instance> <profile>`.
- `a` (an instance row, not a process row): attach a terminal tab to one
  of the running instance's helper sessions, through a
  `Fetch::Sessions` (`sessions.list`): its one detached session, else
  its one running one, else a picker, detached first (an attached one is
  taken over); a stopped row or an unreachable
  machine's is a status line ([terminal.md](terminal.md), *What a tab
  runs*).
- `r`/`p`/`:`: the prompt ([command-line.md](command-line.md)); `t`:
  a terminal ([terminal.md](terminal.md)).

`busy` blocks every one-key action on an instance a live `run`/`rebuild`
is materializing.

## Verbs as requests

`run`/`rebuild`/`start`/`stop`/`rm`/`services.rebuild` go to the daemon
from `spawn_verb`, each on a thread and connection of its own (lazy
start), always with `detach: true` and this config root, the caller's env
and, for build verbs, a pty sized to the build-log modal
([../daemon/verbs.md](../daemon/verbs.md)). `run`/`rebuild`/`start` are
answered once the instance is registered (`start`: once its checks passed)
and the build runs on; `stop`/
`rm`/`services.rebuild` are held until done. Quitting cancels none. The
answer becomes a status line (`verb_status`), or for an unanswered rm a
`confirm` whose `Confirm` modal resends it with `deleteBranch`. A verb
for a machine's row carries `machine` and its remote root
(`routed_verb_call`). A verb refused for want of something devsandbox can
install here opens a modal offering it (`VerbEnd::MissingDeps`,
[missing-deps.md](../instances/missing-deps.md#in-the-dashboard)). No
daemon, no verb: the dashboard never builds in
its own process.

`rename` (`instances.rename`), profile switches (`instances.setProfile`,
answered by `DaemonUpdate::ProfileSet`), done flags (`instances.done`, from Inbox
thread actions), signals, cancel and the modal reads share the daemon
worker's connection. Rows change with the next snapshot push, after which
the processes are refetched.

## Identity modals

The dashboard's side of the identity migration
([../config.md](../config.md#identity-findings)), the CLI prompt's
counterpart ([../daemon/verbs.md](../daemon/verbs.md#the-identity-prompt)). Both go through
the same fns, `serve::verbs_client::identity` (`gather`, `listing`,
`answer`), which the daemon worker runs over its connection
(`Cmd::Identity`, `Worker::identity`), a machine's root through that
machine (`machine`, `config.*` being forwarded quick calls).

- **Verb modal.** `take_pending_action` passes every queued action
  through `identity_gate`, so a key and the `:` prompt alike get it: a
  `run` (its sandbox) or `rebuild`/`start` (its instance's own row,
  `remote::instance_sandbox`) whose sandbox row has un-acked notes isn't returned; a
  `Confirm` modal holds it instead, listing those notes, `[u] update /
  [c] continue as is (don't ask again) / [s] skip this time` (`esc`/`q`
  skip too). Decided from the snapshot alone. `s` releases the verb
  (`cleared_action`, returned next without asking again). `u`/`c` queue
  an `IdentityReq::Answer` holding it, on the notes' ids
  (`IdentityOn::Notes`, `Scope::Ids`: only what the modal listed is
  touched): the worker reads the root's findings and does what the CLI's
  `u`/`c` do (`config.migrate`; `config.ack`, a TOML root user kept by
  `migrate {keep}`). Its `DaemonUpdate::Identity` carries the verb back:
  `App::identity_answered` releases it, the update's line (a YAML
  config's hand edits included) leading the verb's status line; a
  `conflict` drops it, clearing its guards as a failed verb's
  (`verb_answered`).
- **Offer.** On the first snapshot (`identity_offered`, once per
  dashboard) and on `U` (Instances and Services tabs), an
  `IdentityReq::Offer` reads every un-acked finding, an unused template's
  included (`Scope::All`), of the dashboard's root plus each machine root
  whose rows carry un-acked notes (`offer_routes`; a machine's unused
  templates are left to its own dashboard). The answer
  (`DaemonUpdate::IdentityOffer`, `App::identity_offer`) opens a modal
  listing them per file, `[u] update / [c] continue as is / [l] later`;
  `u`/`c` send `IdentityOn::Groups`, whose file hashes guard the write
  (`conflict` when the file changed since). Nothing to list: `U` says
  "no config uses /root", the first one says nothing; the first one
  doesn't cover a modal already up.

A rewrite changes `config_hash`, so the next push shows the affected
instances drifted and their notes gone.

## Permission requests

The dashboard answers the broker's held asks
([../credentials/broker.md](../credentials/broker.md#permission-requests))
in the Inbox: the daemon mirrors each pending request as an ask thread,
and the dashboard reads it from the store like any thread
([inbox-tab.md](inbox-tab.md#thread-actions)); nothing opens by itself
over what the user is doing (`app/access.rs`).

- **Text.** The thread's title and message are the daemon's
  (`daemon::access_ask`, `commands::access::request_text`), plain text:
  `` `<instance>` (sandbox <sandbox>) asks for credential `<credential>`
  (<kind>) ``, then its scope (and repo), `METHOD route`, a presence
  request's `target` (the tag or ref, `AccessRequest::presence`) and its
  id. A login request (`AccessRequest::login`) reads `` `<instance>`
  (sandbox <sandbox>) logs in credential `<credential>` (<kind>,
  <writes>) as <account> `` (no `as <account>` for a claim naming none,
  `commands::access::as_account`; `<credential>` without a profile
  secret's `@<profile>`, `commands::access::login_credential`)
  (`<writes>` which secret it writes, through
  `commands::access::replacing`: `new`, `adds profile <profile>'s
  secret, its other secrets stay`, `profile <profile>'s secret, replaces
  <what>` or `replaces <what>`, `<what>` the stored secret as the home
  described it, `AccessLogin::replaces`), then the claim's note and the
  id.
- **Buttons.** While the thread awaits its answer, its pane shows the
  answers its `HostAsk` fixes (`HostAsk::answers`, through `app/inbox.rs` `ask_answers`),
  never anything a container wrote: a scope request `1` once, `2` this
  instance, `3` always, `4` deny; a presence request `1` once, `2` this
  instance (this target), `3` deny, never always; a login request `1`
  confirm (store the tokens: `once`, no name, so a new credential takes
  its default name) and `2` deny (picking another name is `devsandbox
  access approve <request> --name`'s). A number queues `pending_decide`
  (`App::answer_ask`, status `answering <id>…`), sent as `access.decide`
  (`Cmd::AccessDecide`); the reply (`DaemonUpdate::AccessDecided`,
  `App::access_answered`) is a status line worded as `devsandbox access
  approve|deny`'s (`commands::access::decided_line`), or the refusal. A
  number past the buttons says `no action N`. Neither `enter` nor `d`
  answers: each says which numbers do.
- **One answer at a time.** A request whose answer is out
  (`access_in_flight`) ignores further presses, saying `still answering
  <id>…`, until its reply comes back.
- **Closing.** However it is answered (here, another dashboard, the
  CLI), or when it expires, the daemon's next sync closes the thread: its
  buttons go, a number says `permission request <id>: no longer pending`
  and `enter` or `d` `nothing left to answer`.
- **Count.** While any is pending, the tab bar's right side leads with
  `N permission request(s) (Inbox)` (`App::access_note`: the Inbox's
  access ask threads needing the user, so not an archived one, whose
  sandbox is gone; joined with the pending pairing requests' count by
  `App::attention_note`), alone when the totals don't fit beside it.
- **`:access`** opens the oldest pending one (`App::open_oldest_access`,
  the lowest thread id): the Inbox tab, the Needs you view when the
  current view hides it (`App::open_inbox_thread`), the thread selected
  and its pane focused; with none, `no pending permission requests`.
- **Opened from a popup.** A click on a request's desktop popup (Open
  Inbox, [notifications](../daemon/notifications.md#open-inbox)) runs
  `devsandbox -C <dir> --open-request <id>` in a terminal: a hidden
  top-level flag (`Cli::open_request` in `src/main.rs`), read only when
  the dashboard opens, and left out of the CLI skill as `--in-process`
  is. `tui::dashboard` hands it to `App::open_request`, which keeps it
  for the Inbox's first load from the store, as the dashboard starts:
  once it is installed (`App::set_inbox`), `App::open_requested` opens
  that request's access ask thread while it's pending, as `:access`
  opens one, else the oldest pending one (`App::open_oldest_access`,
  the same status line when there is none). A first load that fails
  drops it (`App::inbox_not_loaded`), so a later load never opens it
  over what the user is doing.

## Pairing requests

The dashboard approves the web dashboard's devices
([../web/devices.md](../web/devices.md)) by the code each one shows, in
the Inbox: the daemon mirrors each pending request as an ask thread
([../web/devices.md](../web/devices.md#in-the-daemon)), and the
dashboard reads it from the store like any thread
([inbox-tab.md](inbox-tab.md#thread-actions)). The code is typed in a
`Modal::Pairing` (`PairingModal`, `app/web_ui.rs`), which only the user
opens; nothing opens by itself over what the user is doing.

- **Buttons.** While the thread awaits its answer, its pane shows the
  answers `HostAsk::Pairing` fixes: `1` "Approve: type the code it
  shows", `2` "Deny" (`App::answer_pairing_ask`). Both need the request
  in the Web UI tab's `webPairing.pending` list (`App::pairings`, by
  the thread's key): without it (ended, or the daemon unreachable) a
  number says `pairing request <id> isn't listed: it ended, or the daemon
  is unreachable`. `1` opens the request's modal; `2` denies it as `d`
  on its row does. A number past the buttons says `no action N`; neither
  `enter` nor `d` answers; the target keys say `devsandbox asks this: no
  instance to open` (`thread_target`: the owner is `inbox::HOST_OWNER`).
  A closed thread has no buttons and a number says `pairing request
  <id>: no longer pending`.
- **Modal.** "Pair a device": `<name> (<address>) asks to use the web
  dashboard. Type the code it shows.`, then the code field (`482 9__`,
  `ui.rs` `pairing_field`). Digits fill it, up to `CODE_LEN` (6); other
  characters are ignored, `backspace` deletes. `enter` with 6 digits
  queues `pending_pairing` (`PairingAnswer::Approve`), sent as
  `webPairing.decide {id, code}` (`Cmd::PairingDecide`), and the modal
  says `checking…`, ignoring every key but `esc` until the answer
  (`DaemonUpdate::PairingDecided`, `App::pairing_answered`); with fewer,
  it says how many to type. `d` denies (`{id, deny: true}`) and closes,
  no confirm: a denied device can ask again. `esc` closes it: the
  request stays pending and listed. The Web UI tab's `enter` on a
  request row opens it too (`App::pair_selected_request`).
- **Answers** (`PairingOutcome`, from the error code in
  `daemon.rs` `pairing_outcome`): a decision closes the modal with a
  status line (`paired <name> as <id>`, `denied <name>`); `invalid` (the
  code doesn't match) keeps it open with the daemon's message and the
  field cleared; `not-found` (decided elsewhere, expired) closes it with
  `that pairing request ended`; any other failure stays in the modal. A
  request gone from the list closes its modal with a status line, unless
  it was being checked (the answer says what happened). However it is
  answered (here, the CLI) or when it expires, the daemon's next sync
  closes the thread.
- **One answer at a time.** A request whose answer is out
  (`pairing_in_flight`, apart from the modal) reopens showing
  `checking…` and takes only `esc`, and `2` on its thread or `d` on its
  row says it is already being answered: no second `webPairing.decide`
  goes out for it.
- **A lost daemon.** The worker's lost connection doesn't empty the
  pairing list (it does the others); the event loop's
  `DaemonUpdate::Down` does, through `App::pairings_lost`: the modal
  closes without a status line and answers in flight are forgotten.
- **Count.** While any is pending, the tab bar counts the Inbox's
  pairing ask threads needing the user, `N device(s) asking to pair
  (Inbox)` (`App::pairing_note`), after the permission requests: the
  Inbox is the one source the note and `:pair` share, not the Web UI
  list.
- **`:pair`** opens the oldest pending one (`App::open_oldest_pairing`,
  the lowest thread id) as `:access` does; with none, `no device is
  asking to pair`.

Limitations: [status.md](../../status.md#dashboard)
