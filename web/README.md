# devsandboxes web dashboard

The web dashboard's page: every sandbox and instance, live, with Start /
Stop / Rebuild, and a terminal in a running instance (Shell, or zidane's
TUI) that keeps running when the tab closes; on this machine, or a phone
on the same network. Preact, built by Vite. A standalone pnpm project
(Node >= 22.18, pnpm as `packageManager` pins it), not part of the Cargo
workspace.

`devsandbox serve-web` serves it: `scripts/build-web.sh` builds `dist/`
and copies it where `build.rs` embeds it in the binary, and the daemon
runs the server (`devsandbox web start`). How it works:
`docs/architecture/web/overview.md` (the page) and
`docs/architecture/web/server.md` (the server, its door and cookies).
Building, running a dev build and pairing a browser with it:
`docs/development.md`.

```sh
pnpm i
pnpm build      # the page, into dist/
pnpm dev        # Vite on localhost with hot reload, /api proxied to serve-web
                # (DEVSANDBOX_WEB_URL, default http://127.0.0.1:7690)
pnpm check      # tsc
pnpm test       # vitest
```

## Layout

- `src/`: the page. `view.ts` groups the state by config root and
  sandbox; `App.tsx` renders the route (`router.ts`); `tabs.ts` (the open
  terminal tabs), `SessionPicker.tsx` (them, in the header),
  `terminals.ts` and `live.ts` (each tab's xterm.js and WebSocket, kept
  across routes), `Terminal.tsx` (the terminal route), `KeyBar.tsx` and
  `keys.ts` (a phone's missing keys), `touchScroll.ts` and
  `scrollRoute.ts` (touch scrolling), `viewport.ts`; `Pairing.tsx` and
  `pairing.ts` (the pairing page and its loop), `PairPhone.tsx` (the
  address's QR).
- `shared/`: the page's side of what it and `serve-web` agree on, kept in
  step with `src/web_server/` by hand. `wire.ts` (what they exchange),
  `status.ts` (an instance's label and the verbs it offers, as
  `src/web_server/status.rs`), `session.ts` (helper session ids),
  `fixtures.ts` (tests' instance rows).
- `vite.config.ts`: the build, the dev server's proxy, vitest.
