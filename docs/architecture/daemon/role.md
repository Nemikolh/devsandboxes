# The host daemon: `devsandbox serve`

One per-user, per-host background process that owns the live host side of
devsandbox, so it keeps working with the dashboard and the terminal closed.
Read this first for anything in `src/serve/`; the siblings go deeper.

Code: `src/serve/mod.rs` (module list), `endpoint.rs` (`socket_dir`,
`Listener`, `connect`), `daemon.rs` (`serve`, `run`, `acquire_lock`,
`Shared`, `Exit`), `idle.rs` (`Holders`, `decide`, `IDLE_TIMEOUT`),
`client.rs` (`connect`, `ensure_running`, `spawn_detached`), `install.rs`
(`install_cli`, `uninstall_cli`, `lazy_start`, `plan`), `proto.rs`
(`Version`, `PROTOCOL`), `src/daemon_config.rs`, `src/exe.rs`
(`own_build_stamp`).

## What it owns

- **The one container poll** (`host.rs`): bridges to every running
  instance's helper (ssh-agent relay, outbox drain into `inbox.json`,
  desktop popups, in-container control ops), watched roots' snapshots,
  the startup `autostart = true` pass. → [host-poll.md](host-poll.md)
- **Verbs as requests**: `run`/`rebuild`/`start`/`stop`/`rm`/
  `services.rebuild`, each a `devsandbox --in-process` subprocess.
  → [verbs.md](verbs.md)
- **Port forwards**: every Ports-tab forward, ad-hoc and configured.
  → [forwards.md](forwards.md)
- **Feature updates**: each declared update run on schedule, as a
  `devsandbox --in-process update` subprocess. → [updates.md](updates.md)
- **Machine links**: remote hosts over ssh. → [machines.md](machines.md)
- **The API** on its socket (JSON lines), used by the CLI, the dashboard
  and the npm package. → [client-server.md](client-server.md),
  [api.md](../../reference/api.md)

## Files are the truth

