# Notification actions: answering a request from its popup

Status: explored, not agreed. Builds on the broker's popups as they are
([broker](../../architecture/credentials/broker.md), *Popup*:
`Service::raise`, `exchange::login_popup`, `desktop::notify_desktop`).

Today a permission request's popup says who asks for what and "Answer it
in devsandbox's Inbox"; answering means switching to the dashboard or a
terminal. The idea: the popup carries the answer.

```
devsandboxes asks for github · git.push
on nemikolh/devsandboxes, for refs/tags/v0.14.0
Answer it in devsandbox's Inbox
[ Approve once ]  [ Deny ]  [ Open Inbox ]
```

Clicking the body does what Open Inbox does. Best effort: where the
notifier has no actions (macOS, an old libnotify, a server without the
`actions` capability) the popup stays as it is today, its last line still
pointing at the Inbox.

## Which popups, which buttons

- **Permission request**: `Approve once` (`once`), `Deny` (`deny`),
  `Open Inbox`. Not `instance` nor `always`: a lasting grant deserves the
  Inbox's full view (method, route, held calls), and a reflex click on
  text a sandbox partly words (repo, target) should cost one call at
  most. `deny` is kept for the instance (`asks::remember`, `Kind::Deny`)
  as from the CLI: open question below.
- **Login request**: `Open Inbox` only, at first. A login decides whose
  account every instance of the profile uses
  ([Login requests](../../architecture/credentials/decisions.md#login-requests)).
- **Web pairing**: `Open Inbox` only. The typed code is the check; a
  button would bypass it.
- Git guard asks, claim versions, helper `notify` records, fleet: none at
  first. Their popups keep today's shape.

## Delivery on Linux

Two ways, to decide:

- **A. `notify-send` actions.** `--action=once=Approve once
  --action=deny=Deny --action=inbox=Open Inbox --action=default=…`: the
  child prints the chosen action's name and exits when the popup closes.
  The daemon keeps the child and reads its stdout on the reaper thread
  `notify_desktop` already spawns. Needs libnotify 0.7.10 or later (its
  NEWS: "notify-send: Add support for notification actions and
  responses"); Ubuntu 22.04 ships 0.7.9, so the daemon probes
  `notify-send --help` once for `--action`. It can't close the popup
  when the request is answered elsewhere or expires: killing the child
  leaves a popup whose buttons do nothing. GNOME keeps popups in its
  tray, so children live until dismissed; the rate limit bounds them,
  and a request's end kills its child.
- **B. The notification spec over the session bus.** The daemon talks to
  `org.freedesktop.Notifications` itself: `GetCapabilities` says whether
  `actions` work, `Notify` returns an id, `ActionInvoked` and
  `NotificationClosed` arrive as signals matched on the server's unique
  name, and `CloseNotification(id)` withdraws a popup once its request is
  answered anywhere or expires. One connection, no children, a clean
  lifecycle. Costs a D-Bus client dependency (`zbus`, not in the manifest
  today; its blocking API keeps the daemon's threads model) and a
  connection kept alive across bus restarts. `DBUS_SESSION_BUS_ADDRESS`
  must reach the daemon the way `open::display_env` recovers the display
  (`systemctl --user show-environment`).

Lean: B, since closing stale popups is what makes buttons trustworthy.
A is the smaller first cut if a dependency isn't wanted.

## Answering

A button's answer goes through `asks::Registry::decide`, the path
`access.decide` takes, so the Inbox's ask thread closes on its next sync
as for any answer. The daemon only answers a request it raised, by the id
it kept for that popup. An answer that finds nothing pending (answered
elsewhere, expired) does nothing.

## Open Inbox

Opens a terminal running the dashboard on that request's thread:

- The dashboard needs a way to start on a thread: a hidden flag that
  runs what `:access` runs (`App::open_inbox_thread`) for one id. A
  visible flag is a CLI change (`skills/devsandbox-cli/SKILL.md`).
- The terminal: `xdg-terminal-exec` (the proposed Default Terminal
  Execution spec, shipped by recent Ubuntu and GNOME), then `$TERMINAL`,
  then `x-terminal-emulator` (Debian's alternative), then known ones
  (`ptyxis --`, `gnome-terminal --`, `konsole -e`, `kitty`,
  `alacritty -e`, `wezterm start --`). None found: no Open Inbox button,
  no body click.
- The launch needs the display env, as `open::display_env` recovers it
  for a daemon started outside the graphical session.
- Later, once the web dashboard has an Inbox, opening its URL with
  `xdg-open` is an alternative that also works from a phone.

## macOS

`osascript`'s `display notification` has no buttons, so macOS keeps
today's popup. `terminal-notifier` or `alerter` when installed, or a
bundled, signed helper app, would add them: out of scope here.

## Security

- Any host process on the session bus can already run `devsandbox access
  approve`; the bus adds no principal. A sandbox with a session-socket
  bind (`binds::session_sockets`, a host-class warning) can reach the
  host already. Signals are matched on the notification server's unique
  name (B), as libnotify's proxy does (A), so a bus peer can't forge a
  click.
- Approve answers `once`: the least grant, one call.
- The title is host-known (instance, credential, scope); the body's repo,
  target and account come from the request, escaped by
  `open::printable`: the same text the Inbox shows.
- The rate limit stays as it is.

## Rollout

1. Linux delivery with the capability check; permission requests get
   Approve once and Deny; popups close when their request ends.
2. Open Inbox and the body click: the dashboard starting on a thread,
   the terminal launcher.
3. Login and pairing popups get Open Inbox.

Each step updates `credentials/broker.md` (*Popup*),
`helper/bridges.md` (notifications) and `status.md`; the rules land in
`credentials/decisions.md`.

## Open questions

- A or B.
- `Deny` from a popup: kept for the instance, as the CLI's, or once?
- Login popups: ever an Approve button, for a login that only adds a
  profile secret?
- Should a click on the body open the Inbox, or do nothing so a stray
  click can't pull a terminal over the user's work?
