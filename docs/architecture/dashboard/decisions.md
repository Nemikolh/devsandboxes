# Dashboard decisions

The rules that shape the TUI dashboard — how it talks to the daemon, how
its logic stays testable, how it runs terminals and how it copies — each
with why and what was rejected.

## Daemon client

The dashboard reads no config and runs no runtime command for its views:
the tree is the daemon's `instances.snapshot` push for this config root,
modals, processes and the Ports tab are API calls, and verbs are verb
requests, each on its own connection. Local on purpose: the Inbox store,
`dashboard.toml` settings, prompt history, and the `state.toml` read for a
VS Code launch. With no daemon the last snapshot stays (marked stale) and
actions refuse with a "needs devsandbox serve" line; unlike the CLI, the
dashboard has no in-process fallback (it starts a daemon lazily).
Mechanism: [overview](overview.md#a-client-of-the-daemon).

- Why: one behaviour for every client (anything the dashboard asks for, an
  API client can too), actions outlive the dashboard, and no per-dashboard
  config load or runtime poll.
- Rejected: the dashboard loading config and polling the runtime itself
  (duplicated the daemon's work per open dashboard, actions died with it,
  and it could drift from the CLI/npm clients); an in-process fallback
  like the CLI's (the dashboard starts a daemon lazily, so a missing
  daemon only bites when one can't run).
- Code: `tui::daemon::DaemonWorker`, `tui::daemon::connect`,
  `tui::spawn_verb`, `tui::daemon::needs_serve`

## I/O-free state machine

`src/tui/app/` is a deliberately I/O-free state machine: key and mouse
handlers mutate `App` and leave effects as data (queued actions, a pending
clipboard string, daemon commands) that the event loop in `tui/mod.rs`
performs. Two accepted exceptions run inline: spawning a terminal tab's
PTY and reading/appending prompt history. The `:` command line's grammar
is one declarative table (`tui::spec::SPECS`); parsing and tab completion
both derive from it, so a new command or flag is one entry.
Mechanism: [command-line](command-line.md).

- Why: `App`'s key handling is unit-tested without a terminal, daemon or
  runtime (`app/test_support`), and one table keeps the parser and the
  completer from disagreeing (they once did: `rebuild --force` parsed but
  never completed).
- Rejected: interleaving input, rendering and side effects (behaviour
  testable only by driving a real terminal); separate parser and completer
  tables (the two drift apart); calling I/O inline from a key handler
  (it must be expressed as an effect the loop runs).
- Code: `tui::app::App`, `tui::spec::SPECS`, `tui::spec::parse_args`

## In-process terminal

Terminal tabs are PTY sessions inside the dashboard (`tui::term`,
`TermSession`/`TermTabs`), parsed and rendered with the `vt100` crate. An
instance tab runs this binary's `exec -i -t -- <instance>`
(`ExecCli`), so the CLI builds the argv, guards in-flight instances and
holds the ssh-agent bridge; remote rows go over the machine's link, service
tabs run `<runtime> exec -it`. The shell is `SHELL_FALLBACK_CMD` (zsh,
bash, `sh`, as login shells). Because vt100 ignores the kitty keyboard
protocol, `tui::kitty` emulates its disambiguate level for inner apps,
only when the outer terminal speaks it too. Mechanism: [terminal](terminal.md).

- Why: shells, TUIs and agents run beside the dashboard with no tmux, and
  reusing the CLI's `exec` avoids a hand-built per-tab `docker exec -it`
  duplicating the workspace, `remoteUser`/`remoteEnv`, in-flight guard and
  agent bridge.
- Rejected: suspending the TUI and handing over the terminal, or requiring
  tmux (no side-by-side shells); a raw `<runtime> exec -it` per tab
  (re-implements `devsandbox exec`); fuller kitty emulation (the higher
  levels need input the dashboard never receives).
- Code: `tui::term::TermSession`, `tui::term::TermTabs`,
  `tui::app::terminal::ExecCli`, `tui::kitty::KittyState`,
  `commands::exec::SHELL_FALLBACK_CMD`

## Mouse selection and OSC 52

Selection is the dashboard's own: `tui::select::extract` reads and
highlights text per pane and `app::selection` routes the mouse, since mouse
capture (for clicks, drags and the wheel) disables the outer terminal's
selection; inner apps that track the mouse get the events forwarded
instead. Copying writes OSC 52 to the outer terminal
(`tui::clipboard::osc52`), wrapped in DCS passthrough under tmux and capped
in size; a local dashboard also pipes the text to a host clipboard command
(`clipboard::host_helper`: pbcopy, wl-copy or xclip, never over ssh), so a
copy lands even when the terminal ignores OSC 52. Inner apps' own OSC 52
copies are relayed. Mechanism: [selection](selection.md).

- Why: copy works over ssh and from containers wherever the outer terminal
  (or the host helper) can take it, which a dashboard running remote or in
  a container needs most.
- Rejected: a clipboard crate (`arboard`/`xclip` alone wouldn't reach the
  user's machine from a container); relying on the terminal's own selection
  (mouse capture disables it). The host-helper path is the addition that
  covers terminals ignoring OSC 52 (iTerm2's default); terminals with
  neither still can't copy from the dashboard.
- Code: `tui::select::extract`, `tui::app::selection::is_copy_key`,
  `tui::clipboard::osc52`, `tui::clipboard::host_helper`