State lives on disk, next to `state.toml` in `<data-dir>/devsandbox/`
(`$XDG_DATA_HOME`, else `~/.local/share`): `state.toml` (instances),
`inbox.json`, `forwards.toml`, `machines.toml`, `daemon.config.toml`,
`profiles.toml` (the user's, read per open), `logs/verbs/`. The daemon keeps only caches (snapshots, links, bridges) and
writes through the same locked read-modify-writes as the CLI. So any
command still works without a daemon: verbs fall back to running in the
CLI's process, Inbox mutations run locally, and a new daemon picks up
where the last one left off.

The user's own files are the client's to write: the example config
(`run::offer_example_config`) is offered and written by the CLI, never the
daemon. One exception: `config.migrate` (`config_identity::ops::migrate`)
rewrites a config root's config file in the daemon, because the dashboard
and machines have no other way to write it (a machine's config is
rewritten by that machine's daemon). It writes through `migrate_file`'s
`.bak` + tmp + rename, and only for a request naming the file's current
hash.

## Socket, lock, log

| file | where |
|---|---|
| `serve.sock` (0600) | socket dir: `$XDG_RUNTIME_DIR/devsandbox/`, else the state dir |
| `serve.lock` | socket dir |
| `serve.log` | state dir: `$XDG_STATE_HOME/devsandbox/`, else `~/.local/state/devsandbox/` |

Empty or relative XDG values are ignored. The socket dir is created (or
reset) 0700. The path carries no config root: one daemon per user
([why](decisions.md#one-daemon-per-user)), config roots are request params. **Access
control is the file permissions**: whoever can connect can exec into every
container, like `docker.sock`. No TCP listener.

`serve.log` is appended to, never rotated: start (socket, pid, version,
keep-alive), handoff/shutdown, runtime lost/back, forward status lines,
exit, autostart notes, feature updates run and failed.

## Lazy start

`devsandbox serve [--keep-alive] [--socket-dir]` runs in the foreground,
but it's plumbing: `client::connect` sends a `hello`, and when nothing
answers it starts one and polls the socket up to `START_TIMEOUT` (5 s).
Without a unit, `spawn_detached`: `setsid` (the terminal's hangup and
Ctrl-C don't reach it), cwd `/`, stdin `/dev/null`, output appended to
`serve.log`, every other fd close-on-exec
(`cloexec_above_stdio`: one the CLI inherited without CLOEXEC, as a
shell's `exec 7>&1`, would keep its caller's pipe open for the daemon's
life). Between fork and exec the child runs only `setsid` and
`cloexec_above_stdio` (async-signal-safe, no allocation: `sysconf` is
called before the fork); fds are marked CLOEXEC rather than closed, as
std's exec-error pipe must stay open up to the exec. With a unit
installed it goes through the service manager (*Boot start*).

The daemon holds an exclusive lock on `serve.lock` for its life
(`acquire_lock`). A second daemon that finds it held and the socket
answering exits 0 (`Exit::AlreadyRunning`), so of two racing starts the
loser's client reaches the winner. A holder that doesn't answer yet
(starting, draining) is waited for up to `LOCK_WAIT` (10 s). With the
lock taken, a stale `serve.sock` is replaced.

Who starts one: the dashboard, the verbs' CLI side, `run`/`rebuild`/`start`
after they ran (`ensure_running`, a failure is one `warning:` line),
commands relaying the ssh-agent (`ensure_bridge`), `devsandbox api
--stdio`, `devsandbox machine …` and anything routed to a machine. Never
an `--in-process` process (`client::set_in_process`): the daemon's own
verb subprocesses, the CLI's fallback, the dispatcher's child ops. Never
`devsandbox inbox` (uses a running one only) or `devsandbox port`.

The daemon inherits its starter's environment (`DEVSANDBOX_RUNTIME`,
`SSH_AUTH_SOCK`, `DISPLAY`, `XDG_*`); a verb runs with the env sent in
its request instead ([verbs.md](verbs.md)).

## Version handoff

`Version` is the semver plus the binary's mtime (`exe::own_build_stamp`,
read at process start so an upgrade replacing the file doesn't change it),
compared as `(major, minor, patch, build)`: a rebuilt dev binary counts as
newer. When a `hello` is newer than the daemon, the daemon stops accepting
and removes `serve.sock`, answers `handoff: true`, drains, and exits. The
client then starts its own, which waits for the lock. Equal or older
clients proceed, but for a **forced** hello (`HelloParams::force`), which
hands off whatever its version: honored only on a local (`Full`)
connection whose peer runs as the daemon's uid
(`endpoint::peer_is_own_user`), never on a fleet control plane's `Worker` one. A
fleet member sends it after installing the fleet's pinned build, older or newer
([fleet](fleet.md#versions),
[pinned fleet build](decisions.md#pinned-fleet-build)).

## Holders and idle exit

The daemon exits `IDLE_TIMEOUT` (10 min) after its last holder left
(`idle::decide`, pure). `Holders` (filled in `Shared::holders`):

- `clients`: open connections (dashboard, `api --stdio` relay, a command
  holding a bridge), but not attach-only ones: a connection whose only
  requests are `hello` and `instances.attach` (`client::attach_hold`, a
  TTY `exec` left open for days) holds nothing (`ConnEntry::holds`; any
  other request makes it a holder for good);
- `forwards`: every live forward, ad-hoc or configured, whatever its state;
- `live_instances`: running instances carrying a credential claim or
  package cache hosts (the broker serves them), binding a checkout (the
  git guard watches it, [host poll](host-poll.md#the-git-guard-watch)) or
  declaring `dispatcher` or `inbox = true` (`host::expects_host`,
  `host::holds_host`), as of the last poll;
- `control`: in-flight control requests (`devsbd events --follow` streams
  included);
- `verbs`: verb subprocesses not reaped (detached and adopted ones too)
  plus verbs forwarded to a machine while their ssh runs;
- `autostart`: the startup pass while it runs;
- `updates`: a feature update pass while it runs
  ([updates.md](updates.md#holding-the-daemon));
- `links`: the links this host dials, one per registered machine
  (`Kind::Ssh` entries of `machines::service::Handle::entries`): a
  member's daemon stays up while it's in a fleet, or its machines would
  lose it as an inbound neighbor. A machine dialing this host holds it
  through its `fleet-link`'s `links.inbound` connection (`clients`);
- `web`: 1 while the web dashboard's server is wanted (`[web] enabled`
  at start, or `web.start` until `web.stop`), between its restarts too
  (`serve::web::Web::wanted`, [server](../web/server.md#supervision)).
  Its own connections to the socket are `clients` as well;
- `host_logins`: instances with no container that have logins wired, until
  `rm` or an `exec` that finds the logins gone (`HostLogins::wired`): a
  shell open there, or a tmux started from it, goes out through this
  daemon's listener ([host.md](../credentials/host.md#the-listener)).

`--keep-alive` or `[serve] keep-alive = true` in
`daemon.config.toml` (read once at start; a bad file is logged, defaults
used) disables the idle exit, as does being a
[fleet control plane](fleet.md#control-plane-mode) (`control_plane = "self"` in `member.toml`, asked
at each pass of the loop).

## Drain

Idle exit, handoff and `shutdown` share one exit path (`daemon::run`):
listener and socket go first (so a handoff or `shutdown` reply is only
read once nothing answers), subscribers get `closing` (`reason`: `handoff`,
`shutdown`, `idle`), the permission requests drain (`Registry::drain`:
held calls and `access wait` answered `pending`,
[broker](../credentials/broker.md#permission-requests)), and so do the
web pairing requests (`Pairings::drain`: `webPairing.wait` answered
`pending`, `webPairing.open` refused `busy`,
[devices](../web/devices.md#pairing-requests)), the
[login listener](../credentials/host.md#the-listener) closes and drains the
broker, the host poll
stops, the web dashboard's server is stopped (`Web::shutdown`,
[server](../web/server.md#supervision)), the git guard watch is told to stop (no pass starts after it, and a
running one skips what is left of its reads), and every bridge is quiesced
(`Host::quiesce`: `Caps(0)`, so the
helper opens no new stream on it, and the broker drained;
[bridges](../helper/bridges.md#a-draining-daemons-bridges)), connections
drain up to `DRAIN_TIMEOUT` (5 s, `Shared::drain`), then each part stops
before what it calls through: `serve-watch`, `CRED` sync, agent routes,
routes, the publisher, the machine links (ssh killed), then the forwards.
State-writing control ops in flight are waited for, up to
`SETTLE_TIMEOUT` (4 s, so the drain and the settle stay under a
successor's `LOCK_WAIT`; `Bridges::settle_writes`); one still running then makes the process exit at once, cutting everything,
with the start lock held until it has, so no successor runs a control op
beside it (`drain: <n> state-writing control op(s) still running …` in
`serve.log`). Otherwise the bridges carrying no open stream go
(`Bridges::shed`), the git guard watch is waited on up to its
`JOIN_WAIT` (3 s; a pass still running then is left behind, its guard
serialized with a successor's by the record's lock, and cut if the process
ends first), the autostart and update threads are joined (`Host`
dropped), then the start lock: a successor can start now, and never
overlaps this one's forward ports, links, poll, publisher or control
writes. Attach-only connections are cut and never waited on.

What's left is a lame duck: the kept bridges' open streams (broker
connections, a brokered WebSocket's included, endpoint streams, terminal
sessions) and this process's
channels (`Shared::spawn_channel`: endpoint splices, `PTY`, `TUNNEL` and
other fleet channels taken over from serve.sock, connections of the login
listener) run to their end. The
process exits when the last one ends or `LAME_DUCK_MAX` (10 min) passes,
cutting the rest, whichever is first (`daemon::lame_duck`), and only then
drops the kept bridges. `serve.log` says `lame duck: <n> bridge(s) kept
for <streams> open stream(s), <channels> channel(s) open; …` at its start
and `the last kept stream ended` or `<secs>s passed, cutting …` at its
end; nothing kept, no lame duck. Every exit goes through it, `shutdown`
and the idle exit as well as a handoff, each bounded by `LAME_DUCK_MAX`
(an idle exit rarely keeps anything: a running claim's instance is a
holder). Each lame duck has its own bound, so a second handoff while one
lingers adds a second, as bounded. Local verbs in flight don't hold the drain and aren't
cancelled; the successor adopts them ([verbs.md](verbs.md)). A
non-`detach` verb forwarded to a machine is the exception: killing its ssh
cancels it on the remote ([machines.md](machines.md)). Ad-hoc forwards
come back from `forwards.toml` ([forwards.md](forwards.md)).

## Boot start: `serve install` / `uninstall`

Opt-in: hands the daemon to the user's service manager so it runs from
login (what `autostart = "runtime"` containers need: a container can't
start a host process).

| | unit | manager calls |
|---|---|---|
| Linux | `$XDG_CONFIG_HOME/systemd/user/devsandbox.service` (else `~/.config/…`) | `systemctl --user daemon-reload`, `enable`, `restart` |
| macOS | `~/Library/LaunchAgents/dev.devsandbox.serve.plist` | `launchctl bootout` (failure ignored), `bootstrap` (`BOOTSTRAP_ATTEMPTS` = 3) |

`ExecStart=` words double `%` (specifiers) and, in arguments only, `$`
(systemd takes the executable path's `$` literally; it refuses one with
`"`, `\` or `'` however escaped). `bootstrap` right after a `bootout` can
fail while launchd still tears the old job down, hence the retries.

Other unix systems get an error. The unit runs the installing binary's
absolute, symlink-resolved path with `serve --keep-alive --socket-dir
<dir>`, output appended to `serve.log`, and carries `CAPTURED_ENV` as set
at install time: `PATH`, `DEVSANDBOX_RUNTIME`, `DOCKER_HOST`,
`DOCKER_CONTEXT`, `CONTAINER_HOST`, `XDG_DATA_HOME`, `XDG_STATE_HOME`
(services start with a minimal `PATH`, where the runtime CLIs wouldn't
resolve, and the XDG dirs keep the same `state.toml`, `inbox.json` and
`serve.log` as the shell's clients). Not `SSH_AUTH_SOCK` (it rotates;
clients report theirs via `bridges.ensure`), not `DISPLAY`: the unit
starts with `default.target`, before a desktop session imports its
display into the user manager, so the URL opener reads the manager's env
when it opens (`open::open_here`,
[bridges.md](../helper/bridges.md#opening-urls-kind-open)).

`install`: write the unit; if a daemon answers, send it `shutdown` and wait
up to `STOP_WAIT` (10 s); the manager calls (`restart`, not `enable
--now`: a managed daemon still draining after the `shutdown` counts as
active, so a start would no-op); wait up to `START_WAIT` (5 s) for an
answer. Restart policy `Restart=on-failure` / `KeepAlive
{SuccessfulExit false}` ([newest binary wins](decisions.md#newest-binary-wins)).

With a unit installed, every lazy start goes through `install::plan`: a
handoff always rewrites the unit from the client's binary and env (newest
binary wins, dev builds included) then restarts it
(`install::manager_start`, as `install` does; the new one waits for its
lock); a plain start leaves a
working unit alone, so an older binary doesn't take it over, and only
rewrites one whose binary is gone (a Homebrew `Cellar` or npm path an
upgrade removed). Any manager failure is one `serve.log` line and a
detached start instead; the client's poll connects to whichever daemon
comes up.

`uninstall`: systemd `disable --now` + remove + `daemon-reload`; launchd
`bootout` + remove. The manager stops the daemon by signal, so clients see
no `closing`. `tests/service_manager.rs` runs against the real managers
only with `DEVSANDBOX_SERVICE_MANAGER_E2E=1`.

## Platform

Unix only: see [platform-support.md](platform-support.md).

Limitations: [status.md](../../status.md#daemon)
