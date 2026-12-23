# Notification actions: answering a request from its popup

A permission request's desktop popup carries its answer: Approve once,
Deny, and Open Inbox. Open Inbox is also what clicking the popup does: it
opens the dashboard on the request in a terminal. Best effort, Linux
only: where there is no session bus, no notification server or no
`actions` capability, the popup stays as it is today.

```
devsandboxes asks for github · git.push
on nemikolh/devsandboxes, for refs/tags/v0.14.0
Answer it in devsandbox's Inbox
[ Approve once ]  [ Deny ]          (click: Open Inbox)
```

Today's popups: [broker](../../architecture/credentials/broker.md),
*Popup* (`Service::raise`, `exchange::login_popup`,
`desktop::notify_desktop` in `src/devsbd/desktop.rs`).

## Decisions

Taken with the user (2026-12-23) or by the orchestrator from the data
below. The orchestrator's are marked (o).

- **Delivery: the notification spec over the session bus, through our
  own minimal D-Bus client.** An exploration measured the options:
  - `zbus` 6 removed its blocking API (its CHANGELOG, 6.0.0) and needs
    an async runtime (`zruntime`, its own helper thread) in a daemon
    built on std threads: +16 crates, +2 MB. `zbus` 5's blocking API
    is +43 crates and +3 MB, on a major version no longer developed.
  - Shelling out (`gdbus`, `dbus-send`) can't receive the signals:
    GNOME Shell sends `ActionInvoked` only to the connection that called
    `Notify` (`notificationDaemon.js`, `emitSignalToDestination`), so
    a short-lived child never sees them.
  - `notify-send --action` (libnotify ≥ 0.7.10; Ubuntu 22.04 ships
    0.7.9) keeps one child per popup and can't close a popup whose
    request was answered elsewhere.
  - The subset we need is small and fixed: `Hello`, `AddMatch`,
    `GetNameOwner`, `GetCapabilities`, `Notify`,
    `CloseNotification`, and the `ActionInvoked`, `NotificationClosed`
    and `NameOwnerChanged` signals. That is about 500 lines plus tests,
    no new dependency, and nothing for musl, macOS or Windows (the code
    is `cfg(target_os = "linux")`). The tree already hand-rolls HTTP and
    WebSockets.
- **Approve answers `once`** (user): never `instance` or `always`
  from a popup.
- **Deny from a popup denies only this request** (user): a new
  `Answer::DenyOnce`, not remembered, no late grant. The CLI's and the
  Inbox's `deny` stay kept for the instance. A sandbox that retries
  after a popup deny asks again; the popups' `RateLimit` bounds that.
  (o) `DenyOnce` is the daemon's own: `Answer::parse` doesn't accept
  it, so no wire, CLI or dashboard change.
