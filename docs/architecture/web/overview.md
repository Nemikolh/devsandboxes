# Web dashboard

A browser page, on this machine or a phone on its local network, that
lists every config root's sandboxes and instances, live, starts, stops or
rebuilds an instance, and opens a terminal in a running one (a login
shell, or zidane's TUI). Read this before changing `web/`, or a daemon
method or notification it uses. Its rules, with why and what was
rejected: [decisions](decisions.md). The daemon's paired devices and
pairing requests: [devices](devices.md). `devsandbox serve-web`, the
Rust port of this server (its transport, the embedded page, the door,
the state stream, actions, sessions and terminals), which the daemon runs
as its child (`devsandbox web start`, or `s` in the dashboard's Devices
tab: [tabs and actions](../dashboard/tabs-and-actions.md)):
[server](server.md).

Code: `web/server/main.ts` (flags, binary, the printed addresses and QR,
wiring), `web/server/daemon.ts` (`Watcher`, `merge`, `using`),
`web/server/jobs.ts` (`Jobs`, `Busy`), `web/server/http.ts` (`app`,
`parseAction`, `retryAfter`, `MAX_WAITS_PER_ADDRESS`),
`web/server/devices.ts` (`Devices`, `deviceName`, `TooManyVerifies`,
`MAX_VERIFIES_PER_ADDRESS`, `MAX_CACHED`),
`web/server/security.ts` (`hostAllowed`, `sameOrigin`, `clientAddress`, `deviceCookie`,
`pairCookie`, `parsePairCookie`), `web/server/network.ts` (`ownAddresses`,
`lanAddress`),
`web/server/qr.ts` (`terminalQr`), `web/server/terminal.ts` (`terminals`, `execArgs`,
`parseTerminal`, `parseMessage`), `web/server/sessions.ts` (`Sessions`,
`running`, `programOf`), `web/server/assets.ts` (`assets`, `isAsset`),
`web/server/binary.ts` (`findBinary`), `web/shared/wire.ts` (`State`,
`Job`, `JobOutput`, `SessionInfo`, `ActionRequest`, `TerminalMessage`,
`EndSessionRequest`, `Me`, `Unpaired`, `PairOpened`, `PairWaited`,
`PairBusy`, `Address`), `web/shared/status.ts` (`status`, `actions`,
`terminalReady`), `web/shared/session.ts` (`SESSION_ID`,
`mintSessionId`), `web/src/view.ts` (`group`, `usage`, `rootLabel`, `plain`),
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
`formatCode`), `web/src/Pairing.tsx`, `web/src/PairPhone.tsx`, `web/src/App.tsx`,
`web/scripts/node-pty-helper.ts`.

## Shape

A standalone pnpm project, not part of the Cargo workspace. A Node server
(`pnpm start`) is the daemon's client, through the npm package
(`npm/devsandboxes`, linked, not installed from the registry); the page
(Preact, built by Vite) talks only to that server. The browser never
reaches the daemon's socket.

- **Routes.** The page routes by its URL (`router.ts`, the History API):
  `/` the dashboard, `/activity` its Activity pane on a narrow screen
  (a wide one shows it beside the sandboxes, and replaces the URL with
  `/`), `/t/<instance>/<session>` a terminal; anything else is the
  dashboard. Only the route's view is in the page. Links are `<a href>`
  (`Link`), so back, reload, a new browser tab and a bookmark work. The
  server answers any path but a missing file under `/assets/` with the
  page (`assets`, `isAsset`): an instance name can hold a dot, so a
  route can look like a file.
- **Listing.** `Watcher` holds one daemon connection: `subscribe`
  (`instances`, `roots`, `web`), `roots.list`, then `instances.watch` on every
  root without an `error`; `roots.changed` lists again, watching new roots
  and unwatching gone ones. It keeps each root's latest
  `instances.snapshot`. `merge` gives one row per instance name across
  the snapshots, a row without `root` taking the watched root's. When the
  connection closes (the daemon's idle exit, handoff, shutdown) it
  reconnects with a growing delay and watches again.
- **Actions.** `POST /api/actions {verb, instance}` with `verb` one of
  `start`, `stop`, `rebuild`. The server finds the row and refuses a verb
  `actions` doesn't offer for its state (409), or an instance with a
  verb still running (`Busy`, 409). `Jobs` opens a connection per verb,
  so every `output` and `progress` on it is that verb's, and sends the
  row's `root` and the server's own environment as `env` (the daemon runs
  a verb with the request's env as its whole environment,
  [verbs](../daemon/verbs.md)). `rebuild` goes with `force: true`: the
  button recreates the container even without config drift. A verb runs
  to its end whether or not a page watches it. The last 50 jobs and up to
  256 KiB of output each are kept in memory.
- **Push.** `GET /api/events` is a Server-Sent Events stream: the whole
  `State` (`event: state`) at once, then on every watcher, job or
  sessions change,
  coalesced per tick; each job's output so far, then each new chunk
  (`event: output`).
- **The daemon's version.** Every connection goes through
  `requireDaemon`: a daemon older than `MIN_DAEMON_VERSION` (0.10.0, the
  first with `roots.list` and the `roots` topic) is hung up on with an
  error naming both versions, which the page shows as the daemon's state.
  A newer `devsandbox` binary takes such a daemon over by the version
  handoff ([role](../daemon/role.md)).
- **The binary.** `findBinary` takes `DEVSANDBOX_BINARY`, else the
  `devsandbox` on `PATH`. The npm package's wrapper (`bin/devsandbox.js`,
  what `npm i -g devsandboxes` and `node_modules/.bin` hold) is resolved
  to its platform package's native binary: the wrapper reads
  `DEVSANDBOX_BINARY` itself, so handed a wrapper it would launch
  wrappers. The wrapper refuses such a value too.

