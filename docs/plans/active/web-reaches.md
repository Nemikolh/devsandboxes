# Web reaches: any combination of local, network and tailscale

Status: agreed with the user; steps 1–2 shipped, step 3 open.

Today `[web] reach` is one of `machine`, `network` or `tailscale`
(*Where it is reached*: "One choice, not a set"), and `tailscale` also
opens `127.0.0.1` for this machine's browser. That loopback listener is
on whether the user wants it or not. The user wants each reach as its
own toggle.

## Decided

- **Three toggles, any combination**: `local`, `network`, `tailscale`,
  each on or off; at least one on while the server runs. A reach off
  opens no listener at all: `tailscale` alone means no `127.0.0.1`.
- **`network` binds the LAN address only**, never `0.0.0.0`: with
  `network` on and `local` off, `127.0.0.1` doesn't answer. The address
  is the one `network::lan_address` picks (never the tailnet range
  `100.64.0.0/10`, which is `tailscale`'s), and the listener follows it
  when it changes (Wi-Fi switch); none means no network listener, with
  why.
- **Default** with nothing configured: `tailscale` alone once its node
  has logged in before (`devsbts::logged_in_before`), else `local` alone.
  Nothing on the LAN unless asked.
- **`machine` is renamed `local`** (the user's word; pre-1.0, no
  compat). *Orchestrator's choice, flagged for review.*

## Shape

- Config: `[web] reach = ["local", "tailscale"]` (a list; one string is
  refused as any other bad value). `enabled = true` with an empty list is
  refused. `set_web` keeps the rest of the file as today.
- Wire: `WebStatus.reach` becomes `reaches: string[]` (the wanted set, or
  stopped, the set a start without one would use); each
  `WebReachChoice` gains `on`; `web.start` takes `reaches?: WebReach[]`.
  `npm/devsandboxes/index.d.ts` mirrors it.
- CLI: `devsandbox web start --reach local --reach tailscale` (repeatable,
  also `--reach local,tailscale`); `web start` alone keeps the saved set.
  `skills/devsandbox-cli/SKILL.md` follows.
- `serve-web`: `--reach` repeatable; one port for every TCP listener
  (`free_port` finds one free on all of them); one listener per reach:
  `local` on `127.0.0.1` (loopback names only), `network` on the LAN
  address (that address as `Host` only), `tailscale` the node (as
  today). Each listener's door is its own (*The listener decides, never a
  header*). `GET /api/address` and the pairing QR prefer the tailnet URL,
  then the network one, then none; `urls` lists every reach's address.
- TUI: the Devices tab's reach picker becomes toggles (`ask::multi` or
  the view's own equivalent); turning `network` on still asks first.

## Steps

1. **`serve-web` per reach.** Repeatable `--reach`, one listener per
   reach, the LAN-only network listener following its address, the
   shared port, `/api/address` and `urls` by preference. The daemon still
   passes one reach (a set of one), so nothing else changes yet.
   Code: `src/web_server/serve.rs` (`listen_on`, `free_port`,
   `own_hosts`, `network`, `banner`, `urls`, `run`),
   `src/web_server/network.rs` (`lan_address`), `src/web_server/app.rs`
   (`App::host_allowed` per listener), `src/main.rs` (`serve-web`).
   Docs: `docs/architecture/web/server.md` (*The subcommand*, *The
   door*), `overview.md` (*The door*); `decisions.md` *The listener
   decides, never a header* (per listener, LAN-only), *A port in use
   moves the run, not the config* (one port for every listener).
2. **The set in the daemon, config, wire and CLI.** `WebReach::Local`,
   `WebConfig.reach` as a list, the default rule, `Web::start` with a
   set (a changed set restarts the run), `choices` with `on`, `web.start`
   params, `index.d.ts`, `devsandbox web start --reach …`.
   Code: `src/daemon_config.rs`, `src/serve/web.rs`, `src/serve/daemon.rs`
   (`start_web`, `WebServing for Shared`), `src/serve/api.rs`,
   `src/commands/web.rs`, `src/main.rs`.
   Docs: `decisions.md` *Where it is reached* rewritten (a set: why now,
   what was rejected: one choice, `network` on `0.0.0.0`),
   `docs/architecture/config.md`, `docs/reference/{api,web-cli}.md`,
   `skills/devsandbox-cli/SKILL.md`.
3. **TUI toggles.** The Devices tab's picker as toggles, the network
   confirmation kept, the panel listing every on reach's address.
   Code: `src/tui/app/devices.rs`, `src/tui/app/view.rs`, `src/tui/ui.rs`.
   Docs: `docs/architecture/dashboard/tabs-and-actions.md`.

Each step: `cargo test --workspace`'s web, daemon, TUI and CLI tests,
`--test comments_policy --test docs_links`, no new clippy warnings.
