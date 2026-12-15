# devsandboxes web dashboard

A page listing every sandbox and instance, live, with Start / Stop /
Rebuild, and a terminal in a running instance (Shell, or zidane's TUI)
that keeps running when the tab closes; on this machine, or a phone on
the same network. Standalone pnpm project (Node >= 22.18), not part
of the Cargo workspace. How it works: `docs/architecture/web/overview.md`.

```sh
pnpm i
pnpm build      # the page, into dist/
pnpm start      # serve it on port 7690 (--port N); open the printed link, or scan the QR
pnpm dev        # the same, with the page served by Vite (hot reload)
pnpm check      # tsc
pnpm test       # vitest
```

The server uses `DEVSANDBOX_BINARY`, else the `devsandbox` on `PATH`; the
npm package's wrapper (`node_modules/.bin/devsandbox`) is fine, it is
resolved to the native binary. It needs a devsandbox daemon 0.10.0 or
later. Start it from a normal shell: verbs and terminals run with its
environment (`PATH`, `HOME`, `SSH_AUTH_SOCK`, …), as they would from your
terminal.

Each terminal has its own URL (`/t/<instance>/<session>`), so back,
reload and bookmarks work. A picker in the header lists the open
terminals by instance, with "+ Shell" and "+ zidane" for another
session; on a terminal, the back arrow by the logo goes back to the
dashboard. A terminal is a helper session in the container: closing its
tab leaves it running, and the instance's card lists every session
running there, with Open and End; "End" in a terminal's header stops it.
The tabs come back on reload. On a phone, a key bar under the
terminal gives the keys its keyboard lacks (esc, tab, ctrl, arrows, page
up and down; ctrl applies to the next key typed), the terminal stays
above the on-screen keyboard, and a drag or flick scrolls as a mouse
wheel would: the shell's scrollback, or the program running in it. `pnpm i` restores the exec bit
on `node-pty`'s helper (`scripts/node-pty-helper.ts`); a spawn failing
with `posix_spawnp failed` means that didn't run.

The printed link carries a token that is new on each start; it sets a
cookie, after which `http://127.0.0.1:7690/` works in that browser until
the server restarts.

For a phone on the same network, scan the QR code `pnpm start` prints: a
one-time pairing link (one use, 10 minutes). Press Enter in that terminal
for a new one, or use "Pair a phone" in the dashboard. The server is
plain HTTP on every interface: use it on a network you trust, since
anyone who can watch the traffic can take the session, terminals
included.

## Layout

- `server/`: the Node server. `main.ts` (flags, wiring), `daemon.ts`
  (watches every config root, the daemon version check), `jobs.ts` (verbs
  and their output), `http.ts` (routes), `terminal.ts` (the terminal
  WebSocket and its PTY), `sessions.ts` (each instance's running sessions), `security.ts` (token, host and origin checks),
  `network.ts` (this machine's addresses), `pairing.ts` (one-time codes),
  `qr.ts` (the terminal QR), `assets.ts` (serves `dist/`), `binary.ts`,
  `fake.ts` (the tests' `Api`).
- `shared/`: what both sides use. `wire.ts` (the server-to-page types),
  `status.ts` (an instance's label and the verbs it offers),
  `session.ts` (helper session ids).
- `src/`: the page (Preact). `view.ts` groups the state by config root and
  sandbox; `App.tsx` renders the route (`router.ts`); `tabs.ts` (the open
  terminal tabs), `SessionPicker.tsx` (them, in the header), `terminals.ts` and `live.ts` (each tab's
  xterm.js and WebSocket, kept across routes), `Terminal.tsx` (the
  terminal route); `PairPhone.tsx` (the pairing QR).
- `scripts/node-pty-helper.ts`: the `postinstall` fix for `node-pty`.