## Terminals

`/api/terminal` is a WebSocket: `terminals` handles the server's
`upgrade` and leaves any other path to whoever else listens (Vite's hot
reload in `--dev`). It runs `devsandbox exec --session <id> -i -t --
<instance> env TERM=xterm-256color COLORTERM=truecolor <program>` on a PTY
here (`node-pty`, the server's env), as the dashboard's integrated
terminal runs `exec` ([terminal](../dashboard/terminal.md)), for an instance
`terminalReady` (running, no phase). `<program>` is `zidane`, or the login
shell `LOGIN_SHELL`, the same as `exec`'s own `SHELL_FALLBACK_CMD` (a test
reads the Rust constant). The `env` is there because the runtime's `exec`
gives the container `TERM=xterm` whatever the PTY here says: 8 colours, so
a prompt's 256-colour backgrounds and greys came out blank or white, while
xterm.js renders 256 colours and truecolor. The page sends `TerminalMessage`s (`input`,
`resize`) as JSON text frames; the server sends the PTY's output as text
frames, and closes with reason `exit <code>` when the program exits. The
page closing hangs `exec` up (SIGHUP).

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
  sessions, else `shell`. Closing a tab only detaches: the session runs
  on in the container, and a closed shown tab gives way to the next one,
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
- **The sessions in the container.** `Sessions` polls the daemon's
  `sessions.list` for each running instance every `SESSIONS_POLL_MS`
  (3 s, and at once after an End) and puts the running ones in `State`'s
  `sessions`, so a card lists every session there, including those other
  browsers or the CLI started, not only this browser's tabs: a count,
  then each with its program (`programOf`: `shell` or `zidane` when the
  argv is the page's own, else its command's first word), when it
  started, Open (a page-started one) and End. Which browser has a
  session open isn't shown. `session ls`'s attached column isn't shown: a client a
  runtime left behind stays attached until the next attach displaces it.
  An instance whose listing fails keeps its last sessions.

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

`node-pty` 1.1.0's prebuilt `spawn-helper` ships without its exec bit;
`web/`'s `postinstall` (`scripts/node-pty-helper.ts`) restores it, else
every spawn fails with `posix_spawnp failed`. Linux has no prebuilt
binary: `pnpm-workspace.yaml` lets `node-pty` build from source.

## The door

The daemon's socket acts as the user on every sandbox
([role](../daemon/role.md)), and a terminal is a shell in any of them,
so the API lets in only a browser that is one of the daemon's paired
devices ([devices](devices.md)):

