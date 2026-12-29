# Web dashboard

A browser page, on this machine, a phone on its local network or one of
the user's tailnet devices, that
lists every config root's sandboxes and instances, live, starts, stops or
rebuilds an instance, and opens a terminal in a running one (a login
shell, or zidane's TUI). Read this before changing `web/`, or what the
page expects of its server. Its rules, with why and what was rejected:
[decisions](decisions.md). `devsandbox serve-web`, which serves the page
and its API, the daemon running it as its child (`devsandbox web
start`, or `s` in the dashboard's Web UI tab:
[tabs and actions](../dashboard/tabs-and-actions.md)):
[server](server.md). The daemon's paired devices and pairing requests:
[devices](devices.md). Building and the page's dev loop:
[development](../../development.md#the-web-dashboard).

Code: `web/shared/wire.ts` (`State`, `Job`, `JobOutput`, `SessionInfo`,
`ActionRequest`, `TerminalMessage`, `EndSessionRequest`, `Me`,
`Unpaired`, `PairOpened`, `PairWaited`, `PairBusy`, `Address`),
`web/shared/status.ts` (`status`, `actions`, `terminalReady`),
`web/shared/session.ts` (`SESSION_ID`, `mintSessionId`),
`web/src/view.ts` (`group`, `usage`, `rootLabel`, `plain`),
`web/src/router.ts` (`parseRoute`, `routePath`, `navigate`, `useRoute`,
`Link`), `web/src/tabs.ts` (`loadTabs`, `openTab`, `tabFor`, `closeTab`,
`replaceSession`, `groups`), `web/src/terminals.ts` (`Terminals`, `Link`,
`linkTone`), `web/src/live.ts` (`LiveTerminal`),
`web/src/SessionPicker.tsx`, `web/src/Terminal.tsx` (`TerminalView`),
`web/src/touchScroll.ts` (`attachTouchScroll`,
`decayed`, `smoothedVelocity`), `web/src/scrollRoute.ts` (`scrollRoute`,
`scrollSteps`, `SPEED`), `web/src/KeyBar.tsx`, `web/src/keys.ts`
(`keySequence`, `withCtrl`, `BAR_KEYS`), `web/src/viewport.ts`
(`useVisibleBox`, `visibleBox`, `useMedia`), `web/src/pairing.ts` (`pair`,
`formatCode`), `web/src/Pairing.tsx`, `web/src/PairPhone.tsx`,
`web/src/App.tsx`, `web/vite.config.ts`.

## Shape

`web/` is a standalone pnpm project, not part of the Cargo workspace:
the page (Preact), built by Vite into `web/dist`, which
`scripts/build-web.sh` copies where `build.rs` embeds it
([server](server.md#the-page)). The page talks only to `serve-web`,
over `/api/`; the browser never reaches the daemon's socket. Its types
are `web/shared/wire.ts`, the instance rows the npm package's
`InstanceRow` (`npm/devsandboxes`, linked, not installed from the
registry). `pnpm dev` serves the page from Vite with hot reload on
localhost, `/api/` (the terminal WebSocket included) proxied to a
running `serve-web` with `Origin` rewritten to the target's, which the
server's write checks want (`web/vite.config.ts`).

- **Routes.** The page routes by its URL (`router.ts`, the History API):
  `/` the dashboard, `/activity` its Activity pane on a narrow screen
  (a wide one shows it beside the sandboxes, and replaces the URL with
  `/`), `/t/<instance>/<session>` a terminal; anything else is the
  dashboard. Only the route's view is in the page. Links are `<a href>`
  (`Link`), so back, reload, a new browser tab and a bookmark work. The
  server answers any path but a missing file under `/assets/` with the
  page: an instance name can hold a dot, so a route can look like a file.
- **Listing.** `GET /api/events` is a Server-Sent Events stream: the
  whole `State` (`event: state`, the daemon's connection, every root,
  one row per instance, the jobs and each instance's sessions) at once
  and after every change, and each job's output (`event: output`). The
  page groups rows by config root and sandbox (`group`), and shows each
  instance's status and the verbs it offers (`status`, `actions`). When
  the stream fails the page asks `/api/me` again, so a revoked device
  lands on the pairing page, and a stream the browser gave up on is
  opened again.
- **Actions.** `POST /api/actions {verb, instance}`, `verb` one of
  `start`, `stop`, `rebuild`, only those `actions` offers for the row's
  state; the server refuses the same verbs (409) and a second verb on an
  instance still running one. `rebuild` recreates the container even
  without config drift. A verb runs to its end whether or not a page
  watches it; the Activity pane lists the jobs and their output.

## Terminals

`/api/terminal` is a WebSocket to `devsandbox exec` on a PTY on the
host, in a helper session the page names, for an instance
`terminalReady` (running, no phase): the program is `shell` (`exec`'s
own login shell) or `zidane` ([server](server.md#terminals)). The page
sends `TerminalMessage`s (`input`, `resize`) as JSON text frames; the
server sends the PTY's output as text frames, and closes with reason
`exit <code>` when the program exits. The page closing hangs `exec` up.

Each terminal is a helper session the page names, minted as
`exec --session` takes them (`<unix secs:010>-<4 hex>`). `exec --session`
attaches to a live session with that id, else starts one
([in-container](../helper/in-container.md), *Sessions*).

- **Tabs.** Every open terminal is a tab (`Tab`: instance, program,
  session), the list kept in `localStorage` (`loadTabs`, `saveTabs`) so
  a reload reattaches each; which one shows is the route's. The header
  has a picker (`SessionPicker`) naming the shown terminal
  (`instance · tab`, its dot), or how many are open on the dashboard.
  It drops down a list under itself, as tall as the visible viewport
  leaves (above an on-screen keyboard; full width on a narrow screen):
  the dashboard, then each instance's tabs (`groups`, a program's repeat
  tabs numbered; a link and a close button each), with "+ Shell" and
  "+ zidane". An instance's new tab goes after its last one
  (`openTab`). On a terminal the header is a back arrow on the logo
  (the dashboard's link), the picker, "End" and, on a touch screen, the
  key bar's toggle (`TerminalActions`); the live chip shows only when
  something is wrong. The terminal takes the rest: a bar above it shows
  only while it connects or after it ended, with "Reconnect" or "Start
  again". On a touch screen, where a drag scrolls, the fit leaves 1px
  for xterm.js's scrollbar instead of 14 and the scrollbar is hidden,
  so the text reaches the edge. A card's Shell or zidane
  goes to that instance's tab for the program, else opens a new session
  (`tabFor`). A terminal route whose session isn't a tab yet (a bookmark,
  another browser's link) becomes one, its program from the instance's
  sessions, else `shell`. A row [on the host](../instances/lifecycle.md#terminals-from-elsewhere)
  has the same buttons while this browser may (`terminalReady`); else it
  says why not, with the command to run on the host when there is one
  (`noTerminal`, from the state's `hostTerminals`). Closing a tab only detaches: the session runs
  on, and a closed shown tab gives way to the next one,
  else the previous, else the dashboard (`closeTab`). An exited session
  doesn't restart under its id: "Start again" swaps a new one into the
  tab (`replaceSession`). "End" is
  `POST /api/sessions/end {instance, session}`, the daemon's
  `sessions.rm` in the instance's root, and closes the tab.
- **Terminals outlive their route.** `Terminals` holds one
  `LiveTerminal` (xterm.js and its WebSocket) per tab, outside the
  component tree; the terminal route's `TerminalView` attaches its
  element and detaches it on leaving, so switching tabs keeps the
  connection and the scrollback, and only the shown terminal is in the
  page ([why](decisions.md#terminals-outlive-their-route)). A
  `LiveTerminal` opens and connects on its first attach (xterm.js
  measures its cells then, so it needs a box), and skips a refit with
  no box, which would resize the program to one row. A tab's link (idle
  until first shown, connecting, open, ended) colours its dot
  (`linkTone`). Closing a tab disposes its terminal (`Terminals.retain`).
- **The sessions in the container.** `State`'s `sessions` lists each
  running instance's helper sessions, polled by the server, so a card
  lists every session there, including those other browsers or the CLI
  started, not only this browser's tabs: a count, then each with its
  program (`shell` or `zidane` when the argv is the page's own, else
  its command's first word), when it started, Open (a page-started one)
  and End. Which browser has a session open isn't shown.

### On a phone

- **Layout.** Each instance is a card (`Instance` in `App.tsx`) whose
  buttons wrap to the card's width, so nothing scrolls sideways. A
  running instance's card shows its CPU and memory (`usage`, from the
  snapshot's `cpu` and `mem`): CPU as a share of one core, capped at
  full; memory against its limit, a bar only when the runtime gives one
  (Apple container gives memory alone, with no limit). Below
  860px wide (`useMedia`), the Activity sidebar becomes its own route
  behind a "Sandboxes | Activity" switch with a count of running jobs,
  and "Pair a phone" opens as a bottom sheet. Hover styles apply only where `(hover: hover)` matches, so
  a tap leaves no stuck highlight.
- **Keys.** A phone's keyboard has no Esc, Tab, Ctrl or arrows, which a
  full-screen program like zidane's TUI needs. The key bar (`KeyBar`,
  only where `(pointer: coarse)` matches, shown by default, toggled by
  the keyboard button in the header)
  sends them: `keySequence` gives each key's bytes, arrows in the
  program's cursor-key mode (`term.modes.applicationCursorKeysMode`), and
  Ctrl is sticky, `withCtrl` turning the next typed character into its
  control character. A key goes through `term.input`, the same path as
  typing. Its buttons act on `pointerdown` with the default prevented, so
  xterm.js's input keeps focus and the keyboard stays up.
- **The keyboard covers the window.** It shrinks the visual viewport but
  not the layout one, so on a terminal the page follows `useVisibleBox`
  (the visual viewport's `offsetTop` and `height`) instead of filling the
  window; the `ResizeObserver` then refits the terminal above the
  keyboard.
- **Input.** xterm.js's input gets `autocorrect`, `autocapitalize` and
  `autocomplete` off and `spellcheck=false`, so iOS doesn't rewrite what
  is typed, and 16px text, below which iOS zooms the page on focus.
- **Scrolling.** xterm.js has next to no touch handling, so
  `attachTouchScroll` takes one-finger drags on the terminal (after
  `DRAG_THRESHOLD_PX`, so a tap still focuses it) and the flick after
  them (`decayed`, `smoothedVelocity`), and turns them into scroll
  distances. `LiveTerminal` sends each where a mouse wheel's goes in a
  desktop terminal (`scrollRoute`), in whole steps with the rest carried
  to the next move (`scrollSteps`), faster than the finger (`SPEED`: 2
  program steps, 1.5 scrollback lines per line dragged). A program that
  reads the mouse or runs on the alternate screen gets one line-mode
  wheel event per step on xterm.js's screen, at the finger's position, so
  xterm.js sends it one wheel report or arrow key each: given the
  finger's pixels instead, xterm.js damps deltas under 50px to 30% and
  sends one report per event, and zidane crawled. The shell gets
  `term.scrollLines`: as wheel events, xterm.js's scroll container (VS
  Code's scrollable element) moved erratically, at times the wrong way.
  The terminal's area is `touch-action: none`, so the browser neither
  pans nor zooms it.
- **The header on a phone.** With tabs open, the logo drops its name and
  the live chip its text, so the picker gets the width.

## The door

The daemon's socket acts as the user on every sandbox
([role](../daemon/role.md)), and a terminal is a shell in any of them,
so the API lets in only a browser that is one of the daemon's paired
devices ([devices](devices.md)); the server's checks, cookies and
routes: [server](server.md#the-door).

- **Where it is reached.** Reaches are toggles, any combination of
  them, at least one (`[web] reach`): `local`, `127.0.0.1`; `network`,
  the LAN address in plain HTTP; `tailscale`, HTTPS on the tailnet. The
  default is `tailscale` alone once its node has logged in, else `local`
  alone ([why](decisions.md#where-it-is-reached)). Each reach that is on
  is a listener of its own on one port (`network` never `0.0.0.0`,
  `tailscale` no TCP port at all), and a reach that is off opens nothing:
  `127.0.0.1` answers only with `local` on
  ([server](server.md#the-subcommand)). No address
  carries a secret. The dashboard's "Pair a phone" (`PairPhone`) shows a
  QR code of the network or tailnet address, as an SVG, from `GET
  /api/address` (`Address`); the TUI's Web UI tab shows the same one.
- **Its own tailnet node.** With `tailscale`, `serve-web` runs the
  Tailscale sidecar, a tailnet node of its own named `devsandbox-<machine>`,
  reached at `https://devsandbox-<machine>.<tailnet>.ts.net/`, whose
  connections reach it on a unix socket only the sidecar's process may
  connect to ([server](server.md#the-tailnet-node)). The node logs in
  once per machine, at a URL `web.status` shows in the `tailscale`
  choice's `why`, and reports its state to the daemon through
  `serve-web`'s stdout ([server](server.md#supervision)). The door's
  rules are by listener, never by a header: on `127.0.0.1` loopback
  names only; on the LAN address that address only; on the node's, its
  DNS name only, its `https://` origin, `Secure` cookies, and the client
  address and device name from the node; never signing anyone in by
  their Tailscale identity
  ([why](decisions.md#the-listener-decides-never-a-header)).
- **Cookies follow the host name, not the port.** A browser sends the
  device cookie to every port of the host name it was set on: another
  web server on this machine, reached by the same name on another port,
  receives it too. And a device reaching the server by another name or
  address (the laptop's IP changed, `localhost` after `127.0.0.1`) has
  no cookie there, and pairs again.
- **The pairing page.** The page asks `/api/me` first: a device gets the
  dashboard, any other browser `Pairing`, which runs `pair`: it opens a
  request (`POST /api/pair`), shows its code large (`formatCode`:
  `482 913`) with the device's name and how to approve it (the
  dashboard's `:pair`, or `devsandbox web approve <code>`), and waits
  (`POST /api/pair/wait`) again until the request ends. Leaving the page
  aborts the wait in flight and the loop. `approved` loads the
  dashboard; `denied` says so, with "Try again"; `expired` or `unknown`
  (a restarted daemon keeps no requests) opens a new one; a 429 waits as
  long as it says. A stale cookie (`Unpaired`'s `stale`) shows that this
  browser isn't paired with this address.

Approving happens only on this machine, never from a browser
([why](decisions.md#devices-paired-by-a-typed-code)).
