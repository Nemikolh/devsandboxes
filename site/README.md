# devsandboxes docs site

Static [Astro](https://astro.build) + MDX site for <https://devsandboxes.com>.
Standalone pnpm project (Node >= 22.12), not part of the Cargo workspace.

```sh
pnpm i
pnpm dev        # http://localhost:4321, live reload
pnpm build      # static output in dist/, then the internal link check
pnpm preview    # serve dist/
pnpm check      # astro check (types + .astro diagnostics)
pnpm test       # vitest over the pure helpers in src/lib/
pnpm shot /docs/x  # scripts/shot.ts: PNGs of a built page's figures (or the
                  # whole page) per --width into /tmp/site-shots/; options in
                  # the script header. Once: pnpm exec playwright install chromium
pnpm check:links  # scripts/check-links.mjs alone: every href="/…" / "#…" in
                  # dist/ must hit a built page and an existing id
```

## Deployment

CI (`.github/workflows/ci.yml`, job `site`) runs check, test and build on
every PR and push to main. Deployment to GitHub Pages is
`.github/workflows/pages.yml`: `release.yml` calls it on each release tag,
after the GitHub release and npm publish, so the docs match what users can
install. For docs-only changes between releases, run it by hand (Actions →
Pages → Run workflow, pick the branch or tag to deploy).

## Layout

- `src/pages/` — routes. `src/layouts/` — `Base.astro` (head, header,
  footer, mobile drawer) and `Docs.astro` (sidebar / article / TOC shell).
- `src/components/` — header, sidebar, TOC, code block, callout,
  prev/next `Pager` (reading order from `nav.ts`), mobile drawer, accessible `Tabs` (panels are named
  slots), `InstallTabs` (install commands built from the Cargo.toml version).
- `src/styles/` — plain CSS: `tokens.css` (palette, fonts, radii), `base.css`,
  `components.css`, `home.css`, `docs.css`. No Tailwind.
- `src/lib/` — build-time helpers:
  - `shiki-theme.ts` — the syntax theme.
  - `code-chrome.ts` — Shiki transformer wrapping every highlighted block in
    the `.code-block` chrome (label from `title="…"` in the fence meta, else
    the language; copy button). Applies to `.md`, `.mdx` and `CodeBlock.astro`.
  - `heading-anchors.ts` — Sätteri (Astro's Markdown pipeline) plugins for
    heading ids + `#` permalinks and scrollable table wrappers.
  - `nav.ts` — header nav, sidebar groups (`GUIDES` is the ADVANCED group,
    a link's `sub` its sub-heading), and the reading order behind every
    prev/next pager (docs and guides by `order` → references → changelog).
  - `pagefind-integration.ts` — builds the Pagefind index over `dist/` after
    `astro build`; `pnpm dev` serves the last build's `dist/pagefind/`, so
    search in dev needs one `pnpm build` first.
  - `search.ts` — pure helpers of the search dialog (`Search.astro` +
    `scripts/search.ts`). Indexed regions are marked `data-pagefind-body`
    in the layouts; chrome inside them is excluded in the integration.
- `public/og.png` — the 1200×630 social card every page's `og:image` points
  at. A committed PNG (rendered once from HTML in the brand style); re-render
  it by hand if the brand changes.
- The header version chip is the `[package] version` of `../Cargo.toml`, read
  in `astro.config.mjs` at build time.

## Content

Hand-written docs pages are MDX in the `docs` content collection
(`src/content/docs/<slug>.mdx` → `/docs/<slug>`, frontmatter `title`,
`description`, `eyebrow`, `order`; schema in `src/content.config.ts`). A
guide, under `/docs/` too, is also listed in `GUIDES` in `nav.ts`. Two pages are generated at build time
from files elsewhere in the repo, so edit those, not the site:

- `/docs/config` — rendered from `../skills/config-toml-spec/SKILL.md`.
- `/docs/node-api` — generated from `../npm/devsandboxes/index.d.ts` with the
  TypeScript compiler API.

Contributor architecture pages are the `architecture` collection
(`src/content/architecture/<slug>.mdx` → `/architecture/<slug>`, index in
`src/pages/architecture/index.astro`, layout `layouts/Architecture.astro`).
Reached by URL only: nothing links to them, and they're outside `nav.ts`, the
search index and the sitemap. Their diagrams are data-driven components in
`src/components/architecture/` (`Sequence`, `States`, `HelperDiagram`,
`FleetDiagram`); keep
them in step with the code they describe.

Every config snippet on the site must be valid: write it to a temp dir as
`devsandboxes.toml` and run `cargo run -q -- -C <dir> ls` from the repo root.

## Mini dashboard

The playable dashboard (`components/MiniTui.astro`, state machine
`lib/mini-tui.ts`, driver `scripts/mini-tui.ts`) repeats the real TUI's
keys, layout and messages, and nothing checks them against it: change the
port with the Rust it names.

Where it differs on purpose (the `?` overlay tells users):

- Tab is left to the browser so keyboard users can always leave the widget,
  even from the fake shell: the widget is one tab stop, its buttons stay
  out of the tab order (`tabindex="-1"`) but work with a pointer. ←/→ (and
  1-4, like the real one) switch tabs, and the `tab` keycap still works
  when clicked. The open `:` prompt is the
  exception, an explicit mode where Tab completes; Esc closes it first.
- Esc closes VS Code, so the demo can be replayed.
- Esc also leaves a focused terminal: browsers deliver `ctrl-]` unreliably
  across keyboard layouts and F12 opens devtools, so both still work where
  they arrive but Esc is the one the hints teach.
- The sandbox row (`▾ web`) is selected by clicking it; ↑ stops at the first
  instance. `r` there prefills `run web `, like the real one.
- Background work (`s`, `:start`, `:stop`, `:rm`, `d`, forwards) lands at
  once, with the message the real one shows when it finishes. `:run` shows
  `building` until a `built` event (the driver sends it after a pause) makes
  it `running`. Questions (rm's branch, cancelling a build) are a Confirm
  modal taking only its answers; the demo's `sandbox/<name>` branches were
  never pushed, so rm asks on every worktree instance. `exec` shows its
  output in a "suspended" overlay until a key is pressed.
- Cancelling a build removes the row: a cancelled `rebuild` would leave it
  `failed`, but the preview has no `rebuild`.

What each part ports:

- `pressKey` ← `on_key` (its precedence) in `src/tui/app/mod.rs`;
  `promptKey` ← `on_key_prompt` in `src/tui/app/command_line.rs`.
- `openTerm` ← `term_target` in `src/tui/app/terminal.rs`, with
  `no_container_yet` in `src/commands/mod.rs`.
- `scrolled` ← `scroll_key`, `openConfig` ← `open_config`, `cancelQuestion`
  ← `confirm_cancel_build`, all in `src/tui/app/view.rs`.
- `stillBuilding` ← `not_ready`, `inFlight` ← `in_flight`, both in
  `src/commands/mod.rs`; `noMatch` ← `commands::resolve_instance`.
- `buildFailed`, `heldFailed` ← `verb_status` in `src/tui/mod.rs`.
- `rmBranchQuestion` ← `question` in `src/commands/rm.rs`.
- `addForward` ← `Root::start` in `src/serve/forwards.rs`; its walk up from
  a taken port is `HostPort::Prefer`.
- The span builders (`instanceCells`, `detailLines`, `portCells`, …) and
  the `data-tui-region`s ← the `draw_*` functions in `src/tui/ui.rs`: tabs
  `draw_tabs`, instances `draw_tree`, detail `draw_detail`, services
  `draw_services_table`, ports `draw_ports_table`, terminal
  `draw_terminal_panel`, inbox `draw_inbox`, prompt `draw_prompt`, hints
  and status `draw_help`, help `draw_help_modal`, logs `draw_text_modal`,
  config `draw_config_modal`, confirm `draw_confirm_modal`.

## Styling notes

- `docs.css` `.prose td code` wraps with `overflow-wrap: break-word`, not
  `anywhere` (which inline code elsewhere uses): `anywhere` lets code
  shrink a table column to one character wide, wrapping type columns like
  `{ spawn = [string], … }` per token; `break-word` only breaks a token
  that can't fit, so columns size to their words.
- `dashboard-tour.css` `.dash-tour [data-tour-hl]` draws its highlight
  ring as a `box-shadow`, not an `outline`: a shadow paints under the
  element's children, so box titles sitting on the border stay on top. The
  dimming rule dims, at each level holding a highlighted region, only the
  children that neither are nor hold one, so a dimmed box's children are
  never dimmed again and the opacity never compounds.
- `architecture.css` `.arc-state-tail` puts its left edge at 50%
  (`margin-left: 50%`, `width: 0`), like `.arc-link--down::before` under
  it: centring the 0-width box would put its border half a stroke to the
  left of the arrow's.