- **Login popups get Approve only when they name an account** (user
  asked for Approve and for the reasons against; (o) settled the rule).
  The reasons against:
  1. Account planting. In a device-flow login, whoever enters the code
     picks the account, so a compromised sandbox can finish a login with
     an attacker's account. One click would then make it the account
     every instance of the profile uses
     ([Login requests](../../architecture/credentials/decisions.md#login-requests):
     "by a person").
  2. Clipping. GNOME's collapsed banner shows the title and one body
     line, so the account or "replaces a pasted token, expires …" can be
     cut off.
  3. A login that names no account (every `mcp:` login) would be
     approved blind.
  4. A login popup the user didn't expect is the attack's signature, and
     a button invites the reflex.

  For it: the user usually just started the login and is waiting on
  this popup, and switching to the Inbox is the friction we're removing.
  So: Approve once only when the account is named; the account moves
  into the title ("web-1 logs in claude as me@example.com"), where
  clipping can't hide it; the body's first line says what the login
  writes or replaces. No account: Deny only, plus the Open Inbox click.
  Deny on a login is the login's `deny`, never kept anyway.
- **Clicking the popup opens the Inbox** (user: try it, revisit later):
  the spec's `default` action, labelled "Open Inbox". Most servers
  invoke it on a body click (GNOME, KDE, mako, swaync; xfce4-notifyd
  draws it as a button instead), so it always gets a real label. GNOME
  shows at most 3 buttons (`MAX_NOTIFICATION_BUTTONS`), and
  `default` takes no button there.
- (o) **Scope**: actions only on permission and login requests. Pairing
  popups stay plain (the typed code is the check), and so do guard
  asks, claim versions, helper `notify` records and fleet. Only the
  daemon's broker popups go through the bus. `notify_desktop` and its
  other callers keep `notify-send`: CLI-process callers would hold a
  bus connection for nothing, and there's no reason to change their
  delivery.
- (o) **Lifecycle**: a popup is closed (`CloseNotification`) when its
  request stops being pending (answered anywhere, expired, drained) and
  when the daemon exits, so no dead buttons linger. After a reconnect
  (the bus or the server restarted) the old popups are dead, since GNOME
  sends their signals to our old unique name: close them and re-show
  the ones still pending. A daemon restart doesn't re-show popups for
  requests loaded from `asks.json`.
- (o) **Markup**: when the server advertises `body-markup` (GNOME
  does), the body's `&`, `<`, `>` are escaped.
- (o) **macOS**: no buttons. `osascript` can't; the popup stays as
  it is.

## Step 1: a session-bus notifier for the broker's popups

A minimal D-Bus client, and a daemon-side notifier that shows the
broker's permission and login popups through `Notify` when it can.
No actions yet. The popup text doesn't change.

- **`src/dbus/`** (new, `#[cfg(target_os = "linux")]`, declared in
  `src/main.rs`): the wire format (`wire.rs`: marshal and unmarshal
  little-endian, read big-endian too; header fields; the signatures the
  calls above need: `s u i y b g o as a{sv} v` and the `(us)`, `(uu)`,
  `(sss)`, `(ss)` bodies; skip any other message by its length; a
  message size cap per the spec). The connection (`mod.rs`): address
  from `DBUS_SESSION_BUS_ADDRESS` (first `unix:path=` or
  `unix:abstract=`, `%xx` unescaped), else `$XDG_RUNTIME_DIR/bus`;
  SASL `EXTERNAL` with the hex uid, no fd passing; `Hello`; calls with
  a reply timeout; signals accepted only from the expected sender's
  unique name.
- **`src/notifier.rs`** (new): a thread owning the connection. Callers
  only send it commands over a channel and never block:
  `show(key, Popup { title, body, level, actions })` and `close(key)`,
  where key is the request id. It connects lazily, calls
  `GetNameOwner` then `GetCapabilities`, and matches the server's
  signals plus `NameOwnerChanged` for
  `org.freedesktop.Notifications`. It keeps key → notification id. A
  write error or a server owner change means reconnect: old popups
  closed, still-wanted ones re-shown. No bus or no server: fall back to
  `devsbd::desktop::notify_desktop` (today's `notify-send`). Nothing
  outstanding means no periodic wakeups: block on the command channel,
  or read signals on a reader thread over `UnixStream::try_clone`.
  `Notify` uses `app_name` `devsandbox`, the `urgency` hint from
  `Level` (mapped as `desktop_argv` maps it), and `expire_timeout`
  -1. It escapes the body when `body-markup` is advertised. This step
  passes no actions, but the API carries them and an action callback
  (`on_action(key, action)`, set at construction) so step 2 only wires
  them.
- **Broker wiring**: `Service`'s `notify` (`src/broker/serve.rs`,
  `type Notify`, the default closure in `Service::new`, `raise`, the
  login popup in `exchange`) becomes a value the daemon sets
  (`Service::from_host` or a `with_…` setter, from `daemon::run`
  near `Service::from_host`, `src/serve/daemon.rs`). Tests keep a
  recording fake (`with_notify` in `src/broker/serve/tests.rs` takes
  the key now). The `"credentials"` notices (`notice_login` and the
  expiry notice) stay plain popups through the same path, with no key.
  Non-Linux keeps `notify_desktop`.
- **Tests**:
  - golden byte vectors for the encoder (a `Hello` and a `Notify`
    with an empty and a non-empty `a{sv}`);
  - a fake bus over `UnixStream::pair()` driving SASL, `Hello`,
    replies, an injected `ActionInvoked`, one forged from the wrong
    sender (ignored), unknown messages (skipped), and a server that
    dies (reconnect);
  - the notifier's fallback when there's no bus;
  - the markup escape;
  - a real-bus test, `#[ignore = "needs dbus-daemon; run with
    --ignored"]`: it starts `dbus-daemon --session`, plays the
    notification server with our own client (`RequestName`, answer
    `Notify`, emit `ActionInvoked` to the caller), and checks the
    round trip. CI doesn't run it (changing CI needs the user); the
    orchestrator runs it locally.
- **Docs**:
  - new `docs/architecture/daemon/notifications.md` (the notifier,
    the client's subset, fallback, lifecycle), linked from
    `docs/README.md`'s map;
  - `credentials/broker.md` *Popup* names the notifier;
  - `daemon/decisions.md` gets "Notifications over our own D-Bus
    client" (why, rejected: zbus 5/6, `gdbus`/`dbus-send`,
    `notify-send --action`);
  - `daemon/platform-support.md`, if it lists per-OS popups.

## Step 2: Approve and Deny from the popup

- **`Answer::DenyOnce`** (`src/broker/asks.rs`): `marker`
  `deny-once`, `allows` false, left out of `Answer::parse`.
  `remember` keeps nothing for it and `decide` adds no late grant.
  Its refusal names no `access revoke` (a sibling of `asks::denied`).
  Follow every exhaustive `match` the compiler flags
  (`commands::access` decided lines, the Inbox ask thread's closing
  answer). On a login request it acts as `deny`.
- **Buttons**:
  - permission requests, scope and presence (`request_popup`):
    `once` "Approve once", `deny` "Deny";
  - login requests (`exchange::login_popup`): "Deny" always, "Approve
    once" only with an account. With an account the title is
    "`<instance>` logs in `<credential>` as `<account>`" and the body
    opens with `tokens::login_writes`' words. Without one it stays
    "`<instance>` logs in `<credential>`" over "`<kind>` login
    (`<writes>`)". Then the Inbox line.
- **Answering**: the notifier's `on_action(id, action)` →
  `Registry::decide(id, Once | DenyOnce, None)`, the path
  `access.decide` takes, so the Inbox thread closes on its next sync.
  Nothing pending: nothing happens. Each click is a `serve.log` line
  naming the request and the answer. An unknown action key is ignored.
- **Closing**: the registry's change hook (`Registry::on_change`, set
  in `src/serve/daemon.rs` for the Inbox sync) also hands the notifier
  the pending ids, and it closes the popups whose request is gone. The
  daemon's exit closes every outstanding popup.
