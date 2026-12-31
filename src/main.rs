//! The `devsandbox` CLI: clap definitions and the dispatch in `main`.
//!
//! Ordering in `main` is load-bearing. The build stamp is read first, before
//! an upgrade can replace the binary file. The legacy-config rename runs here
//! rather than in `Config::load`, which also runs on daemon threads where its
//! notice would land unread in `serve.log`. A named verb is offered to a
//! machine, then to the daemon (`serve::verbs_client`), and only runs here when
//! neither takes it: as `--in-process`, or after a fallback, which never
//! lazy-starts a daemon since nothing answered just now. `run` autostarts after
//! itself, not before (`run web` for an autostart `web` must not create two
//! instances) and before `ensure_running`, so the daemon's own pass finds this
//! boot done. The dashboard and `serve` are unix-only. A missing instance
//! name is filled in first (`commands::target`), so a picked one is routed
//! like a typed one.

mod ask;
mod bind_dirs;
mod broker;
mod build_log;
mod commands;
mod config;
mod config_identity;
mod credentials;
mod daemon_config;
#[cfg(target_os = "linux")]
mod dbus;
mod deps;
mod devsbd;
#[cfg(unix)]
mod devsbts;
mod endpoints;
mod exe;
mod features;
mod git_guard;
#[cfg_attr(not(unix), allow(dead_code, reason = "nothing from elsewhere reaches a host with no daemon"))]
mod host_terminals;
mod inbox;
mod json_stdout;
mod key_guard;
#[cfg(unix)]
mod nofollow;
#[cfg(unix)]
mod notifier;
#[cfg(unix)]
mod on_host;
#[cfg(unix)]
mod open;
mod render;
mod runtime;
#[cfg(unix)]
mod serve;
mod snapshot;
mod state;
mod style;
mod updates;
#[cfg(unix)]
mod web_devices;
#[cfg(unix)]
mod web_server;
mod worker_policy;
#[cfg(test)]
mod test_support;
#[cfg(unix)]
mod tui;

use std::io::IsTerminal;
use std::path::PathBuf;

pub const NOT_SUPPORTED_YET: &str = "not supported yet! open an issue in https://github.com/Nemikolh/devsandboxes";

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(name = "devsandbox", version, about = "Manage devcontainer-based sandboxes")]
struct Cli {
    /// Directory containing devsandboxes.toml (defaults to the current directory).
    #[arg(short = 'C', long, global = true, default_value = ".")]
    dir: PathBuf,

    /// Run the verb in this process and never start the daemon: what the
    /// daemon's verb subprocesses (`serve::verbs`) and the dispatcher's run
    /// with. A flag, not an env var, so a `devsandbox` a hook calls doesn't
    /// inherit it.
    #[arg(long, global = true, hide = true)]
    in_process: bool,

    /// Open the dashboard on this permission or login request in the
    /// Inbox: what a popup's Open Inbox runs
    #[arg(long, hide = true, value_name = "REQUEST")]
    open_request: Option<String>,

    /// Run a command without a name (`ps`, `ls`, `gc`,
    /// `service ls|rebuild`, `stop|start|rebuild --all`, `port --service
    /// <global-svc>`) on this machine
    /// (`devsandbox machine ls`); a named one takes `<machine>/<name>` instead,
    /// and an omitted name picked on a terminal is one of this machine's
    #[arg(long, global = true, value_name = "MACHINE")]
    machine: Option<String>,

    /// When to colour output: `auto` (on a terminal, unless
    /// `DEVSANDBOX_NO_COLOR`/`NO_COLOR`), `always` or `never`; under `auto`,
    /// `DEVSANDBOX_FORCE_COLOR`/`FORCE_COLOR` force it on
    #[arg(long, global = true, value_name = "WHEN", default_value = "auto")]
    color: style::Choice,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Subcommand)]
