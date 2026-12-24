# Desktop notifications from the daemon

On Linux, the broker's permission and login popups go through the
daemon's notifier: the [desktop notification
spec](https://specifications.freedesktop.org/notification-spec/latest/)
over the session bus, through devsandbox's own minimal D-Bus client. A
popup shown that way can carry actions, report the one the user invoked
and be closed once it's no longer wanted, which `notify-send` can't.
Every other popup (helper `notify` records, pairing, guard asks, claim
versions, fleet) and every popup off Linux keeps
`devsbd::desktop::notify_desktop` (`notify-send`, `osascript`).

Code: `src/notifier.rs` (`Popup`, `desktop`),
`src/notifier/session.rs` (`Notifier`, `Notifier::spawn`,
`Notifier::show`, `Notifier::retain`, `Notifier::stop`, `OnAction`,
`Owner`,
`notify_call`, `escape`, `OWNER_RULE`, `SIGNAL_RULE`,
`CALL_TIMEOUT`), `src/dbus/mod.rs` (`address`, `Address`, `Conn`,
`Conn::accept_from`, `Event`, `read_message`, `MAX_FRAME`), `src/dbus/wire.rs`
(`Message`, `Value`, `frame_len`, `decode`, `MAX_MESSAGE`),
`src/devsbd/desktop.rs` (`critical`), `src/broker/serve.rs`
(`Service::with_notify`, `Service::with_open_inbox`, `Service::raise`),
`src/broker/asks.rs` (`popup_actions`, `POPUP_OPEN`,
`Registry::answer_from_popup`), `src/notifier/terminal.rs` (`argv`,
`command`, `Launcher`, `Launcher::probe`, `Launcher::open`),
`src/open.rs` (`display_env`), `src/serve/daemon.rs` (`run`,
`publish_access`, `popup_action`, `request_root`, `inbox_dir`).

## Wiring

The broker's `Service` raises every popup through one value, a
`Fn(Option<&str>, Popup)`: the key is the request id for a permission
or login request (`Service::raise`, the login popup in
`Service::exchange`) and none for the `"credentials"` notices
(`notice_login`, the expiry notice). `Service::new` sets it to
`notifier::desktop`; on Linux the daemon replaces it
(`Service::with_notify`) with a `Notifier`'s `show`, built next to
`Service::from_host` and kept in `Shared::popups`. The popups'
`RateLimit` applies before either.

A permission or login popup carries the buttons `asks::popup_actions`
lists: "Approve once" (`once`) and "Deny" (`deny`), "Deny" alone on a
login whose account can't be approved from a popup, the cases *Popup* lists ([broker](../credentials/broker.md#permission-requests),
*Popup*), and `default` "Open Inbox" ([Open Inbox](#open-inbox)) when
the daemon found a terminal: three actions at most. The daemon's
`OnAction` is `daemon::popup_action`: the key is the request id,
`default` opens the Inbox on it on a thread of its own, so the
notifier's thread never waits on it, and every other action goes to
`Registry::answer_from_popup`: `once` answers `once`, `deny` answers
`deny-once`, any other action does nothing. It runs on the notifier's
thread and never calls back into it: the answer's registry change
reaches the notifier as one more queued command. The `"credentials"`
notices carry no button.

## Open Inbox

A click on a permission or login popup opens the dashboard on its
request, in a terminal. `daemon::run` probes once, next to
`Service::from_host` (`Launcher::probe`): when no terminal is found
it logs one `serve.log` line and the popups never offer `default`;
when one is, `Service::with_open_inbox` makes both kinds offer it.

The terminal is the first of these that exists (`terminal::argv`, a
name on `PATH` as `runtime::installed::on_path` finds it, or a path):
`xdg-terminal-exec <cmd…>`, `$TERMINAL -e <cmd…>` (unset or empty is
skipped), `x-terminal-emulator -e`, `ptyxis --`, `gnome-terminal --`,
`konsole -e`, `kitty`, `alacritty -e`, `wezterm start --`. The
command is `<devsandbox> -C <dir> --open-request <id>`
(`terminal::command`, the binary from `exe::devsandbox`), which the
dashboard opens on that request
([dashboard](../dashboard/tabs-and-actions.md#permission-requests),
*Opened from a popup*). `<dir>` is the asking instance's `config_dir`
in `state.toml` while the request is pending (`daemon::request_root`)
when that directory exists, else `~/.devsandboxes` when it exists (the
config root the daemon lists as the user's own, `lent::listed_roots`),
else the user's home (`daemon::inbox_dir`): the dashboard's instance
tree is the tree of the config root it runs in, and the daemon's own
directory is its socket directory, no config root.

`Launcher::open` runs it with the display env `open::display_env`
gives (the daemon's own `DISPLAY` or `WAYLAND_DISPLAY`, else the
session's from `systemctl --user show-environment`, for a daemon
started outside the session), in its own process group, stdio null,
reaped on its own thread. Each open is one `serve.log` line naming the
request, the terminal and the directory; no devsandbox executable
(`exe::devsandbox` failing), no terminal found any more, no display or
a failed spawn is one line too, and nothing opens. The daemon neither
answers nor closes the popup on the click; the server may dismiss it
itself (GNOME and mako destroy a non-resident notification once it is
activated). The request is answered in the dashboard, or from the
popup's buttons while it is still shown.

## The notifier

`Notifier::spawn` starts one thread owning the bus connection.
`show(key, Popup { title, body, level, actions })` and
`retain(pending)` only queue a command on its channel, so no caller
waits on the bus. The
thread blocks on that channel, and the connection's reader thread on the
socket: an idle daemon costs no wakeups, and one that raises no popup
never connects.

The first `show` connects: `Hello`, `AddMatch` for
`NameOwnerChanged` of `org.freedesktop.Notifications` and for the
server's signals, `GetCapabilities` (which starts a D-Bus-activated
server), then `GetNameOwner`. Its signals count only from that owner's
unique name, checked again when they're handled: one the old owner sent
before an owner change could name an id the new server reuses. `Notify` goes out with `app_name`
`devsandbox`, the popup's actions as the spec's alternating key/label
list, the `urgency` hint from `Level` as `notify-send -u` gets it
(`desktop::critical`: `Error` is critical, the rest normal) and
`expire_timeout` -1. When the server advertises `body-markup`, the
body's `&`, `<` and `>` are escaped; the title is plain text by the
spec. A keyed popup is remembered (key → notification id, and the popup
itself while it's wanted); showing a key again replaces its popup
(`replaces_id`). `ActionInvoked` for a remembered id calls the
`OnAction` callback set at construction with the key and the action,
only when the action is one of the popup's own: any other is dropped,
so a server can't press a button the popup didn't show;
`NotificationClosed` forgets it. Closing a key ([Closing](#closing))
forgets it and sends `CloseNotification`. Calls the bus routes to us
get `UnknownMethod`.

Each call waits for its reply at most `CALL_TIMEOUT` (5 s). A write or
read error, a timeout or the connection closing drops the connection;
the server's popups are then dead, as their signals go to our old unique
name. The next connection (opened at once when the bus closes ours, or a
`CloseNotification` finds it lost, while a keyed popup is wanted, else by
the next `show`, which retries once on a fresh one) closes the old ids
when the server is the same one, and shows every still-wanted popup
again. A new owner of `org.freedesktop.Notifications` (the server
restarted) is handled the same way on the open connection: its predecessor's popups went with it,
so the wanted ones are shown again on the new one.

No session bus, a refused authentication or no notification server: the
popup goes to `notifier::desktop`, and isn't remembered.

## Closing

A popup is closed once its request stops being pending, wherever it was
answered, and when the daemon exits, so no dead buttons linger.

`retain(pending)` closes every remembered key not in the list
`pending` returns. `pending` is a function run on the notifier's thread
when the command comes up, not a list taken by the caller: a list
read before a request opened, then queued after its `show`, would close
its popup. With nothing remembered, `pending` isn't run. The registry's
change hook (`daemon::publish_access`, set by `Registry::on_change`)
queues `retain` with `Registry::pending`'s ids on every change. A
request answered before its popup is shown still gets it closed: its
held call raised it and then waits, and that waiter's leaving is one
more change, queued after the `show`.

`stop` closes every popup shown on the live connection, then ends the
thread; it waits at most `STOP_WAIT` (2 s). `daemon::run` calls it once
the registry is drained and the held calls released, before it exits:
the process may end before the notifier's last handle drops. Dropping
the last handle does the same without waiting.

## The D-Bus client

`src/dbus/` is the subset the notifier needs, no more:

- **Address**: the first `unix:path=` or `unix:abstract=` entry of
  `DBUS_SESSION_BUS_ADDRESS`, `%xx` unescaped, else
  `$XDG_RUNTIME_DIR/bus`.
- **Authentication**: SASL `EXTERNAL` with the hex of the uid's
  decimal digits, then `BEGIN`; no fd passing.
- **Messages**: method calls, returns, errors and signals with their
  header fields; bodies over `y b i u s o g v`, arrays, dict entries
  and structs. Written little-endian; read in either byte order. A
  frame's length is known from its first 16 bytes, so a message the
  subset can't decode (another type, an unsupported signature, a header
  field of the wrong type, a missing required field) is skipped whole.
  A frame over `MAX_FRAME` (1 MiB; the subset's messages are a few KiB)
  is read and discarded in bounded chunks, never buffered, as messages
  are decoded before any sender check; one over `MAX_MESSAGE` (128 MiB,
  the spec's cap) ends the connection. Decoding returns an error, never
  panics, and the reader thread ending any way (a read error, a panic)
  fails the calls waiting and reports the connection closed.
- **Calls and signals**: `Conn::call` waits for the reply matching its
  serial; signals and calls go to the callback given to `Conn::open`,
  on the reader thread. A signal is passed on only from the bus driver
  (`org.freedesktop.DBus`) or the one sender `Conn::accept_from`
  names: any peer can send us a signal.

Rules and rejected options:
[decisions](decisions.md#notifications-over-our-own-d-bus-client).