- **Tests**:
  - `DenyOnce`: nothing remembered, joiners refused, no late grant;
  - the button sets per request kind, and the login rule (an
    account-less login has no Approve);
  - a fake notifier's action answering a held call (allowed, refused);
  - a popup closed when its request is answered from the API;
  - escaping in the new title.
- **Docs**:
  - `credentials/broker.md` (*Popup*, *Who answers*: the popup is a
    client of `decide`);
  - `daemon/notifications.md`;
  - `credentials/decisions.md` gets "Answering from a popup": once
    only, deny-once, the login rule with its four reasons, and as
    rejected: `instance`/`always` buttons, a kept deny, Approve on an
    account-less login;
  - `docs/reference/api.md` only if a wire shape changed (it
    shouldn't).

## Step 3: Open Inbox

- **The dashboard on a request**: a hidden top-level flag (`hide =
  true`, like `--in-process`), `--open-request <R-…>`, read on the
  no-subcommand path in `src/main.rs`. The dashboard starts on the
  Inbox's ask thread keyed by that id, or, gone, on the oldest pending
  one, as `:access` does (`App::open_oldest_access`,
  `App::open_inbox_thread` in `src/tui/app/access.rs`). It's
  internal, so it stays out of `skills/devsandbox-cli/SKILL.md`, as
  `--in-process` does. Check what `App::new(dir)` uses `dir` for, to
  pick the `-C` the daemon passes.
- **The terminal**: the first that exists of `xdg-terminal-exec`,
  `$TERMINAL -e`, `x-terminal-emulator -e`, `ptyxis --`,
  `gnome-terminal --`, `konsole -e`, `kitty`, `alacritty -e`,
  `wezterm start --`, running `<current exe> -C <dir> --open-request
  <id>`. The display env comes from `open::display_env` (made
  reachable). Spawned detached, stdio null, reaped on its own thread,
  as `notify_desktop` does. The argv choice is a pure function with
  tests.
- **Actions**: `default` "Open Inbox" added to both kinds' popups only
  when a terminal was found (probed once and cached). The notifier
  routes `default` to the launcher, not to `decide`.
- **Docs**: `daemon/notifications.md`,
  `dashboard/tabs-and-actions.md` (*Permission requests*: opened from
  a popup), `credentials/decisions.md`'s entry (the click opens the
  Inbox; to revisit).

## Close

Verify the living docs against the code. Drop the *In progress* line
from `docs/status.md` and add limitations, each verified:
- macOS popups have no buttons;
- a click on a popup raised before a daemon restart is lost;
- Open Inbox needs one of the listed terminals;
- the real-bus test isn't run on CI.

Delete this plan.