enum Command {
    /// List the sandbox configs defined in devsandboxes.toml
    Ls {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// List running sandbox instances (every machine's too), with their
    /// CPU/memory usage
    Ps {
        /// Also show stopped and missing instances
        #[arg(short, long)]
        all: bool,
        /// Output the full snapshot (sandboxes, instances, services) as JSON
        #[arg(long)]
        json: bool,
    },
    /// Start a new sandbox instance (in the background)
    Run {
        /// Sandbox config to start (`<machine>/<sandbox>` for a machine's,
        /// `@/<sandbox>` for this host's); interactive menu on a TTY when
        /// omitted
        sandbox: Option<String>,
        /// Instance name; generated (and printed) when omitted
        #[arg(long, value_parser = commands::parse_instance_name)]
        name: Option<String>,
        /// Branch for a worktree instance; overrides the sandbox's
        /// `worktree-branch` (supports `${instance}`). An existing branch is
        /// checked out (one only on `origin` gets a tracking branch)
        #[arg(long)]
        branch: Option<String>,
        /// Start point for a worktree instance's branch (e.g. `origin/develop`);
        /// overrides the sandbox's `worktree-base` and default-branch detection
        #[arg(long)]
        base: Option<String>,
        /// Profile for this instance (one of the sandbox's `profiles`);
        /// default: the last one chosen for this sandbox, else its first
        #[arg(long)]
        profile: Option<String>,
        /// The placement id the placing member minted (its daemon's use)
        #[arg(long, hide = true, value_name = "ID")]
        placement: Option<String>,
        /// Extra container env var for this instance only (dispatcher use)
        #[arg(long = "env", hide = true, value_name = "K=V", value_parser = devsbd::control::parse_env)]
        env: Vec<(String, String)>,
        /// Owning dispatcher's instance id (dispatcher use)
        #[arg(long, hide = true, value_name = "INSTANCE_ID")]
        dispatcher: Option<String>,
        /// Print the new instance as one JSON document; child process output
        /// (builds, hooks) goes to stderr so stdout stays parseable
        #[arg(long)]
        json: bool,
        #[arg(long, help = REPROBE_HELP)]
        reprobe: bool,
        #[arg(short, long, help = DETACH_HELP)]
        detach: bool,
        /// Ask the fleet's control plane where to run this host's sandbox (not with
        /// `--machine` or a `<machine>/<sandbox>`)
        #[arg(long)]
        place: bool,
        /// Where a claim version its credential hasn't approved would be
        /// refused, fail (exit 3, rolled back): the daemon's `run` with `ask`,
        /// so the client asks on its own TTY and resends
        #[arg(long, hide = true)]
        fail_on_ask: bool,
        /// Refuse a sandbox with `isolation = "none"`: the daemon's `run` for
        /// a caller that isn't this host's own command line or dashboard
        #[arg(long, hide = true)]
        no_host: bool,
    },
    /// Recreate an instance's container from the current config (keeps the
    /// worktree, branch, and per-instance state); no-op when there is no drift
    #[command(visible_alias = "recreate")]
    Rebuild {
        #[arg(help = NAME_HELP)]
        name: Option<String>,
        /// Rebuild every instance whose config has drifted
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Recreate even without config drift (picks up devsandbox-side
        /// behavior changes the drift hashes cannot see)
        #[arg(long)]
        force: bool,
        #[arg(long, help = REPROBE_HELP)]
        reprobe: bool,
        #[arg(short, long, help = DETACH_HELP)]
        detach: bool,
    },
    /// Rename an instance (state only; the container keeps its old name)
    Rename {
        /// Exact instance name (no sandbox/folder resolution);
        /// `<machine>/<name>` for a machine's, `@/<name>` for this host's;
        /// omitted on a terminal: picked from a list
        name: Option<String>,
        /// New instance name; omitted on a terminal: asked for
        new_name: Option<String>,
    },
    /// Show or switch an instance's profile (one of its sandbox's `profiles`)
    Profile {
        /// Exact instance name (no sandbox/folder resolution);
        /// `<machine>/<name>` for a machine's, `@/<name>` for this host's
        name: String,
        /// The profile to switch to (without it: show the current one and
        /// what its sandbox allows)
        profile: Option<String>,
    },
    /// Remove a sandbox instance (container, worktree, state entry)
    Rm {
        #[arg(help = NAME_HELP)]
        name: Option<String>,
        /// Delete the worktree's branch without asking (`git branch -D`:
        /// unmerged commits go too)
        #[arg(long, conflicts_with = "keep_branch")]
        delete_branch: bool,
        /// Keep the worktree's branch, even one already merged or on its remote
        #[arg(long)]
        keep_branch: bool,
        /// Remove even with uncommitted changes in the worktree (discarded)
        /// or when a teardown step fails (warned, then skipped). With its
        /// runtime down, forget it and leave its container there
        #[arg(short, long)]
        force: bool,
        /// Where the branch question would come up, fail (exit 3, the
        /// question as the error) before removing anything: the daemon's
        /// `rm` with `ask`, so the client asks on its own TTY
        #[arg(long, hide = true)]
        fail_on_ask: bool,
    },
    /// Stop a sandbox instance (docker stop; `start` restarts it), or end
    /// what runs in one with no container
    Stop {
        #[arg(help = NAME_HELP)]
        name: Option<String>,
        /// Stop every running instance
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Leave alone what has `isolation = "none"`: the daemon's `stop` for
        /// a caller that isn't this host's own command line or dashboard
        #[arg(long, hide = true)]
        no_host: bool,
    },
    /// Start a stopped sandbox instance (services included), or the services
    /// of one with no container
    Start {
        #[arg(help = NAME_HELP)]
        name: Option<String>,
        /// Start every stopped instance
        #[arg(long, conflicts_with = "name")]
        all: bool,
        #[arg(short, long, help = DETACH_HELP)]
        detach: bool,
        /// Leave alone what has `isolation = "none"`: the daemon's `start` for
        /// a caller that isn't this host's own command line or dashboard
        #[arg(long, hide = true)]
        no_host: bool,
    },
    /// Remove shared services no live instance references and orphaned
    /// shell-history files
    Gc {
        /// Delete orphaned shell-history files without asking
        #[arg(long)]
        force: bool,
    },
    /// Manage services
    Service {
        #[command(subcommand)]
        cmd: ServiceCommand,
    },
    /// Read and answer Inbox threads (docs/reference/inbox-cli.md)
    Inbox {
        #[command(subcommand)]
        cmd: InboxCommand,
    },
    /// Show the last lines of a container's logs, or an instance's build log
    Logs {
        #[arg(help = CONTAINER_NAME_HELP)]
        name: String,
        /// Number of log lines to show (container logs only)
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Show the instance's build log instead: the whole output of its
        /// last `run`/`rebuild`/`start` (the one before is `build.1.log`
        /// next to it)
        #[arg(long)]
        build: bool,
        /// With --build: keep printing while the instance is still being
        /// built, until it's done or failed
        #[arg(short, long, requires = "build")]
        follow: bool,
    },
    /// Pretty-print the runtime's inspect JSON for a container
    Inspect {
        #[arg(help = CONTAINER_NAME_HELP)]
        name: String,
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Open VS Code attached to a sandbox instance (same as `o` in the TUI)
    Vscode {
        /// Instance name, sandbox config name, or repository folder name
        /// (`@/<name>`: this host's; machines aren't supported yet)
        name: String,
        /// Also open this file (relative to the instance's workspace folder)
        /// at a line and column in the attached window; waits up to 30 s for
        /// the window to attach
        #[arg(long, value_name = "PATH[:LINE[:COL]]", value_parser = commands::vscode::Goto::parse)]
        goto: Option<commands::vscode::Goto>,
        /// Open an instance with credential claims anyway: VS Code's attach
        /// gives it your host's git logins and whole ssh-agent
        #[arg(long)]
        allow_credential_leak: bool,
    },
    /// Mark a sandbox instance done: kept as is (container, worktree), shown
    /// dimmed until removed
    Done {
        #[arg(help = NAME_HELP)]
        name: String,
    },
    /// Clear an instance's done mark
    Undone {
        #[arg(help = NAME_HELP)]
        name: String,
    },
    /// Fetch an instance's work back into your checkout, as hidden refs: one
    /// on a clone (`checkout = "clone"`), or one this host placed on a machine
    ///
    /// Its branch and a snapshot of its working tree land as
    /// `refs/devsandbox/<machine>/<instance>/heads/<branch>` and `…/wip`
    /// (`refs/devsandbox/clone/<instance>/…` for a clone, in the checkout of
    /// the `folder` and of each `folders` clone); your branches, index and
    /// working tree are left alone. A placed instance needs devsandbox serve.
    Fetch {
        /// `<instance>` (this host's, else the one placement with that name),
        /// `@/<instance>` (this host's) or `<machine>/<instance>`
        name: String,
    },
    /// Run a feature's update now (e.g. a tool's new release into the dir its
    /// sandboxes mount read-only)
    ///
    /// The update's command, baked in the feature, runs in a throwaway
    /// container from the newest features image among this config's sandboxes
    /// using the feature, with the update's dir as its only bind. Arguments
    /// after the name go to the command (a version, to pin or roll back).
    ///
    ///     devsandbox update gh
    ///     devsandbox update gh 2.60.0
    Update {
        /// The update's name, as its feature declares it
        name: String,
        /// Arguments for the update's command
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install what a sandbox's `isolation` needs on this host
    Install {
        #[command(subcommand)]
        cmd: InstallCommand,
    },
    /// Run a command in a sandbox instance (a login shell when none is given)
    ///
    /// With a TTY, on an instance with the devsbd helper or with no container
    /// (`isolation = "none"`), the command runs in
    /// a session that outlives this client: if the connection or terminal
    /// goes, it keeps running and `--attach` gets back to it.
    ///
    ///     devsandbox exec web
    ///     devsandbox exec web --sessions
    ///     devsandbox exec web --attach
    ///     devsandbox exec web --attach=1790000000-a1b2
    ///     devsandbox exec web --end 1790000000-a1b2
    ///     devsandbox exec web --service db
    Exec {
        /// Keep stdin open
        #[arg(short)]
        interactive: bool,
        /// Allocate a pseudo-TTY
        #[arg(short)]
        tty: bool,
        /// Attach to session ID; without ID, to the instance's one detached
        /// session, else its one running session, taking it over (several:
        /// a pick list on a TTY). Give ID as `--attach=ID` before the name,
        /// or after it
        #[arg(long, value_name = "ID", num_args = 0..=1, conflicts_with_all = ["command", "sessions", "session", "interactive", "tty", "end"])]
        attach: Option<Option<String>>,
        /// List the instance's sessions: id, state, attached or detached,
        /// started (UTC), command
        #[arg(long, conflicts_with_all = ["command", "session", "interactive", "tty", "end"])]
        sessions: bool,
        /// End session ID: SIGHUP to its program (SIGKILL if still there
        /// after 2 s), then the session is gone. Sessions have no idle
        /// timeout: they end this way, when their program exits, or with the
        /// container (`stop`, where there is none)
        #[arg(long, value_name = "ID", conflicts_with_all = ["command", "session", "interactive", "tty"])]
        end: Option<String>,
        /// Run in session ID, attaching if it is live (even without a TTY);
        /// in a container without the helper, a plain exec
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Open a terminal in service NAME's container, the one this instance
        /// uses (the command, else a login shell; always -i -t, never a
        /// session); needs a TTY
        #[arg(long, value_name = "NAME", conflicts_with_all = ["attach", "sessions", "session", "end"])]
        service: Option<String>,
        /// Report a command's exit code 255 as 254, so 255 only ever means
        /// ssh's own failure: what the reconnect loops over ssh pass
        /// (`commands::exec::reported_code`)
        #[arg(long, hide = true)]
        reserve_255: bool,
        /// Enter only what a caller from elsewhere may (a container, or an
        /// instance in the OS's sandbox too): what the web server and the
        /// fleet's terminals pass (`host_terminals::enter`)
        #[arg(long, hide = true, value_name = "WHAT")]
        from_elsewhere: Option<host_terminals::Elsewhere>,
        #[arg(help = NAME_HELP)]
        name: Option<String>,
        /// Command and arguments to run; omitted: a login shell (zsh, bash,
        /// or sh), with `-i`, plus `-t` when stdin is a TTY. Given from a
        /// terminal (stdin and stdout), it gets `-i -t` too. Either flag
        /// overrides both defaults
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Forward a container port to the host until Ctrl-C
    ///
    /// Each `<port>` binds the same port on the host (falling back to a free
    /// port if it's taken); `<host>:<port>` binds an explicit host port and
    /// fails if it's in use. Several specs forward in parallel.
    ///
    ///     devsandbox port api 3000
    ///     devsandbox port 3000          (on a terminal: pick the instance)
    ///     devsandbox port api --service postgres 5432
    ///     devsandbox port --service redis 6379
    ///     devsandbox port box/api 3000
    ///     devsandbox port --machine box --service redis 6379
    Port {
        /// Instance name, sandbox config name, or repository folder name
        /// (`<machine>/<name>`: a machine's, forwarded here over ssh;
        /// `@/<name>`: this host's); omitted on a terminal: picked from a
        /// list, unless `--service <global-svc>` names a global service
        /// (`--machine <m>`: that machine's)
        name: Option<String>,
        /// Forward a service's port instead of the instance's own; a global
        /// service needs no instance name, an isolated one does
        #[arg(long)]
        service: Option<String>,
        /// Host address to bind (use `0.0.0.0` to expose beyond loopback)
        #[arg(long, default_value = "127.0.0.1")]
        address: std::net::IpAddr,
        /// Ports to forward, each `<port>` or `<host>:<port>` (at least one)
        ports: Vec<String>,
    },
    /// Pipe stdin/stdout to an instance's endpoint, an in-container unix
    /// socket one of its features declares (docs/reference/api.md, *Endpoints*)
    ///
    /// Raw bytes both ways, like `ssh -W`: a transport a client spawns.
    /// Stdout carries only the endpoint's bytes; errors go to stderr. Exits 0
    /// when the endpoint ends its side or stdout closes. A stopped instance
    /// is started first, and the endpoint opened once its helper is up.
    /// With `--listen <path>`, serves it on a unix socket instead, one
    /// endpoint stream per connection, until SIGINT/SIGTERM.
    /// `<machine>/<instance>` opens a fleet member's instance (exact name or
    /// id there) over the fleet link; a stopped one is started there first,
    /// as a local one is.
    /// Needs devsandbox serve (started if needed).
    Endpoint {
        /// Fail on a stopped instance instead of starting it
        #[arg(long)]
        no_start: bool,
        /// Listen on a unix socket at this path and open the endpoint for
        /// each connection, instead of piping stdin/stdout (removed on exit)
        #[arg(long, value_name = "PATH")]
        listen: Option<std::path::PathBuf>,
        /// Instance name, sandbox config name, or repository folder name
        /// (`@/<name>`: this host's; `<machine>/<instance>`: that fleet
        /// member's, exact name or id)
        instance: String,
        /// The endpoint's name, as the instance's features declare it
        name: String,
    },
    /// Run the per-user host daemon in the foreground (docs/architecture/daemon/role.md)
    ///
    /// Plumbing: commands start it on demand, detached, and it exits after
    /// 10 minutes without clients. Exits at once (status 0) when one is
    /// already running. `serve install` starts it at login instead.
    #[cfg(unix)]
    #[command(args_conflicts_with_subcommands = true)]
    Serve {
        #[command(subcommand)]
        cmd: Option<ServeCommand>,
        /// Never exit for idleness
        #[arg(long)]
        keep_alive: bool,
        /// Socket dir (the lazy start passes the one its client resolved)
        #[arg(long, hide = true, value_name = "DIR")]
        socket_dir: Option<PathBuf>,
    },
    /// Relay the daemon's API (docs/reference/api.md) over stdin/stdout, for clients
    /// that can only spawn a process
    ///
    /// Starts the daemon if needed. The client sends the `hello` itself.
    /// Exits 0 when stdin closes, 75 when the daemon hangs up first.
    #[cfg(unix)]
    Api {
        /// Relay over stdin/stdout (the only transport)
        #[arg(long, required = true)]
        stdio: bool,
        /// Who's relaying (`api:<name>`, `npm:<name>`), for serve.log
        #[arg(long, default_value = "api")]
        client: String,
        /// Write the sentinel line before the daemon's bytes (`machine add`'s
        /// probe over ssh: docs/architecture/daemon/machines.md, *ssh*)
        #[arg(long, hide = true)]
        sentinel: bool,
    },
    /// The dialed end of a fleet link over stdin/stdout, a link a machine
    /// dialed to this one (docs/architecture/daemon/fleet.md, *Peer links*)
    #[cfg(unix)]
    #[command(hide = true)]
    FleetLink {
        /// The dialer's machine name: the link's inbound neighbor here,
        /// whose streams this host's trust table answers
        #[arg(long)]
        peer: String,
    },
    /// Print the build this binary says in a fleet link's `Hello`
    /// (docs/architecture/daemon/fleet.md, *Versions*): what a member
    /// checks a received pinned binary by
    #[cfg(unix)]
    #[command(hide = true)]
    FleetHello,
    /// The web dashboard's server, a client of the running daemon: the page
    /// and its API, behind paired devices
    #[cfg(unix)]
    #[command(hide = true)]
    ServeWeb {
        /// The port to listen on
        #[arg(long, default_value_t = web_server::serve::DEFAULT_PORT)]
        port: u16,
        /// Where it is reached, a listener each (repeat, or a comma list):
        /// `local` (127.0.0.1), `network` (the LAN address) or
        /// `tailscale` (its own tailnet node)
        #[arg(long, value_enum, value_delimiter = ',', required = true)]
        reach: Vec<daemon_config::WebReach>,
        /// Exit when stdin ends (the daemon's child: it holds the other end)
        #[arg(long, hide = true)]
        exit_with_stdin: bool,
    },
    /// Register remote hosts (over ssh) whose sandboxes this one manages
    /// (docs/architecture/daemon/machines.md)
    #[cfg(unix)]
    Machine {
        #[command(subcommand)]
        cmd: MachineCommand,
    },
    /// Store a credential's secret on this host (its home) and approve the
    /// claim it is for (docs/reference/credentials-cli.md)
    ///
    /// By the claim's login methods: the device flow or a browser login
    /// (OAuth), or paste from stdin, unechoed on a terminal or piped
    /// (`login sentry-work < token`).
    #[cfg(unix)]
    Login {
        /// The credential's name in credentials.toml (`sentry-work`); a
        /// built-in claim's kind (`anthropic`) logs in to that claim.
        /// `<credential>@<profile>` (`anthropic@personal`) logs in the
        /// secret only that profile uses; a bare name asks which profile on
        /// a terminal when several are known
        credential: String,
        /// The feature whose claim to approve: an OCI ref, or a local folder
        /// (`./…`, `../…`, `/…`, from the current dir); one wiring a built-in
        /// claim logs in to the built-in. Without it: the built-in claim
        /// --kind or the name is, else the claim version pending for the
        /// credential, else the secret only
        #[arg(long, value_name = "REF")]
        feature: Option<String>,
        /// The claim's kind, when the feature claims several; a built-in's
        /// (`anthropic`) picks that claim
        #[arg(long)]
        kind: Option<String>,
        /// Going away: a profile a new credential is granted to (repeatable;
        /// none: every profile); on an existing credential, one is read as
        /// `<credential>@<profile>`
        #[arg(long = "profile", value_name = "PROFILE")]
        profiles: Vec<String>,
        /// The credential's shared secret: it reaches the profiles its
        /// `profiles` grants (a new credential: every profile), except those
        /// holding their own `<credential>@<profile>` secret
        #[arg(long = "shared")]
        shared_secret: bool,
        /// Approve the claim, and with --broad a broad credential, without
        /// asking (required off a terminal; a built-in claim is never asked)
        #[arg(long)]
        yes: bool,
        /// A new broad credential: it takes the claim's broad tokens (gh's
        /// own `gho_…`), which reach every repo your account can access, by
        /// the claim's broad logins or paste
        #[arg(long)]
        broad: bool,
        /// An org a new credential reaches, by slug, checked with the token
        /// (repeatable; for a claim with an org fence, whose org routes a
        /// credential naming none refuses)
        #[arg(long = "org", value_name = "SLUG")]
        orgs: Vec<String>,
        /// The login method, one the claim lists (default: the first listed
        /// of device, browser, paste on a terminal; paste, device, browser
        /// off one; browser only where a browser opens)
        #[arg(long, value_parser = ["paste", "device", "browser"])]
        method: Option<String>,
        /// Log in to this OAuth app instead of the claim's (an app you own)
        #[arg(long, value_name = "ID")]
        client_id: Option<String>,
        /// The user or org a pasted token's creation page prefills as its
        /// resource owner
        #[arg(long, value_name = "USER|ORG")]
        owner: Option<String>,
    },
    /// This host's credentials: list them, approve claim versions, answer
    /// permission requests, revoke (docs/reference/credentials-cli.md)
    #[cfg(unix)]
    Access {
        #[command(subcommand)]
        cmd: AccessCommand,
    },
    /// The web dashboard: its server, run by the daemon, its paired devices
    /// and the pairing requests waiting for their code
    /// (docs/reference/web-cli.md)
    #[cfg(unix)]
    Web {
        #[command(subcommand)]
        cmd: WebCommand,
    },
    /// What a sandbox changed in your checkouts' .git that devsandbox set
    /// aside, and your answer to each: keep it as yours, or leave it set aside
    Guard {
        #[command(subcommand)]
        cmd: GuardCommand,
    },
}

#[derive(Clone, Subcommand)]
enum GuardCommand {
    /// List every set-aside item, newest first: its id, instance, path,
    /// time, findings, and what was put back in its place
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Record what an item's findings named as yours and put the item back
    /// (refused when its path changed since the guard put back its copy)
    Keep {
        /// The item's id (`G-…`, as `guard ls` lists them)
        id: String,
    },
    /// Leave an item set aside: you didn't make that change, so devsandbox
    /// stops asking about it
    Dismiss {
        /// The item's id (`G-…`, as `guard ls` lists them)
        id: String,
    },
}

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum AccessCommand {
    /// List credentials: grant, token kind and expiry (never the value),
    /// claim versions, and the instances here that take each
    Ls {
        /// Only this credential
        credential: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a credential (its secrets and entry) or one of its secrets,
    /// drop one claim version of it, or drop the rule or kept answer a
    /// permission request left
    Revoke {
        /// The credential's name in credentials.toml, one of its profile
        /// secrets (`<credential>@<profile>`), or a request id (`R-…`)
        credential: String,
        /// Drop only this approved or pending version (a prefix of it)
        #[arg(long)]
        version: Option<String>,
        /// Drop only the credential's shared secret, keeping its entry,
        /// approvals and profile secrets
        #[arg(long = "shared")]
        shared_secret: bool,
        /// Revoke without asking (required off a terminal)
        #[arg(long)]
        yes: bool,
    },
    /// Approve a permission request a sandbox's call is waiting on, or the
    /// claim version pending for a credential (after its diff against the
    /// latest approved one; the secret stays)
    Approve {
        /// A request id (`R-…`, as `access pending` lists them), or the
        /// credential's name in credentials.toml
        credential: String,
        /// The pending claim version (a prefix of it), when there are
        /// several; not for a request
        #[arg(long)]
        version: Option<String>,
        /// Approve a claim version without asking (required off a terminal);
        /// a request is approved as named
        #[arg(long)]
        yes: bool,
        /// How long a request's approval lasts: once (the waiting calls), the
        /// instance (until its `rm`), or always (a rule for the sandbox)
        #[arg(long = "for", value_name = "WHEN", value_parser = ["once", "instance", "always"])]
        for_: Option<String>,
        /// The credential a login request on a new credential creates
        /// (default: the one it names); only for such a request
        #[arg(long, value_name = "CREDENTIAL")]
        name: Option<String>,
    },
    /// List the permission requests waiting for an answer: which instance
    /// asks for which credential, scope and repo, the call, and whether a
    /// call is held on it now
    Pending {
        #[arg(long)]
        json: bool,
    },
    /// Deny a permission request: the instance's matching calls are refused
    /// until `access revoke <request>` (a login request's deny stores
    /// nothing and is not kept)
    Deny {
        /// The request id (`R-…`, as `access pending` lists them)
        request: String,
    },
    /// Drop a repo from a folder's recorded GitHub fence (narrow only);
    /// its instances take it at their next start or rebuild
    Forget {
        /// The folder (a sandbox's `folder` or `folders` entry)
        folder: PathBuf,
        /// `owner/repo`, or its GitHub URL
        repo: String,
    },
}

#[derive(Clone, Subcommand)]
enum InstallCommand {
    /// Download gVisor and register it, so sandboxes with `isolation =
    /// "gvisor"` run here
    ///
    /// Linux only, x86_64 and aarch64. For rootless podman it writes files of
    /// yours only. For docker it runs one script with sudo, shown before it
    /// asks, and reloads docker, which leaves running containers alone.
    /// Running it again updates it to the version this devsandbox pins, or
    /// does nothing.
    ///
    ///     devsandbox install gvisor
    ///     devsandbox install gvisor --runtime podman
    ///     devsandbox install gvisor --remove
    Gvisor {
        /// The runtime to set it up for; default: the one sandboxes use here
        /// (`DEVSANDBOX_RUNTIME`, else docker)
        #[arg(long, value_name = "docker|podman", value_parser = runtime::Runtime::from_key)]
        runtime: Option<runtime::Runtime>,
        /// Take away what this installed; refused while a container uses it
        #[arg(long)]
        remove: bool,
        /// Do it without asking
        #[arg(short, long)]
        yes: bool,
    },
    /// Install what the sandboxes of this config need here and don't have
    ///
    /// gVisor for those with `isolation = "gvisor"`, on the runtime each one
    /// uses. On Linux, bubblewrap for those with `isolation = "none"`, and
    /// on Ubuntu 24.04 the AppArmor profile it needs. It lists what is
    /// missing, then asks for each, showing any script it runs with sudo.
    /// What it can't set up is named with why, and it then fails.
    Deps {
        /// Do it without asking
        #[arg(short, long)]
        yes: bool,
        #[arg(long, hide = true, value_enum, value_delimiter = ',')]
        only: Vec<deps::Dep>,
    },
}

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum WebCommand {
    /// Have the daemon run the web dashboard's server, now and whenever it
    /// starts, and print where to reach it
    Start {
        /// The port to listen on (saved; 7690 until set; the next free one
        /// above while it is taken)
        #[arg(long)]
        port: Option<u16>,
        /// Where it is reached, any combination (repeat, or a comma list):
        /// `local` (this machine, 127.0.0.1), `network` (plain HTTP on the
        /// LAN address only) or `tailscale` (HTTPS on your tailnet, as its
        /// own device `devsandbox-<machine>`). Saved for the next starts;
        /// without it, the saved set, or with none saved `tailscale` once
        /// that device has logged in, else `local`
        #[arg(long, value_enum, value_delimiter = ',')]
        reach: Vec<daemon_config::WebReach>,
        #[arg(long)]
        json: bool,
    },
    /// Stop the web dashboard's server, and keep it stopped when the daemon
    /// starts again
    Stop {
        #[arg(long)]
        json: bool,
    },
    /// Whether the web dashboard's server runs, where to reach it, and why
    /// not
    Status {
        #[arg(long)]
        json: bool,
    },
    /// List the paired devices: id, name, when each paired and was last seen
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Rename a paired device
    Rename {
        /// The device's id (`D-…`, as `web devices` lists them) or its name
        device: String,
        /// Its new name
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Change what a paired device may do
    ///
    ///     devsandbox web set D-7Q2M9XK4TB0D --host-terminals on
    Set {
        /// The device's id (`D-…`, as `web devices` lists them) or its name
        device: String,
        /// Let (on) its browser open terminals in this host's instances with
        /// `isolation = "none"`: a shell on this host as you, inside the OS's
        /// sandbox. Never in one with `os-sandbox = false`. Off at pairing;
        /// off hangs up what it has open
        #[arg(long, action = clap::ArgAction::Set, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
        host_terminals: bool,
        #[arg(long)]
        json: bool,
    },
    /// Revoke a paired device: its browser is let in no more
    Revoke {
        /// The device's id (`D-…`, as `web devices` lists them) or its name
        device: String,
        #[arg(long)]
        json: bool,
    },
    /// List the devices asking to pair: id, name, address, age (never
    /// their code)
    Pending {
        #[arg(long)]
        json: bool,
    },
    /// Pair the device showing this code
    Approve {
        /// The 6 digits the device shows (`482913` or `482 913`)
        code: String,
        #[arg(long)]
        json: bool,
    },
    /// Deny a pairing request
    Deny {
        /// The code the device shows, or the request's id (`P-…`, as
        /// `web pending` lists them)
        request: String,
        #[arg(long)]
        json: bool,
    },
}

const NAME_HELP: &str = "Instance name, sandbox config name, or repository folder name; \
     `<machine>/<name>` for a machine's, `@/<name>` for this host's (a bare name is looked up on every machine); \
     omitted on a terminal: picked from a list";

const CONTAINER_NAME_HELP: &str = "Instance name, sandbox config name, repository folder name, or devsandbox \
     container name (service containers included); `<machine>/<name>` for a machine's, `@/<name>` for this \
     host's (a bare container name is this host's)";

const DETACH_HELP: &str = "Return once the instance is registered (its name is printed); the build \
     goes on in devsandbox serve. `devsandbox logs --build <name> --follow` follows it";

const REPROBE_HELP: &str = "Probe the runtime's user-namespace mode again (rootful, rootless, VM-backed) \
     with a throwaway container, instead of the cached result";

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum ServeCommand {
    /// Start the daemon at login, keep-alive: a systemd user unit (Linux) or
    /// a LaunchAgent (macOS). Run again to refresh its PATH and runtime env
    Install,
    /// Stop the daemon `serve install` manages and remove its unit
    Uninstall,
}

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum MachineCommand {
    /// Register a machine: an ssh target running devsandbox
    ///
    /// Adding a machine means trusting it: whoever controls it can act as
    /// you in its containers (your ssh agent reaches it only with --agent),
    /// and its devsandbox socket is as powerful as docker.sock.
    ///
    /// Its config roots are the ones its own daemon lists (its configs, and
    /// those `devsandbox machine roots add` there names); add picks none.
    ///
    /// When the machine has no devsandbox or another version, add offers to
    /// copy this one there (to ~/.local/bin/devsandbox when missing, in
    /// place when updating); off a TTY it fails unless --auto-install.
    ///
    /// The machine's key fingerprint is shown to confirm (compare it with
    /// `devsandbox machine key` run there); off a TTY it fails unless --yes.
    ///
    /// Both ends end up in one fleet: the machine joins this host's, this
    /// host joins the machine's, or (neither in one) a fleet of two with
    /// this host the control plane. Two different fleets are refused.
    ///
    ///     devsandbox machine add me@my-server
    ///
    ///     devsandbox machine add ssh://me@box:2200 --name box
    Add {
        /// What ssh takes (`me@host`, an ssh-config alias) or `ssh://[user@]host[:port]`
        target: String,
        /// The machine's name (default: its member name; renames it only while it joins a fleet)
        #[arg(long)]
        name: Option<String>,
        /// Grant this host's ssh-agent to the machine, by its member key (off by default; see `machine set`)
        #[arg(long)]
        agent: bool,
        /// Make the machine the control plane of the new fleet (neither end in a fleet yet; in one, only if it already is the control plane)
        #[arg(long)]
        control_plane: bool,
        /// Install or update devsandbox on the machine without asking (copies this binary)
        #[arg(long)]
        auto_install: bool,
        /// Take the machine's key without asking to confirm its fingerprint
        #[arg(long)]
        yes: bool,
        /// Let work the fleet places on the machine use this (repeatable or comma-separated: privileged, runtime-socket, host-network, global-services, dispatcher, inbox, initialize-command, publish, gpus); any --allow* skips the question
        #[arg(long, value_name = "ALLOWANCE", value_delimiter = ',', value_parser = commands::machine::parse_allowance)]
        allow: Vec<&'static str>,
        /// Let binds and build contexts use this path on the machine (absolute)
        #[arg(long, value_name = "PATH")]
        allow_bind: Vec<String>,
        /// Let a config read this env var of the machine's with `${localEnv:NAME}`
        #[arg(long, value_name = "NAME")]
        allow_local_env: Vec<String>,
    },
    /// List the registered machines
    Ls {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Change a machine's settings (registered, inbound or routed)
    ///
    ///     devsandbox machine set my-server --agent on
    ///
    ///     devsandbox machine set my-server --host-terminals on
    Set {
        name: String,
        /// Grant (on) or withdraw (off) this host's ssh-agent for the machine, by its member key
        #[arg(long, required_unless_present = "host_terminals", action = clap::ArgAction::Set, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
        agent: Option<bool>,
        /// Let (on) the machine open terminals and run `exec` in this host's
        /// instances with `isolation = "none"`: a shell on this host as you,
        /// inside the OS's sandbox. Never in one with `os-sandbox = false`.
        /// Off by default; off hangs up what it has open
        #[arg(long, action = clap::ArgAction::Set, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
        host_terminals: Option<bool>,
    },
    /// Copy this devsandbox over a registered machine's, when its build differs
    ///
    /// Replaces the devsandbox the machine's `command` names (ssh, as at
    /// `machine add`; on the same platform only), then the daemon there
    /// hands off to the copy and this host's link to the machine redials
    /// onto it. Asks first on a TTY; off one it fails unless --yes.
    ///
    ///     devsandbox machine upgrade my-server
    Upgrade {
        name: String,
        /// Replace it without asking
        #[arg(long)]
        yes: bool,
    },
    /// Drop this host's link to a registered machine (it stays a fleet member; nothing on it changes)
    Unlink { name: String },
    /// Take a machine out of the fleet; this host's own name leaves it
    ///
    /// On the fleet's authority it revokes the machine's key, sends the
    /// change to the machines it links to, then the control plane removes it: the
    /// machine clears its control plane and drops its links, every other member the
    /// control plane reaches forgets it. On another member it's proposed to the
    /// authority (linked directly), approved there with `machine approve`.
    /// Each outcome is printed; an unreachable machine or member is
    /// reported, not an error.
    ///
    ///     devsandbox machine rm my-server
    Rm { name: String },
    /// Make a member of the fleet its control plane
    ///
    /// The role moves, links stay. On the fleet's authority it's signed at
    /// once and sent to the machines it links to; each then redials saying
    /// the new control plane, and a member not reached learns it on its next link.
    /// On another member it's proposed to the authority, approved there
    /// with `machine approve`. The member needn't be reachable, so a dead
    /// control plane can be replaced.
    ///
    ///     devsandbox machine control-plane my-server
    ControlPlane { name: String },
    /// List the membership changes proposed to this host, the fleet's
    /// authority, waiting for `machine approve` or `machine deny`
    ///
    ///     devsandbox machine pending
    Pending,
    /// Sign a proposed membership change here (the authority) and run it
    ///
    ///     devsandbox machine approve 3
    Approve { id: u64 },
    /// Drop a proposed membership change, signing nothing
    ///
    ///     devsandbox machine deny 3
    Deny { id: u64 },
    /// Show or set what other machines reach on this host (its fleet trust)
    ///
    /// `worker` (the default): this host's own roots and its fleet root,
    /// placed work under the worker policy. `full`: its whole API, as a
    /// local client has it (any root, any path, no worker policy, the control plane's
    /// dev builds taken). Only ever set here, on this host.
    ///
    ///     devsandbox machine trust full
    Trust {
        #[arg(value_name = "worker|full", value_parser = commands::machine::parse_trust)]
        trust: Option<serve::fleet::member::Trust>,
    },
    /// Show or change the config roots this host shows the fleet besides
    /// those it has instances in (its picked roots)
    ///
    /// Under `worker` trust, other machines reach only this host's own
    /// roots: those its instances are in, plus these. Without a subcommand,
    /// lists the picked roots.
    ///
    ///     devsandbox machine roots add ~/sandboxes
    Roots {
        #[command(subcommand)]
        cmd: Option<RootsCommand>,
    },
    /// Show or change what work other machines place here may ask of this
    /// host (its worker policy's allowances, `[allow]` in member.toml)
    ///
    /// Every allowance is off unless set; none applies under `full` trust.
    /// Only ever set here, on this host: no other machine sets them.
    /// Without flags, lists them.
    ///
    ///     devsandbox machine allow --gpus on --bind-add ~/datasets
    Allow {
        #[command(flatten)]
        allow: AllowArgs,
    },
    /// Show this host's member key and its fingerprint, or rotate it
    ///
    /// Prints `<name> ed25519:<hex>`, then the fingerprint to compare with
    /// what another machine shows for this one, and a pending rotation's
    /// next key. The key (`member.key`, next to `member.toml`) is made on
    /// first use.
    ///
    ///     devsandbox machine key
    Key {
        #[command(subcommand)]
        cmd: Option<KeyCommand>,
    },
}

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum KeyCommand {
    /// Replace this host's member key with a new one, countersigned by it
    ///
    /// On the fleet's authority the change is signed at once and sent to
    /// the machines it links to; this host then signs and proves with the
    /// new key. On another member it's proposed to the authority (linked
    /// directly), approved there with `machine approve`; this host keeps
    /// its key until the signed change reaches it. Running it again while
    /// one is pending proposes the same new key again.
    ///
    ///     devsandbox machine key rotate
    Rotate,
}

#[cfg(unix)]
#[derive(Clone, clap::Args)]
struct AllowArgs {
    /// Run privileged containers
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    privileged: Option<bool>,
    /// Bind a container runtime's socket
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    runtime_socket: Option<bool>,
    /// Use the host's network (`--network host`, run or build)
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    host_network: Option<bool>,
    /// Run `scope = "global"` services
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    global_services: Option<bool>,
    /// Use a `dispatcher` (children created on this host)
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    dispatcher: Option<bool>,
    /// Open Inbox threads on this host (`inbox = true`)
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    inbox: Option<bool>,
    /// Run `initializeCommand` (on this host, outside any container)
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    initialize_command: Option<bool>,
    /// Publish ports beyond loopback
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    publish: Option<bool>,
    /// Use this host's NVIDIA GPUs
    #[arg(long, value_name = "on|off", value_parser = commands::machine::parse_on_off)]
    gpus: Option<bool>,
    /// Let binds and build contexts use this host path (`~` is this host's home, relative paths are against the current directory)
    #[arg(long, value_name = "PATH")]
    bind_add: Vec<String>,
    /// Drop an allowed host path
    #[arg(long, value_name = "PATH")]
    bind_rm: Vec<String>,
    /// Let a config read this host's env var with `${localEnv:NAME}`
    #[arg(long, value_name = "NAME")]
    local_env_add: Vec<String>,
    /// Drop an allowed env var
    #[arg(long, value_name = "NAME")]
    local_env_rm: Vec<String>,
}

#[cfg(unix)]
impl AllowArgs {
    fn change(self) -> commands::machine::AllowChange {
        let flags = [
            ("privileged", self.privileged),
            ("runtime_socket", self.runtime_socket),
            ("host_network", self.host_network),
            ("global_services", self.global_services),
            ("dispatcher", self.dispatcher),
            ("inbox", self.inbox),
            ("initialize_command", self.initialize_command),
            ("publish", self.publish),
            ("gpus", self.gpus),
        ];
        commands::machine::AllowChange {
            flags: flags.into_iter().filter_map(|(key, on)| on.map(|on| (key, on))).collect(),
            bind_add: self.bind_add,
            bind_rm: self.bind_rm,
            local_env_add: self.local_env_add,
            local_env_rm: self.local_env_rm,
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Subcommand)]
enum RootsCommand {
    /// Pick roots: existing directories (`~` is this host's home, relative
    /// paths are against the current directory)
    Add {
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Drop picked roots (a directory that no longer exists too)
    Rm {
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
}

type ThreadArg = commands::inbox::ThreadArg;

#[derive(Clone, Subcommand)]
enum InboxCommand {
    /// List threads, last change first
    Ls {
        /// Which threads
        #[arg(long, default_value = "all", value_parser = ["needs-you", "active", "done", "all"])]
        view: String,
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show a thread: header, then its feed newest first
    Show {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
        /// Output JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Reply to a thread's owner
    Reply {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
        /// The reply; `-` reads it from stdin
        text: String,
    },
    /// Press one of a thread's actions (by its id)
    Act {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
        action: String,
    },
    /// Submit the form of one of a thread's messages
    Submit {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
        /// The message holding the form
        message: String,
        /// Answers as a JSON object of question id -> answer (any subset:
        /// the draft and the defaults fill in the rest); read from stdin
        /// when absent
        #[arg(long, value_name = "ANSWERS")]
        json: Option<String>,
    },
    /// Mark a thread done
    Done {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
    },
    /// Reopen a done thread
    Reopen {
        /// `<owner>/<key>` or a thread id
        #[arg(value_parser = ThreadArg::parse)]
        thread: ThreadArg,
    },
}

#[derive(Clone, Subcommand)]
enum ServiceCommand {
    /// Recreate a service's container(s) from the current config and rewire
    /// every running sandbox that references it (no sandbox restart)
    Rebuild {
        /// Service name from devsandboxes.toml
        name: String,
    },
    /// List the services defined in devsandboxes.toml
    Ls {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    commands::run::os_sandbox::enter_if_asked();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            if let Some(usage) = e.downcast_ref::<clap::Error>() {
                let _ = usage.print();
                return std::process::ExitCode::from(2);
            }
            if let Some(missing) = e.downcast_ref::<deps::Missing>() {
                deps::report(&missing.deps);
            }
            eprintln!("{} {e:?}", style::Style::stderr().paint(style::Role::Danger, "Error:"));
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    #[cfg(unix)]
    credentials::host_logins::drop_inherited();
    exe::own_build_stamp();
    #[cfg(unix)]
    commands::run::host_session::supervise_if_asked();
    let cli = Cli::parse();
    deps::take_report_file(cli.in_process);
    style::set_choice(cli.color);
    #[cfg(unix)]
    commands::run::os_sandbox::refuse_inside()?;
    #[cfg(unix)]
    if cli.in_process {
        serve::client::set_in_process();
    }

    match config::migrate_legacy(&cli.dir) {
        Ok(Some(new)) => eprintln!("devsandbox: renamed config.toml to {}", new.display()),
        Ok(None) => {}
        Err(e) => eprintln!("devsandbox: {}", style::Style::stderr().lines(&format!("warning: {e:#}"))),
    }

    let Some(command) = cli.command else {
        if cli.machine.is_some() {
            anyhow::bail!("--machine isn't for the dashboard");
        }
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            #[cfg(unix)]
            return tui::dashboard(&cli.dir, cli.open_request);
            #[cfg(not(unix))]
            anyhow::bail!("the dashboard needs devsandbox serve (unix only for now)");
        }
        Cli::command().print_help()?;
        std::process::exit(2);
    };

    let json = matches!(command, Command::Run { json: true, .. });
    let asking = commands::guard::asks(std::io::stdin().is_terminal(), std::io::stderr().is_terminal(), json, cli.in_process);
    if asking {
        git_guard::ask_after();
    }
    let settle = |ok: bool| match (asking, ok) {
        (false, _) => {}
        (true, true) => commands::guard::ask_noted(),
        (true, false) => commands::guard::tell_noted(),
    };

    let (command, machine) = commands::target::fill(&cli.dir, cli.machine.clone(), cli.in_process, command)?;

    #[cfg(unix)]
    let machines = if cli.in_process { Vec::new() } else { serve::machines::cli::machine_names() };
    #[cfg(unix)]
    let command = match serve::machines::cli::route(machine.as_deref(), cli.in_process, &machines, command)? {
        serve::machines::cli::Routed::Here(command) => command,
        serve::machines::cli::Routed::Exit(code) => std::process::exit(code),
        serve::machines::cli::Routed::Port { entry, root, name, service, address, ports } => {
            return commands::port::port_remote(entry, root, name, service, address, ports);
        }
    };
    #[cfg(not(unix))]
    if machine.is_some() {
        anyhow::bail!("--machine needs devsandbox serve (unix only for now)");
    }
    #[cfg(unix)]
    let fed = serve::verbs_client::Fed { machines: !machines.is_empty(), machine: machine.clone() };
    #[cfg(unix)]
    let (command, fallback) = match serve::verbs_client::from_command(&command, machine.as_deref()).filter(|_| !cli.in_process) {
        Some(verb) => {
            let detached = verb.detach();
            match serve::verbs_client::run(&cli.dir, verb, &fed)? {
                serve::verbs_client::Done::Exit(code) => {
                    if serve::verbs_client::asks_after(code, detached) {
                        settle(true);
                    }
                    std::process::exit(code)
                }
                serve::verbs_client::Done::InProcess(why) => {
                    serve::client::set_in_process();
                    (serve::machines::cli::localize(command)?, Some(why))
                }
            }
        }
        None => (command, None),
    };
    #[cfg(not(unix))]
    let fallback: Option<String> = None;
    let in_process = cli.in_process || fallback.is_some();
    let detach_refused = || detach_needs_daemon(cli.in_process, fallback.as_deref());

    let result = deps::go_on_once_installed(
        || dispatch(command.clone(), &cli.dir, in_process, &detach_refused, &settle),
        |missing| asking && offer_install(&cli.dir, missing),
    );
    settle(result.is_ok());
    result
}

#[cfg(unix)]
fn offer_install(dir: &std::path::Path, missing: &[deps::Dep]) -> bool {
    commands::install::offer(dir, missing)
}

#[cfg(not(unix))]
fn offer_install(_: &std::path::Path, _: &[deps::Dep]) -> bool {
    false
}

fn dispatch(
    command: Command,
    dir: &std::path::Path,
    in_process: bool,
    detach_refused: &dyn Fn() -> anyhow::Error,
    settle: &dyn Fn(bool),
) -> Result<()> {
    match command {
        Command::Ls { json } => commands::ls::ls(dir, json),
        Command::Ps { all, json } => commands::ps::ps(dir, all, json),
        Command::Run { sandbox, name, branch, base, profile, placement, env, dispatcher, json, reprobe, detach, place, fail_on_ask, no_host } => {
            if detach {
                return Err(detach_refused());
            }
            if place {
                crate::note!("--place needs devsandbox serve to ask the control plane: running here");
            }
            let json_out = json.then(json_stdout::JsonStdout::capture).transpose()?;
            build_log::enable();
            let unapproved = match (fail_on_ask, !json && std::io::stdin().is_terminal()) {
                (true, _) => commands::run::Unapproved::FailOnAsk,
                (false, true) => commands::run::Unapproved::Ask,
                (false, false) => commands::run::Unapproved::Refuse,
            };
            let extras = commands::run::RunExtras { reprobe, env, dispatcher, profile, placement, unapproved, no_host: no_host || place };
            let result = commands::run::run(dir, sandbox, name, branch, base, extras);
            if let (None, Ok(Some(key))) = (&json_out, &result) {
                println!("{key}");
            }
            commands::autostart::autostart(dir);
            #[cfg(unix)]
            if matches!(result, Ok(Some(_))) && !in_process {
                serve::client::ensure_running("cli");
            }
            if let Err(e) = &result
                && e.is::<commands::run::NeedsApproval>()
            {
                eprintln!("Error: {e}");
                settle(false);
                std::process::exit(commands::rm::NEEDS_ANSWER_EXIT);
            }
            match (result?, json_out) {
                (Some(key), Some(out)) => out.emit(&commands::run::run_record_json(&key)?),
                (None, Some(_)) => anyhow::bail!("no instance created"),
                (_, None) => Ok(()),
            }
        }
        Command::Rebuild { name, all, force, reprobe, detach } => {
            if detach {
                return Err(detach_refused());
            }
            build_log::enable();
            let result = commands::rebuild::rebuild(dir, name, all, force, reprobe);
            commands::autostart::autostart(dir);
            #[cfg(unix)]
            if result.is_ok() && !in_process {
                serve::client::ensure_running("cli");
            }
            result
        }
        Command::Rename { name: Some(name), new_name: Some(new_name) } => commands::rename::rename(&name, &new_name),
        Command::Rename { .. } => unreachable!("commands::target fills rename's names"),
        Command::Profile { name, profile } => commands::profile::profile(&name, profile.as_deref()),
        Command::Rm { name, delete_branch, keep_branch, force, fail_on_ask } => {
            let name = name.expect("commands::target fills rm's name");
            let result = commands::rm::rm(&name, rm_branch_flag(delete_branch, keep_branch), force, fail_on_ask);
            match result {
                Err(e) if e.is::<commands::rm::NeedsAnswer>() => {
                    eprintln!("Error: {e:?}");
                    settle(false);
                    std::process::exit(commands::rm::NEEDS_ANSWER_EXIT);
                }
                result => result,
            }
        }
        Command::Stop { name, all, no_host } => commands::stop::stop(name, all, no_host),
        Command::Start { name, all, detach, no_host } => {
            if detach {
                return Err(detach_refused());
            }
            build_log::enable();
            let result = commands::start::start(dir, name, all, no_host);
            commands::autostart::autostart(dir);
            #[cfg(unix)]
            if result.is_ok() && !in_process {
                serve::client::ensure_running("cli");
            }
            result
        }
        Command::Gc { force } => commands::services::gc(dir, force),
        Command::Service { cmd } => match cmd {
            ServiceCommand::Rebuild { name } => commands::services::rebuild(dir, &name),
            ServiceCommand::Ls { json } => commands::services::ls(dir, json),
        },
        Command::Inbox { cmd } => {
            use commands::inbox::{self, Mutation};
            match cmd {
                InboxCommand::Ls { view, json } => inbox::ls(&view, json),
                InboxCommand::Show { thread, json } => inbox::show(&thread, json),
                InboxCommand::Reply { thread, text } => inbox::mutate(&thread, Mutation::Reply(inbox::reply_text(&text)?)),
                InboxCommand::Act { thread, action } => inbox::mutate(&thread, Mutation::Act(action)),
                InboxCommand::Submit { thread, message, json } => {
                    let answers = inbox::submit_answers(json.as_deref())?;
                    inbox::mutate(&thread, Mutation::Submit { message, answers })
                }
                InboxCommand::Done { thread } => inbox::mutate(&thread, Mutation::Done),
                InboxCommand::Reopen { thread } => inbox::mutate(&thread, Mutation::Reopen),
            }
        }
        Command::Logs { name, lines, build, follow } => {
            if build {
                commands::logs::build_log(&name, follow)
            } else {
                commands::logs::logs(&name, lines)
            }
        }
        Command::Inspect { name, json } => commands::inspect::inspect(&name, json),
        Command::Vscode { name, goto, allow_credential_leak } => {
            commands::vscode::vscode(dir, &name, goto.as_ref(), allow_credential_leak)
        }
        Command::Done { name } => commands::done::done(&name, true),
        Command::Undone { name } => commands::done::done(&name, false),
        Command::Fetch { name } => {
            #[cfg(unix)]
            {
                commands::fetch::fetch(&name)
            }
            #[cfg(not(unix))]
            {
                let _ = name;
                anyhow::bail!("`devsandbox fetch` needs devsandbox serve, which is unix-only for now")
            }
        }
        Command::Endpoint { no_start, listen, instance, name } => {
            #[cfg(unix)]
            {
                commands::endpoint::endpoint(&instance, &name, !no_start, listen.as_deref())
            }
            #[cfg(not(unix))]
            {
                let _ = (no_start, listen, instance, name);
                anyhow::bail!("endpoints off unix: {NOT_SUPPORTED_YET}")
            }
        }
        Command::Update { name, args } => commands::update::update(dir, &name, &args),
        Command::Install { cmd: InstallCommand::Gvisor { runtime, remove, yes } } => {
            #[cfg(unix)]
            {
                commands::install::gvisor(runtime, remove, yes)
            }
            #[cfg(not(unix))]
            {
                let _ = (runtime, remove, yes);
                anyhow::bail!("gVisor runs on Linux only")
            }
        }
        Command::Install { cmd: InstallCommand::Deps { yes, only } } => {
            #[cfg(unix)]
            {
                commands::install::deps(dir, &only, yes)
            }
            #[cfg(not(unix))]
            {
                let _ = (yes, only);
                anyhow::bail!("`devsandbox install deps` on Windows: {NOT_SUPPORTED_YET}")
            }
        }
        Command::Exec { interactive, tty, attach, sessions, end, session, service, reserve_255, from_elsewhere, name, command } => {
            use commands::exec::Exec;
            let what = match (&attach, sessions, &end, &service) {
                (_, _, _, Some(service)) => Exec::Service { service, command: &command },
                (Some(id), _, _, _) => Exec::Attach(id.as_deref()),
                (None, true, _, _) => Exec::Sessions,
                (None, false, Some(id), None) => Exec::End(id),
                (None, false, None, None) => Exec::Run { interactive, tty, command: &command, session: session.as_deref() },
            };
            commands::exec::exec(&name.expect("commands::target fills exec's name"), what, from_elsewhere, reserve_255)
        }
        Command::Port { name, service, address, ports } => {
            #[cfg(unix)]
            {
                commands::port::port(dir.to_path_buf(), name, service, address, ports)
            }
            #[cfg(not(unix))]
            {
                let _ = (name, service, address, ports);
                anyhow::bail!("port forwarding is unix-only for now")
            }
        }
        #[cfg(unix)]
        Command::Serve { cmd, keep_alive, socket_dir } => match cmd {
            None => serve::daemon::serve(socket_dir, keep_alive),
            Some(ServeCommand::Install) => serve::install::install_cli(),
            Some(ServeCommand::Uninstall) => serve::install::uninstall_cli(),
        },
        #[cfg(unix)]
        Command::Api { stdio: _, client, sentinel } => std::process::exit(serve::relay::stdio(&client, sentinel)?),
        #[cfg(unix)]
        Command::FleetLink { peer } => commands::fleet_link::fleet_link_peer(&peer),
        #[cfg(unix)]
        Command::FleetHello => {
            println!("{}", serve::fleet::update::HELLO);
            Ok(())
        }
        #[cfg(unix)]
        Command::ServeWeb { port, reach, exit_with_stdin } => {
            web_server::serve::run(&reach, port, exit_with_stdin)
        }
        #[cfg(unix)]
        Command::Machine { cmd } => match cmd {
            MachineCommand::Add { target, name, agent, control_plane, auto_install, yes, allow, allow_bind, allow_local_env } => {
                let allow = commands::machine::AddAllow { flags: allow, binds: allow_bind, local_env: allow_local_env };
                commands::machine::add(&target, name.as_deref(), agent, control_plane, auto_install, yes, &allow)
            }
            MachineCommand::Ls { json } => commands::machine::ls(json),
            MachineCommand::Set { name, agent, host_terminals } => commands::machine::set(&name, agent, host_terminals),
            MachineCommand::Upgrade { name, yes } => commands::machine::upgrade(&name, yes),
            MachineCommand::Unlink { name } => commands::machine::unlink(&name),
            MachineCommand::Rm { name } => commands::machine::rm(&name),
            MachineCommand::ControlPlane { name } => commands::machine::control_plane(&name),
            MachineCommand::Pending => commands::machine::pending(),
            MachineCommand::Approve { id } => commands::machine::approve(id),
            MachineCommand::Deny { id } => commands::machine::deny(id),
            MachineCommand::Trust { trust } => commands::machine::trust(trust),
            MachineCommand::Key { cmd: None } => commands::machine::key(),
            MachineCommand::Key { cmd: Some(KeyCommand::Rotate) } => commands::machine::rotate_key(),
            MachineCommand::Roots { cmd } => commands::machine::roots(match cmd {
                None => commands::machine::RootsOp::Show,
                Some(RootsCommand::Add { paths }) => commands::machine::RootsOp::Add(paths),
                Some(RootsCommand::Rm { paths }) => commands::machine::RootsOp::Rm(paths),
            }),
            MachineCommand::Allow { allow } => commands::machine::allow(allow.change()),
        },
        #[cfg(unix)]
        Command::Login { credential, feature, kind, profiles, shared_secret, yes, method, client_id, owner, broad, orgs } => {
            commands::login::login(commands::login::Args {
                credential,
                feature,
                kind,
                profiles,
                shared_secret,
                dir: dir.to_path_buf(),
                yes,
                method,
                client_id,
                owner,
                broad,
                orgs,
            })
        }
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Approve { credential, version, yes, for_, name } } => {
            match commands::access::approve_route(&credential, version.as_deref(), for_.as_deref(), name.as_deref())? {
                Some(answer) => commands::access::decide(&credential, answer, name.as_deref()),
                None => commands::access::approve(&credential, version.as_deref(), yes),
            }
        }
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Pending { json } } => commands::access::pending(json),
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Deny { request } } => {
            commands::access::deny_route(&request)?;
            commands::access::decide(&request, broker::asks::Answer::Deny, None)
        }
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Ls { credential, json } } => {
            commands::access::ls(credential.as_deref(), json)
        }
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Forget { folder, repo } } => commands::access::forget(&folder, &repo),
        #[cfg(unix)]
        Command::Web { cmd } => match cmd {
            WebCommand::Start { port, reach, json } => commands::web::start(port, reach, json),
            WebCommand::Stop { json } => commands::web::stop(json),
            WebCommand::Status { json } => commands::web::status(json),
            WebCommand::Devices { json } => commands::web::devices(json),
            WebCommand::Rename { device, name, json } => commands::web::rename(&device, &name, json),
            WebCommand::Set { device, host_terminals, json } => commands::web::set(&device, host_terminals, json),
            WebCommand::Revoke { device, json } => commands::web::revoke(&device, json),
            WebCommand::Pending { json } => commands::web::pending(json),
            WebCommand::Approve { code, json } => commands::web::approve(&code, json),
            WebCommand::Deny { request, json } => commands::web::deny(&request, json),
        },
        Command::Guard { cmd: GuardCommand::Ls { json } } => commands::guard::ls(json),
        Command::Guard { cmd: GuardCommand::Keep { id } } => commands::guard::keep(&id),
        Command::Guard { cmd: GuardCommand::Dismiss { id } } => commands::guard::dismiss(&id),
        #[cfg(unix)]
        Command::Access { cmd: AccessCommand::Revoke { credential, version, shared_secret, yes } } => {
            if commands::access::revoke_route(&credential, version.as_deref(), shared_secret)? {
                commands::access::revoke_answer(&credential)
            } else {
                commands::access::revoke(dir, &credential, version.as_deref(), shared_secret, yes)
            }
        }
    }
}

fn detach_needs_daemon(in_process_flag: bool, fallback: Option<&str>) -> anyhow::Error {
    match fallback {
        Some(why) => anyhow::anyhow!("`-d` needs devsandbox serve: {why}"),
        None if cfg!(unix) && in_process_flag => anyhow::anyhow!("`-d` needs devsandbox serve, not --in-process"),
        None if cfg!(unix) => anyhow::anyhow!("`-d` needs devsandbox serve"),
        None => anyhow::anyhow!("`-d` needs devsandbox serve, which is unix-only for now"),
    }
}

pub(crate) fn missing_argument(verb: &str, args: &[&str], tip: Option<String>) -> anyhow::Error {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let mut cli = Cli::command();
    cli.build();
    let Some(cmd) = cli.find_subcommand_mut(verb) else {
        return anyhow::anyhow!("`{verb}` needs {}", args.join(" "));
    };
    let usage = cmd.render_usage();
    let mut e = clap::Error::new(ErrorKind::MissingRequiredArgument).with_cmd(cmd);
    e.insert(ContextKind::InvalidArg, ContextValue::Strings(args.iter().map(|a| a.to_string()).collect()));
    e.insert(ContextKind::Usage, ContextValue::StyledStr(usage));
    if let Some(tip) = tip {
        e.insert(ContextKind::Suggested, ContextValue::StyledStrs(vec![tip.into()]));
    }
    anyhow::Error::new(e)
}

fn rm_branch_flag(delete_branch: bool, keep_branch: bool) -> Option<bool> {
    match (delete_branch, keep_branch) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{detach_needs_daemon, rm_branch_flag, Cli, Command};

    fn rm_flag(args: &[&str]) -> Result<Option<bool>, clap::Error> {
        let cli = Cli::try_parse_from(["devsandbox", "rm", "web"].iter().chain(args))?;
        match cli.command {
            Some(Command::Rm { delete_branch, keep_branch, .. }) => {
                Ok(rm_branch_flag(delete_branch, keep_branch))
            }
            _ => panic!("not rm"),
        }
    }

    #[test]
    fn rm_branch_flags_parse_and_exclude_each_other() {
        assert_eq!(rm_flag(&[]).unwrap(), None);
        assert_eq!(rm_flag(&["--delete-branch"]).unwrap(), Some(true));
        assert_eq!(rm_flag(&["--keep-branch"]).unwrap(), Some(false));
        let err = rm_flag(&["--delete-branch", "--keep-branch"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn open_request_parses_for_the_dashboard_and_stays_out_of_help() {
        let cli = Cli::try_parse_from(["devsandbox", "-C", "/home/u/cfg", "--open-request", "R-1"]).unwrap();
        assert_eq!((cli.open_request.as_deref(), cli.command.is_none()), (Some("R-1"), true));
        assert_eq!(Cli::try_parse_from(["devsandbox"]).unwrap().open_request, None);
        let help = <Cli as clap::CommandFactory>::command().render_long_help().to_string();
        assert!(!help.contains("open-request"), "{help}");
    }

    #[test]
    fn detach_without_the_daemon_says_why() {
        let why = detach_needs_daemon(false, Some("no socket")).to_string();
        assert_eq!(why, "`-d` needs devsandbox serve: no socket");
        #[cfg(unix)]
        {
            assert_eq!(detach_needs_daemon(false, None).to_string(), "`-d` needs devsandbox serve");
            assert_eq!(detach_needs_daemon(true, None).to_string(), "`-d` needs devsandbox serve, not --in-process");
        }
    }

    #[cfg(unix)]
    #[test]
    fn fleet_link_parses() {
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        match parse(&["fleet-link", "--peer", "lap"]).unwrap().command {
            Some(Command::FleetLink { peer }) => assert_eq!(peer, "lap"),
            _ => panic!("not fleet-link --peer"),
        }
        assert!(parse(&["fleet-link"]).is_err(), "a peer is required");
        for gone in [&["fleet-link", "--worker", "w", "--root", "/r"][..], &["lend"], &["fleet", "join", "me@control_plane"]] {
            assert!(parse(gone).is_err(), "{gone:?}");
        }
        assert!(matches!(parse(&["fleet-hello"]).unwrap().command, Some(Command::FleetHello)));
    }

    #[cfg(unix)]
    #[test]
    fn serve_web_parses() {
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        use crate::daemon_config::WebReach::{Local, Network, Tailscale};
        assert!(parse(&["serve-web"]).is_err(), "at least one reach");
        match parse(&["serve-web", "--reach", "network"]).unwrap().command {
            Some(Command::ServeWeb { port, reach, exit_with_stdin }) => assert_eq!((port, reach, exit_with_stdin), (7690, vec![Network], false)),
            _ => panic!("not serve-web"),
        }
        match parse(&["--in-process", "serve-web", "--port", "7697", "--reach", "local", "--exit-with-stdin"]).unwrap().command {
            Some(Command::ServeWeb { port, reach, exit_with_stdin, .. }) => assert_eq!((port, reach, exit_with_stdin), (7697, vec![Local], true)),
            _ => panic!("not serve-web --port --reach"),
        }
        match parse(&["serve-web", "--reach", "local", "--reach", "network,tailscale"]).unwrap().command {
            Some(Command::ServeWeb { reach, .. }) => assert_eq!(reach, [Local, Network, Tailscale], "repeated, or a comma list"),
            _ => panic!("not serve-web --reach --reach"),
        }
        assert!(parse(&["serve-web", "--reach", "tailscale", "--tailnet-name", "mac.tail1.ts.net"]).is_err(), "no tailnet name: the node names itself");
        for written in crate::daemon_config::WebReach::ALL {
            match parse(&["serve-web", "--reach", written.as_str()]).unwrap().command {
                Some(Command::ServeWeb { reach, .. }) => assert_eq!(reach, [written], "the daemon's spawn names every reach as clap reads it"),
                _ => panic!("not serve-web --reach {written}"),
            }
        }
        assert!(parse(&["serve-web", "--reach", "everywhere"]).is_err());
        assert!(parse(&["serve-web", "--reach", "machine"]).is_err(), "`local` now, no alias");
        assert!(parse(&["serve-web", "--listen", "0.0.0.0"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn machine_upgrade_parses() {
        use super::MachineCommand;
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        let upgrade = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Machine { cmd: MachineCommand::Upgrade { name, yes } }) => (name, yes),
            _ => panic!("not machine upgrade"),
        };
        assert_eq!(upgrade(&["machine", "upgrade", "box"]), ("box".into(), false));
        assert_eq!(upgrade(&["machine", "upgrade", "box", "--yes"]), ("box".into(), true));
        assert!(parse(&["machine", "upgrade"]).is_err(), "a name is required");
    }

    #[cfg(unix)]
    #[test]
    fn access_request_verbs_parse() {
        use super::AccessCommand;
        let parse = |args: &[&str]| Cli::try_parse_from(["devsandbox", "access"].into_iter().chain(args.iter().copied()));
        match parse(&["approve", "R-7Q2M9XK4TB0D", "--for", "instance"]).unwrap().command {
            Some(Command::Access { cmd: AccessCommand::Approve { credential, for_, version: None, yes: false, name: None } }) => {
                assert_eq!((credential.as_str(), for_.as_deref()), ("R-7Q2M9XK4TB0D", Some("instance")));
            }
            _ => panic!("not access approve"),
        }
        match parse(&["approve", "R-7Q2M9XK4TB0D", "--name", "claude-work"]).unwrap().command {
            Some(Command::Access { cmd: AccessCommand::Approve { name, for_: None, .. } }) => assert_eq!(name.as_deref(), Some("claude-work")),
            _ => panic!("not access approve"),
        }
        assert!(parse(&["approve", "R-7Q2M9XK4TB0D", "--for", "deny"]).is_err());
        assert!(matches!(
            parse(&["deny", "R-7Q2M9XK4TB0D"]).unwrap().command,
            Some(Command::Access { cmd: AccessCommand::Deny { .. } })
        ));
        assert!(parse(&["deny"]).is_err(), "a request is required");
        assert!(matches!(
            parse(&["pending", "--json"]).unwrap().command,
            Some(Command::Access { cmd: AccessCommand::Pending { json: true } })
        ));
    }

    #[test]
    fn install_gvisor_parses() {
        use super::InstallCommand;
        use crate::runtime::Runtime;
        let parse = |args: &[&str]| match Cli::try_parse_from(["devsandbox", "install"].iter().chain(args))?.command {
            Some(Command::Install { cmd: InstallCommand::Gvisor { runtime, remove, yes } }) => Ok((runtime, remove, yes)),
            _ => panic!("not install"),
        };
        assert_eq!(parse(&["gvisor"]).unwrap(), (None, false, false));
        assert_eq!(parse(&["gvisor", "--runtime", "podman", "-y"]).unwrap(), (Some(Runtime::Podman), false, true));
        assert_eq!(parse(&["gvisor", "--runtime=apple", "--remove", "--yes"]).unwrap(), (Some(Runtime::Apple), true, true));
        for bad in [&["gvisor", "--runtime", "lxc"][..], &[], &["kata"]] {
            let parsed: Result<_, clap::Error> = parse(bad);
            assert!(parsed.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn install_deps_takes_no_name_but_those_devsandbox_knows() {
        use super::InstallCommand;
        use crate::deps::Dep;
        let parse = |args: &[&str]| match Cli::try_parse_from(["devsandbox", "install", "deps"].iter().chain(args))?.command {
            Some(Command::Install { cmd: InstallCommand::Deps { yes, only } }) => Ok((yes, only)),
            _ => panic!("not install deps"),
        };
        assert_eq!(parse(&[]).unwrap(), (false, vec![]));
        assert_eq!(parse(&["--only=gvisor-docker,bubblewrap", "-y"]).unwrap(), (true, vec![Dep::GvisorDocker, Dep::Bubblewrap]));
        for bad in [&["--only=curl"][..], &["--only=bubblewrap;id"], &["bubblewrap"]] {
            let parsed: Result<_, clap::Error> = parse(bad);
            assert!(parsed.is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn web_verbs_parse() {
        use super::WebCommand;
        let parse = |args: &[&str]| match Cli::try_parse_from(["devsandbox", "web"].into_iter().chain(args.iter().copied())) {
            Ok(Cli { command: Some(Command::Web { cmd }), .. }) => Ok(cmd),
            Ok(_) => panic!("not web"),
            Err(e) => Err(e),
        };
        use crate::daemon_config::WebReach::{Local, Network, Tailscale};
        match parse(&["start"]).unwrap() {
            WebCommand::Start { port: None, reach, json: false } => assert!(reach.is_empty()),
            _ => panic!("not web start"),
        }
        match parse(&["start", "--port", "7699", "--reach", "local", "--json"]).unwrap() {
            WebCommand::Start { port, reach, json: true } => assert_eq!((port, reach), (Some(7699), vec![Local])),
            _ => panic!("not web start --port --reach"),
        }
        match parse(&["start", "--reach", "tailscale", "--reach", "network,local"]).unwrap() {
            WebCommand::Start { reach, .. } => assert_eq!(reach, [Tailscale, Network, Local], "repeated, or a comma list"),
            _ => panic!("not web start --reach --reach"),
        }
        assert!(parse(&["start", "--reach", "everywhere"]).is_err());
        assert!(parse(&["start", "--reach", "machine"]).is_err(), "`local` now, no alias");
        assert!(parse(&["start", "--port", "70000"]).is_err());
        assert!(matches!(parse(&["stop"]).unwrap(), WebCommand::Stop { json: false }));
        assert!(matches!(parse(&["status", "--json"]).unwrap(), WebCommand::Status { json: true }));
        assert!(matches!(parse(&["devices"]).unwrap(), WebCommand::Devices { json: false }));
        assert!(matches!(parse(&["devices", "--json"]).unwrap(), WebCommand::Devices { json: true }));
        assert!(matches!(parse(&["pending", "--json"]).unwrap(), WebCommand::Pending { json: true }));
        match parse(&["rename", "D-AAAAAAAAAAAA", "laptop"]).unwrap() {
            WebCommand::Rename { device, name, json: false } => assert_eq!((device.as_str(), name.as_str()), ("D-AAAAAAAAAAAA", "laptop")),
            _ => panic!("not web rename"),
        }
        assert!(parse(&["rename", "D-AAAAAAAAAAAA"]).is_err(), "a new name is required");
        match parse(&["revoke", "iPhone · Safari", "--json"]).unwrap() {
            WebCommand::Revoke { device, json: true } => assert_eq!(device, "iPhone · Safari"),
            _ => panic!("not web revoke"),
        }
        match parse(&["approve", "482 913"]).unwrap() {
            WebCommand::Approve { code, json: false } => assert_eq!(code, "482 913"),
            _ => panic!("not web approve"),
        }
        assert!(parse(&["approve"]).is_err(), "a code is required");
        match parse(&["deny", "P-7Q2M9XK4TB0D", "--json"]).unwrap() {
            WebCommand::Deny { request, json: true } => assert_eq!(request, "P-7Q2M9XK4TB0D"),
            _ => panic!("not web deny"),
        }
        assert!(parse(&["deny"]).is_err(), "a code or request is required");
    }

    #[test]
    fn guard_verbs_parse() {
        use super::GuardCommand;
        let parse = |args: &[&str]| Cli::try_parse_from(["devsandbox", "guard"].into_iter().chain(args.iter().copied()));
        assert!(matches!(parse(&["ls"]).unwrap().command, Some(Command::Guard { cmd: GuardCommand::Ls { json: false } })));
        assert!(matches!(parse(&["ls", "--json"]).unwrap().command, Some(Command::Guard { cmd: GuardCommand::Ls { json: true } })));
        match parse(&["keep", "G-7Q2M9XK4TB0D"]).unwrap().command {
            Some(Command::Guard { cmd: GuardCommand::Keep { id } }) => assert_eq!(id, "G-7Q2M9XK4TB0D"),
            _ => panic!("not guard keep"),
        }
        assert!(parse(&["keep"]).is_err(), "an id is required");
        match parse(&["dismiss", "G-7Q2M9XK4TB0D"]).unwrap().command {
            Some(Command::Guard { cmd: GuardCommand::Dismiss { id } }) => assert_eq!(id, "G-7Q2M9XK4TB0D"),
            _ => panic!("not guard dismiss"),
        }
        assert!(parse(&["dismiss"]).is_err(), "an id is required");
    }

    #[test]
    fn run_name_is_checked_before_the_run_starts() {
        let parse = |name: &str| Cli::try_parse_from(["devsandbox", "run", "web", "--name", name]);
        assert!(parse("web-2").is_ok());
        for bad in ["a b", "box/web", "web.", "-x"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn machine_allow_parses() {
        use super::MachineCommand;
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        let change = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Machine { cmd: MachineCommand::Allow { allow } }) => allow.change(),
            _ => panic!("not machine allow"),
        };
        assert!(change(&["machine", "allow"]).flags.is_empty());
        let c = change(&["machine", "allow", "--gpus", "on", "--runtime-socket", "off", "--bind-add", "/a", "--bind-add", "b", "--local-env-rm", "T"]);
        assert_eq!(c.flags, [("runtime_socket", false), ("gpus", true)]);
        assert_eq!((c.bind_add, c.local_env_rm), (vec!["/a".to_string(), "b".into()], vec!["T".to_string()]));
        assert!(parse(&["machine", "allow", "--gpus", "yes"]).is_err());
        assert!(parse(&["machine", "allow", "--gpus"]).is_err(), "on or off is required");
    }

    #[cfg(unix)]
    #[test]
    fn machine_add_takes_allowances() {
        use super::MachineCommand;
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        let allow = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Machine { cmd: MachineCommand::Add { allow, allow_bind, allow_local_env, .. } }) => (allow, allow_bind, allow_local_env),
            _ => panic!("not machine add"),
        };
        assert_eq!(allow(&["machine", "add", "box"]), (vec![], vec![], vec![]));
        let args = ["machine", "add", "box", "--allow", "gpus,host-network", "--allow", "inbox", "--allow-bind", "/srv", "--allow-local-env", "T"];
        assert_eq!(allow(&args), (vec!["gpus", "host_network", "inbox"], vec!["/srv".to_string()], vec!["T".to_string()]));
        assert!(parse(&["machine", "add", "box", "--allow", "root"]).is_err());
    }

    #[test]
    fn profile_parses_with_and_without_a_profile() {
        let parse = |args: &[&str]| Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied()));
        match parse(&["profile", "web-1", "work"]).unwrap().command {
            Some(Command::Profile { name, profile }) => assert_eq!((name.as_str(), profile.as_deref()), ("web-1", Some("work"))),
            _ => panic!("not profile"),
        }
        match parse(&["profile", "box/web-1"]).unwrap().command {
            Some(Command::Profile { name, profile: None }) => assert_eq!(name, "box/web-1"),
            _ => panic!("not profile without one"),
        }
        assert!(parse(&["profile"]).is_err(), "an instance is required");
    }

    type ExecArgs = (Option<Option<String>>, bool, Option<String>, String, Vec<String>);

    fn exec_args(args: &[&str]) -> Result<ExecArgs, clap::Error> {
        let cli = Cli::try_parse_from(["devsandbox", "exec"].iter().chain(args))?;
        match cli.command {
            Some(Command::Exec { attach, sessions, session, name, command, .. }) => {
                Ok((attach, sessions, session, name.expect("named"), command))
            }
            _ => panic!("not exec"),
        }
    }

    fn end_of(args: &[&str]) -> Result<Option<String>, clap::Error> {
        match Cli::try_parse_from(["devsandbox", "exec"].iter().chain(args))?.command {
            Some(Command::Exec { end, .. }) => Ok(end),
            _ => panic!("not exec"),
        }
    }

    #[test]
    fn exec_session_flags_parse() {
        let s = |v: &str| v.to_string();
        let id = "1790000000-a1b2";
        assert_eq!(exec_args(&["web", "--attach"]).unwrap(), (Some(None), false, None, s("web"), vec![]));
        assert_eq!(exec_args(&["web", "--attach", id]).unwrap(), (Some(Some(s(id))), false, None, s("web"), vec![]));
        assert_eq!(exec_args(&["--attach=1790000000-a1b2", "web"]).unwrap().0, Some(Some(s(id))));
        assert_eq!(exec_args(&["web", "--sessions"]).unwrap(), (None, true, None, s("web"), vec![]));
        assert_eq!(exec_args(&["--sessions", "web"]).unwrap().1, true);
        assert_eq!(
            exec_args(&["--session", id, "web", "--", "zidane"]).unwrap(),
            (None, false, Some(s(id)), s("web"), vec![s("zidane")])
        );
        assert_eq!(exec_args(&["web", "--session", id]).unwrap().2, Some(s(id)));
        assert_eq!(exec_args(&["web", "--", "cmd", "--attach"]).unwrap(), (None, false, None, s("web"), vec![s("cmd"), s("--attach")]));
        assert_eq!(exec_args(&["web", "ls", "--sessions"]).unwrap().4, vec![s("ls"), s("--sessions")]);
        assert_eq!(end_of(&["web", "--end", id]).unwrap(), Some(s(id)));
        assert_eq!(end_of(&["--end=1790000000-a1b2", "web"]).unwrap(), Some(s(id)));
        assert_eq!(end_of(&["web"]).unwrap(), None);
        assert!(end_of(&["web", "--end"]).is_err(), "--end needs its ID");
        for conflict in [
            &["web", "--end", id, "--", "ls"][..],
            &["web", "--end", id, "--attach"],
            &["web", "--end", id, "--sessions"],
            &["--session", id, "web", "--end", id],
            &["-i", "web", "--end", id],
            &["-t", "web", "--end", id],
            &["web", "--end", id, "--service", "db"],
            &["web", "--attach", "--", "ls"],
            &["web", "--sessions", "--", "ls"],
            &["web", "--attach", "--sessions"],
            &["--session", id, "web", "--attach"],
            &["--session", id, "web", "--sessions"],
            &["-t", "web", "--attach"],
        ] {
            let err = exec_args(conflict).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{conflict:?}");
        }
    }

    #[test]
    fn exec_service_parses_with_a_command_and_conflicts_with_sessions() {
        let service = |args: &[&str]| -> Result<(Option<String>, String, Vec<String>), clap::Error> {
            let cli = Cli::try_parse_from(["devsandbox", "exec"].iter().chain(args))?;
            match cli.command {
                Some(Command::Exec { service, name, command, .. }) => Ok((service, name.expect("named"), command)),
                _ => panic!("not exec"),
            }
        };
        let s = |v: &str| v.to_string();
        assert_eq!(service(&["web", "--service", "db"]).unwrap(), (Some(s("db")), s("web"), vec![]));
        assert_eq!(service(&["--service=db", "web", "--", "psql", "-l"]).unwrap(), (Some(s("db")), s("web"), vec![s("psql"), s("-l")]));
        assert_eq!(service(&["-it", "web", "--service", "db"]).unwrap().0, Some(s("db")), "-i/-t are what it does anyway");
        assert_eq!(service(&["web"]).unwrap().0, None);
        for conflict in [&["web", "--service", "db", "--attach"][..], &["web", "--service", "db", "--sessions"], &["--session", "1790000000-a1b2", "web", "--service", "db"]] {
            assert_eq!(service(conflict).unwrap_err().kind(), clap::error::ErrorKind::ArgumentConflict, "{conflict:?}");
        }
    }
}