- It listens on every interface, in plain HTTP
  ([why](decisions.md#local-network-in-plain-http)), and prints
  `http://127.0.0.1:<port>/` for this machine, `http://<lanAddress>:<port>/`
  for the network and a QR code of the latter (`terminalQr`, two module
  rows per line in explicit black and white), again on each Enter when
  its stdin is a terminal. `lanAddress` is the first private IPv4 of a
  non-internal interface, else the first IPv4. No address carries a
  secret. The dashboard's "Pair a phone" shows the same QR code as an
  SVG, from `GET /api/address` (`Address`).
- **The device cookie.** `devsandbox_web` holds a device's token
  (`deviceCookie`: `HttpOnly`, `SameSite=Strict`, `Path=/`, a 400-day
  `Max-Age`, the longest browsers keep). The page and its assets need no
  cookie; under `/api/`, every route but the door's needs one that
  `webDevices.verify` maps to a device (401 otherwise). Anyone on the
  network can send a cookie, so only one shaped like a device token (64
  lowercase hex) reaches the daemon, any other being unpaired at once;
  one address has at most `MAX_VERIFIES_PER_ADDRESS` (4) verifies in
  flight (`TooManyVerifies`: 429 for the API, 503 for a terminal
  upgrade). `Devices` caches the tokens that verified, least recently
  used out past `MAX_CACHED` (1000), never those that didn't, so junk
  cookies push no device out. The cache holds until the `Watcher`'s
  connection, subscribed to topic `web`, relays `webDevices.changed`, or
  reconnects (it may have missed one). It tracks the event streams and
  terminals open under each token; on a change it verifies their tokens
  again and closes those whose device is gone (an event stream ends, a
  terminal closes with 1008). Each change counts a generation: a
  request verified before a change that starts its stream or terminal
  after it (`track` given an older generation) is verified again, so a
  revocation can't slip between the check and the tracking. A re-check
  the daemon can't answer is tried again every `RECHECK_MS` (5 s) while
  the stream or terminal stays open. A daemon that can't be reached
  answers 503, never 401: an unreachable daemon doesn't unpair anyone.
- **Cookies follow the host name, not the port.** A browser sends the
  device cookie to every port of the host name it was set on: another
  web server on this machine, reached by the same name on another port,
  receives it too. And a device reaching this server by another name or
  address (the laptop's IP changed, `localhost` after `127.0.0.1`) has
  no cookie there, and pairs again.
- **The door's routes.** `GET /api/me` answers `{device}` (`Me`), or 401
  `{paired: false, stale}` (`Unpaired`), `stale` when the browser sent a
  device cookie the daemon doesn't know. `POST /api/pair` opens a request
  (`webPairing.open`) named from the User-Agent (`deviceName`:
  `iPhone · Safari`, else `Browser`) from the socket's address, and
  answers its code and that name (`PairOpened`); the request's id and
  secret go only in the `devsandbox_pair` cookie (`pairCookie`:
  `HttpOnly`, `SameSite=Strict`, `Path=/api/pair`, 5 minutes). The
  daemon's `busy` is 429 with the seconds it names (`PairBusy`,
  `retryAfter`), `invalid` 400. `POST /api/pair/wait` waits on that
  request (`webPairing.wait`, up to 25 s) and answers its state
  (`PairWaited`); `approved` sets the device cookie and clears the pair
  cookie, the token never in a body; an ended request clears the pair
  cookie too. One address waits on at most `MAX_WAITS_PER_ADDRESS` (2)
  at once, 429 past it, so a page can't pin many daemon connections; a
  wait whose browser hangs up closes its daemon connection. The daemon
  answers each outcome once: a browser that hangs up just as `approved`
  comes back loses that token, its next wait gets `unknown`, and the page
  opens a new request, to approve again.
- **The pairing page.** The page asks `/api/me` first: a device gets the
  dashboard, any other browser `Pairing`, which runs `pair`: it opens a
  request, shows its code large (`formatCode`: `482 913`) with the
  device's name and how to approve it (the dashboard's `:pair`, or
  `devsandbox web approve <code>`),
  and waits again until the request ends. Leaving the page aborts the
  wait in flight and the loop.
  `approved` loads the dashboard; `denied` says so, with "Try again";
  `expired` or `unknown` (a restarted daemon keeps no requests) opens a
  new one; a 429 waits as long as it says. A stale cookie shows that
  this browser isn't paired with this address. The dashboard asks `/api/me` again whenever its
  event stream fails, so a revoked device lands back on the pairing
  page.
- A `Host` that is neither a loopback name (`127.0.0.1`, `localhost`,
  `[::1]`) nor one of this machine's own addresses (`ownAddresses`, read
  again at most every 5 s) is refused (421), so a DNS name rebound to
  one of them gets nothing.
- Writes (`POST /api/actions`, `POST /api/sessions/end`, `POST /api/pair`,
  `POST /api/pair/wait`) and the terminal's WebSocket upgrade need
  `Origin` to be exactly the server's own, `http://<Host>`: `SameSite`
  doesn't stop another local site, every localhost port being one site,
  and browsers let any page open a WebSocket to 127.0.0.1. A refused
  upgrade answers its HTTP status and starts nothing.

Approving happens only on this machine, never from a browser
([why](decisions.md#devices-paired-by-a-typed-code)).

`serve-web` ports this door as it is here ([server](server.md#the-door)).


`--dev` serves the page through Vite's middleware (hot reload), which
only the `Host` check guards: no cookie is asked for, so any device on
the network, paired or not, can read what Vite serves (the dev sources,
and `/@fs` paths within what Vite's `server.fs` allows) and open its
hot-reload socket. The API stays
behind the device cookie.
